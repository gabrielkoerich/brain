use std::fmt::Write as _;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{env, io, process};

use anyhow::Context;
use brain::client::send::SETTLE;
use brain::store::acl::Access;
use brain::store::db::{Writer, Written};
use brain::text::marks::{CLAUDE, CODEX, GROK, OPENCODE};
use brain::vault::capture::{Capture, Captured, Target};
use brain::vault::memory::{self, Delivered};
use brain::vault::session::{
    CAPTURE_URL_TIMEOUT, Launchd, ServerStatus, Spool, SpooledWrite, Stats, Through, WRITE_TIMEOUT,
    WriteStats,
};
use brain::vault::write::{Edit, Forget, Handoff, MemoryFile, Remember};
use brain::{
    client::send,
    clock, config,
    read::hook,
    vault::{capture, import, session, write},
};
use clap::Subcommand;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};

use super::{Maintenance, brain_token, brain_url, maintenance, need};
use crate::{Cli, Command};

/// How long one `brain save` sends memory files. It runs detached, and the rest wait for the next save
const MEMORY_BUDGET: Duration = Duration::from_secs(10);

#[derive(clap::Args)]
pub(crate) struct HandoffWrite {
    #[arg(long)]
    pub(crate) project: Option<String>,
    /// The new handoff. Without it the command prints the current one and writes nothing
    #[arg(long)]
    pub(crate) body: Option<String>,
    #[arg(long)]
    agent: Option<String>,
    #[arg(long)]
    session: Option<String>,
    #[arg(long)]
    idempotency_key: Option<String>,
    /// Send now and print the server's reply, instead of saving it to send in the background
    #[arg(long)]
    wait: bool,
}

#[derive(Subcommand)]
pub(crate) enum HandoffAction {
    /// The old hook name. It starts a background save, like `brain save --hook`
    Check {
        /// Read the hook's JSON from stdin and answer in the hook's format
        #[arg(long)]
        hook: bool,
    },
}

/// Reads the hook's JSON from stdin and starts `brain save` for its session. Prints nothing
pub(crate) fn save_hook() {
    let mut input = String::new();
    if Read::read_to_string(&mut io::stdin(), &mut input).is_err() {
        return;
    }
    let (Some(args), Some(exe)) = (hook::save_args(&input), hook::brain_exe()) else {
        return;
    };
    hook::spawn_detached(&exe, &args, hook::state_dir().as_deref());
}

pub(crate) fn save(
    config_path: &Path,
    session: Option<String>,
    transcript: Option<PathBuf>,
) -> anyhow::Result<()> {
    // Only the hook's save, once per turn, and not the one each write starts
    let memory = session.is_some();
    let first = transcript.as_deref().and_then(claude_project_dir);
    let Some(base) = brain_url()? else {
        if memory {
            local_memory(config_path, first.as_deref());
        }

        let Some(transcript) = transcript else {
            return Ok(());
        };
        let config = config::load(config_path)?;
        let writer = Writer::open(&config)?;
        let home = import::default_home()?;
        print_collect(session::collect_transcript(
            &config,
            &writer,
            &home,
            &transcript,
        )?);
        return Ok(());
    };
    let token = brain_token()?;
    let spool = Spool::from_env();
    if let Some(spool) = &spool {
        print_write_flush(session::flush_writes(&base, &token, spool));
        session::flush(&base, &token, spool);
        if memory {
            let mut down = false;
            save_memory(first.as_deref(), &mut |req: &MemoryFile| {
                remote_memory(&base, &token, spool, req, &mut down)
            });
        }
    }
    let Some(session) = session else {
        return Ok(());
    };

    let mut id = session;
    if let Some(transcript) = transcript {
        let home = import::default_home()?;
        print_collect(session::push_transcript(
            &base,
            &token,
            &home,
            &transcript,
            spool.as_ref(),
        )?);
        // The archive is named after the transcript, which is the session id for Claude
        if let Some(stem) = transcript.file_stem().and_then(|stem| stem.to_str()) {
            id = stem.to_string();
        }
    }

    match session::remote_distill(&base, &token, CLAUDE, &id) {
        Ok(queued) => eprintln!(
            "{} save: claude/{id} {}",
            clock::now_utc(),
            if queued {
                "queued to distill"
            } else {
                "has nothing new to distill"
            }
        ),
        Err(err) => eprintln!("{} save: distill request failed: {err:#}", clock::now_utc()),
    }
    Ok(())
}

/// The project folder of a Claude transcript, `~/.claude/projects/<folder>/<session>.jsonl`
fn claude_project_dir(transcript: &Path) -> Option<String> {
    transcript
        .parent()?
        .file_name()?
        .to_str()
        .map(str::to_string)
}

/// Lands the memory files that changed. It never fails the save, and its lines go to `save.log`
fn save_memory(
    first: Option<&str>,
    deliver: &mut dyn FnMut(&MemoryFile) -> anyhow::Result<Delivered>,
) {
    let (Ok(home), Some(state)) = (import::default_home(), hook::state_dir()) else {
        return;
    };
    match memory::sync(&home, &state, first, MEMORY_BUDGET, deliver) {
        Ok(stats) if stats.landed + stats.queued + stats.refused + stats.left > 0 => eprintln!(
            "{} save: memory {} landed, {} queued, {} refused, {} left for the next save",
            clock::now_utc(),
            stats.landed,
            stats.queued,
            stats.refused,
            stats.left
        ),
        Ok(_) => {}
        Err(err) => eprintln!("{} save: memory: {err:#}", clock::now_utc()),
    }
}

/// Lands memory files through a writer of its own, opened on the first file that changed and closed
/// before the transcript opens its own
fn local_memory(config_path: &Path, first: Option<&str>) {
    let mut writer = None;
    save_memory(first, &mut |req: &MemoryFile| {
        let writer = match &mut writer {
            Some(writer) => writer,
            None => writer.insert(Writer::open(&config::load(config_path)?)?),
        };
        Ok(Delivered::Landed(write::memory(
            writer,
            &Access::all(),
            req.clone(),
        )?))
    });
}

/// Sends one memory file through the spool. Once brain does not answer, the rest go straight to the
/// spool, so a host that is down costs one connect timeout and not one per file
fn remote_memory(
    base: &str,
    token: &str,
    spool: &Spool,
    req: &MemoryFile,
    down: &mut bool,
) -> anyhow::Result<Delivered> {
    let write = SpooledWrite {
        path: "api/memory".to_string(),
        protocol: None,
        body: serde_json::to_value(req)?,
    };
    if *down {
        spool.store_write(&req.idempotency_key, &write)?;
        return Ok(Delivered::Queued);
    }

    match session::write_through(
        base,
        token,
        spool,
        &req.idempotency_key,
        &write,
        WRITE_TIMEOUT,
    ) {
        Ok(Through::Sent(text)) => Ok(Delivered::Landed(serde_json::from_str(&text)?)),
        Ok(Through::Spooled) => {
            *down = true;
            Ok(Delivered::Queued)
        }
        Ok(Through::Busy) => Ok(Delivered::Queued),
        Err(err) if err.downcast_ref::<ServerStatus>().is_some() => {
            Ok(Delivered::Refused(format!("{err:#}")))
        }
        Err(err) => Err(err),
    }
}

/// `Spool` queues a write for a detached `brain save`, `Now` sends it and waits for the reply
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Delivery {
    Spool,
    Now,
}

/// Posts a write, or saves it to the spool while brain is unreachable or another process holds the
/// spool. None means it was saved
fn send_or_spool<T: DeserializeOwned>(
    base: &str,
    path: &str,
    body: &impl serde::Serialize,
    key: &str,
    bound: Duration,
) -> anyhow::Result<Option<T>> {
    let token = brain_token()?;
    let write = SpooledWrite {
        path: path.to_string(),
        protocol: None,
        body: serde_json::to_value(body)?,
    };
    let text = match Spool::from_env() {
        Some(spool) => match session::write_through(base, &token, &spool, key, &write, bound)? {
            Through::Sent(text) => text,
            Through::Spooled => return Ok(None),
            Through::Busy => {
                hook::send_later();
                return Ok(None);
            }
        },
        None => session::send_now(base, &token, &write, bound)?,
    };
    Ok(Some(serde_json::from_str(&text)?))
}

pub(crate) fn collect_skips_config(cli: &Cli) -> bool {
    match &cli.command {
        Command::Collect {
            install,
            uninstall,
            status,
            ..
        } => *install || *uninstall || *status || brain_url().map_or(true, |url| url.is_some()),
        _ => false,
    }
}

pub(crate) fn run_collect_job(cli: &Cli) -> anyhow::Result<()> {
    let Command::Collect {
        home,
        claude,
        codex,
        opencode,
        grok,
        agent,
        limit,
        inbox,
        flush,
        status,
        install,
        uninstall,
    } = &cli.command
    else {
        unreachable!("collect job");
    };
    if *install {
        let home = import::default_home()?;
        let exe = env::current_exe().context("brain executable")?;
        let url = brain_url()?.context("BRAIN_URL is missing")?;
        let token = brain_token()?;
        let path = session::install(&home, &exe, &url, &token, launchd())?;
        println!("installed {}", path.display());
        return Ok(());
    }
    if *uninstall {
        let home = import::default_home()?;
        match session::uninstall(&home, launchd())? {
            Some(path) => println!("removed {}", path.display()),
            None => println!("no collect agent installed"),
        }
        return Ok(());
    }

    if *status {
        print_spool_status();
        return Ok(());
    }
    if *flush {
        let base = brain_url()?.context("BRAIN_URL is missing")?;
        let token = brain_token()?;
        let spool = Spool::from_env().context("no state folder: HOME is unset")?;
        print_write_flush(session::flush_writes(&base, &token, &spool));
        let stats = session::flush(&base, &token, &spool);
        eprintln!(
            "{} flush: {} sent, {} rejected, {} failed",
            clock::now_utc(),
            stats.flushed,
            stats.rejected,
            stats.failed
        );
        return Ok(());
    }

    let opts = collect_opts(
        home.clone(),
        claude.clone(),
        codex.clone(),
        opencode.clone(),
        grok.clone(),
        agent.as_deref(),
        *limit,
    )?;
    let base = brain_url()?.context("BRAIN_URL is missing")?;
    let token = brain_token()?;
    // Agent writes go out on the timer too, so they reach brain even when no agent starts
    if let Some(spool) = Spool::from_env() {
        print_write_flush(session::flush_writes(&base, &token, &spool));
    }
    print_collect(session::push(&base, &token, &opts)?);
    let dir = match inbox {
        Some(dir) => dir.clone(),
        None => send::default_dir(&opts.home),
    };
    let sent = send::push(
        &base,
        &token,
        &send::Options {
            dir,
            settle: SETTLE,
        },
    )?;
    println!(
        "inbox: {} sent, {} already sent, {} still being written, {} failed",
        sent.sent, sent.duplicate, sent.waiting, sent.failed
    );
    if sent.failed > 0 {
        anyhow::bail!("{} inbox files were not sent", sent.failed);
    }
    Ok(())
}

pub(crate) fn collect_opts(
    home: Option<PathBuf>,
    claude: Option<PathBuf>,
    codex: Option<PathBuf>,
    opencode: Option<PathBuf>,
    grok: Option<PathBuf>,
    agent: Option<&str>,
    limit: Option<usize>,
) -> anyhow::Result<session::Options> {
    let home = match home {
        Some(home) => home,
        None => import::default_home()?,
    };
    let wanted = |name: &str| agent.is_none_or(|only| only == name);
    Ok(session::Options {
        claude: wanted(CLAUDE)
            .then(|| claude.unwrap_or_else(|| session::default_claude_sessions(&home))),
        codex: wanted(CODEX)
            .then(|| codex.unwrap_or_else(|| session::default_codex_sessions(&home))),
        opencode: wanted(OPENCODE)
            .then(|| opencode.unwrap_or_else(|| session::default_opencode_db(&home))),
        grok: wanted(GROK).then(|| grok.unwrap_or_else(|| session::default_grok_sessions(&home))),
        home,
        limit,
    })
}

fn launchd() -> Launchd {
    if cfg!(target_os = "macos") {
        Launchd::Load
    } else {
        Launchd::Skip
    }
}

pub(crate) fn print_collect(stats: Stats) {
    eprintln!(
        "{} collect: {} sessions, {} written, {} skipped, {} ignored, {} archived, {} spooled",
        clock::now_utc(),
        stats.sessions,
        stats.written,
        stats.skipped,
        stats.ignored,
        stats.archived,
        stats.spooled
    );
    eprintln!(
        "  {} flushed, {} rejected, {} failed, {} unknown records, {} dropped, {} truncated, {} secrets redacted",
        stats.flushed,
        stats.rejected,
        stats.failed,
        stats.unknown,
        stats.dropped,
        stats.truncated,
        stats.redacted
    );
}

fn print_write_flush(stats: WriteStats) {
    if stats == WriteStats::default() {
        return;
    }

    eprintln!(
        "{} writes: {} sent, {} parked as conflicts, {} rejected, {} failed",
        clock::now_utc(),
        stats.sent,
        stats.conflicts,
        stats.rejected,
        stats.failed
    );
}

fn print_spool_status() {
    let status = Spool::from_env().map(|spool| spool.status());
    let status = status.unwrap_or_default();
    println!("spool: {} sessions, {} writes", status.count, status.writes);
    if let Some(oldest) = status.oldest {
        println!("oldest: {}", clock::format_utc(oldest));
    }
    if status.rejected > 0 {
        println!("rejected: {}", status.rejected);
    }
}

pub(crate) fn write_command(config_path: &Path, command: Command) -> anyhow::Result<()> {
    let written = match command {
        Command::Remember {
            name,
            title,
            body,
            doc_type,
            scope,
            project,
            topic,
            agent,
            session,
            idempotency_key,
            propose_always,
            always,
            wait,
        } => {
            let scope = scope.unwrap_or_else(|| {
                if project.is_some() {
                    "project"
                } else {
                    "global"
                }
                .to_string()
            });
            let key = idempotency_key.unwrap_or_else(|| {
                arg_hash(&[
                    "remember",
                    &name,
                    title.as_deref().unwrap_or(""),
                    &body,
                    doc_type.as_deref().unwrap_or(""),
                    &scope,
                    project.as_deref().unwrap_or(""),
                    topic.as_deref().unwrap_or(""),
                    &propose_always.to_string(),
                    &always.to_string(),
                ])
            });
            let req = Remember {
                name,
                title,
                body,
                doc_type,
                scope,
                project,
                topic,
                agent: agent_name(agent),
                session: session_id(session),
                idempotency_key: key.clone(),
                propose_always,
                always,
            };
            apply_write(
                config_path,
                "api/remember",
                req,
                &key,
                if wait { Delivery::Now } else { Delivery::Spool },
                write::remember,
            )?
        }
        Command::Edit {
            id,
            rev,
            section,
            body,
            force,
            agent,
            session,
            idempotency_key,
            wait,
        } => {
            let key = idempotency_key.unwrap_or_else(|| {
                arg_hash(&[
                    "edit",
                    &id,
                    &rev.to_string(),
                    section.as_deref().unwrap_or(""),
                    &body,
                    &force.to_string(),
                ])
            });
            let req = Edit {
                id,
                rev,
                section,
                body,
                force,
                agent: agent_name(agent),
                session: session_id(session),
                idempotency_key: key.clone(),
                spooled: false,
            };
            apply_write(
                config_path,
                "api/edit",
                req,
                &key,
                if wait { Delivery::Now } else { Delivery::Spool },
                write::edit,
            )?
        }
        Command::Forget {
            id,
            rev,
            reason,
            agent,
            session,
            idempotency_key,
            wait,
        } => {
            let key = idempotency_key
                .unwrap_or_else(|| arg_hash(&["forget", &id, &rev.to_string(), &reason]));
            let req = Forget {
                id,
                rev,
                reason,
                agent: agent_name(agent),
                session: session_id(session),
                idempotency_key: key.clone(),
            };
            apply_write(
                config_path,
                "api/forget",
                req,
                &key,
                if wait { Delivery::Now } else { Delivery::Spool },
                write::forget,
            )?
        }
        Command::Handoff { write, .. } => {
            let HandoffWrite {
                project,
                body,
                agent,
                session,
                idempotency_key,
                wait,
            } = write;
            let project = need(project, "project")?;
            let body = need(body, "body")?;
            let key = idempotency_key.unwrap_or_else(|| arg_hash(&["handoff", &project, &body]));
            let req = Handoff {
                project,
                body,
                agent: agent_name(agent),
                session: session_id(session),
                idempotency_key: key.clone(),
            };
            apply_write(
                config_path,
                "api/handoff",
                req,
                &key,
                if wait { Delivery::Now } else { Delivery::Spool },
                write::handoff,
            )?
        }
        _ => unreachable!("not a write command"),
    };
    print_sent(&written)
}

/// What a write command did with its write
pub(crate) enum Sent<T> {
    Written(T),
    /// The server did not answer, so the write waits in the spool under this key
    Spooled(String),
    /// Saved to the spool under this key, and a background `brain save` sends it
    Queued(String),
}

pub(crate) fn capture(
    config_path: &Path,
    text: Option<String>,
    url: Option<String>,
    title: Option<String>,
    target: Target,
) -> anyhow::Result<()> {
    let text = match text {
        Some(text) => text,
        None if url.is_some() => String::new(),
        None => io::read_to_string(io::stdin()).context("read stdin")?,
    };
    // Each run is a new capture, so the key only stops a spooled copy from landing twice
    let key = format!("capture-{}", &session_id(None)[4..]);
    let req = Capture {
        text,
        url,
        title,
        selection: None,
        target,
        idempotency_key: Some(key.clone()),
    };
    // The server fetches a URL for up to 10 s, so a capture of one waits longer than other writes
    let bound = if req.url.is_some() {
        CAPTURE_URL_TIMEOUT
    } else {
        WRITE_TIMEOUT
    };
    let captured: Captured = if let Some(base) = brain_url()? {
        if let Some(captured) = send_or_spool(&base, "api/capture", &req, &key, bound)? {
            captured
        } else {
            println!("{}", session::saved_line(&key));
            return Ok(());
        }
    } else {
        let config = config::load(config_path)?;
        match maintenance(&config, Writer::open)? {
            Maintenance::Local(writer) => {
                capture::capture(&config, &writer, &Access::all(), &req, None)?
            }
            Maintenance::Server { base, token } => {
                send_beside(&base, &token, "api/capture", &req, bound)?
            }
        }
    };
    // A replay whose capture landed and whose answer was lost knows the target, not the path
    if captured.path.is_empty() {
        let target = match captured.target {
            Target::Daily => "daily",
            Target::Inbox => "inbox",
        };
        println!("{target}: applied");
    } else {
        println!("{}", captured.path);
    }
    Ok(())
}

fn agent_name(flag: Option<String>) -> String {
    flag.or_else(|| env_value("BRAIN_AGENT"))
        .unwrap_or_else(|| "cli".to_string())
}

fn session_id(flag: Option<String>) -> String {
    flag.or_else(|| env_value("BRAIN_SESSION"))
        .unwrap_or_else(|| {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let id = arg_hash(&[&nanos.to_string(), &process::id().to_string()]);
            format!("cli-{}", &id[..16])
        })
}

fn env_value(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.trim().is_empty())
}

/// Hex SHA-256 over the parts, each prefixed with its length so parts cannot run together
fn arg_hash(parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(
            u64::try_from(part.len())
                .expect("a usize fits in a u64")
                .to_le_bytes(),
        );
        hasher.update(part.as_bytes());
    }
    hasher
        .finalize()
        .iter()
        .fold(String::new(), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

/**
 * With a server, the write goes to the spool and a detached `brain save` sends it, so the command
 * never waits on the network. `Delivery::Now` sends it now and returns the server's reply
 **/
pub(crate) fn apply_write<T: serde::Serialize>(
    config_path: &Path,
    path: &str,
    req: T,
    key: &str,
    delivery: Delivery,
    local: impl FnOnce(&Writer, &Access, T) -> anyhow::Result<Written>,
) -> anyhow::Result<Sent<Written>> {
    if let Some(base) = brain_url()? {
        if delivery == Delivery::Spool
            && let Some(spool) = Spool::from_env()
        {
            let write = SpooledWrite {
                path: path.to_string(),
                protocol: None,
                body: serde_json::to_value(&req)?,
            };
            spool.store_write(key, &write)?;
            hook::send_later();
            return Ok(Sent::Queued(key.to_string()));
        }

        return Ok(
            match send_or_spool(&base, path, &req, key, WRITE_TIMEOUT)? {
                Some(written) => Sent::Written(written),
                None => Sent::Spooled(key.to_string()),
            },
        );
    }
    match maintenance(&config::load(config_path)?, Writer::open)? {
        Maintenance::Local(writer) => Ok(Sent::Written(local(&writer, &Access::all(), req)?)),
        Maintenance::Server { base, token } => Ok(Sent::Written(send_beside(
            &base,
            &token,
            path,
            &req,
            WRITE_TIMEOUT,
        )?)),
    }
}

/// Sends a write now to the server that holds the writer, with the token from its `server.json`
fn send_beside<T: DeserializeOwned>(
    base: &str,
    token: &str,
    path: &str,
    body: &impl serde::Serialize,
    bound: Duration,
) -> anyhow::Result<T> {
    let write = SpooledWrite {
        path: path.to_string(),
        protocol: None,
        body: serde_json::to_value(body)?,
    };
    let text = session::send_now(base, token, &write, bound)?;
    Ok(serde_json::from_str(&text)?)
}

pub(crate) fn print_sent(sent: &Sent<Written>) -> anyhow::Result<()> {
    match sent {
        Sent::Written(written) => print_written(written),
        Sent::Spooled(key) => {
            println!("{}", session::saved_line(key));
            Ok(())
        }
        Sent::Queued(key) => {
            println!("{}", session::queued_line(key));
            Ok(())
        }
    }
}

pub(crate) fn print_written(written: &Written) -> anyhow::Result<()> {
    println!("{}", serde_json::to_string_pretty(written)?);
    Ok(())
}
