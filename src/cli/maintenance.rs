use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::IsTerminal;
use std::net::SocketAddr;
use std::path::{self, Path, PathBuf};
use std::{fs, io, process};

use anyhow::{Context, bail};
use brain::config::Config;
use brain::eval::copy::{self, Kind};
use brain::eval::{self, EVAL_VECTOR_WAIT, Outcome};
use brain::serve::http::{DayReq, DecayReq, EvalReq, ForgetSourceReq, RestoreReq};
use brain::store::acl::Access;
use brain::store::db::Writer;
use brain::store::filters::QUERY_VECTOR_WAIT;
use brain::upkeep::decay::{Options, Report};
use brain::upkeep::distill::Client;
use brain::upkeep::ingest::Missing;
use brain::vault::purge::{Plan, PurgeReq, Purged};
use brain::vault::write::Approve;
use brain::{
    clock, config,
    read::hook,
    serve::{http, token},
    upkeep::{consolidate, decay, distill, export, ingest, lint},
    vault::{import, purge, reduce, session, write},
};
use clap::Subcommand;

use super::eval::{
    EvalAction, MemoryAction, finish_debug, print_eval, private_set, searched_config, write_report,
};
use super::serve::acl_path;
use super::write::{Delivery, apply_write, collect_opts, print_collect, print_sent, print_written};
use super::{Maintenance, maintenance};
use crate::Command;

#[derive(Subcommand)]
pub(crate) enum ModelsAction {
    /// Download both search models into `FASTEMBED_CACHE_DIR`, with no time budget
    Fetch {
        /// Also the GPU files on a host with no CUDA, for a cache another host uses
        #[arg(long)]
        all: bool,
    },
    /// Time both models on the CPU and on the GPU when this host has one
    Bench {
        /// The CUDA arena cap both models share, as `[gpu] vram_mb`
        #[arg(long)]
        vram_mb: Option<u64>,
        /// Another reranker to time beside the default one: a hub repo `owner/name` or a model folder, with an optional `:file`. Repeatable
        #[arg(long, value_name = "MODEL")]
        rerank: Vec<String>,
        /// Set by the parent brain on the child it starts in the sandbox
        #[arg(long, hide = true)]
        in_sandbox: bool,
    },
}

#[derive(Subcommand)]
pub(crate) enum RuleAction {
    /// Turn a proposed note into an always-rule
    Approve {
        /// Doc id, such as index:12
        id: String,
        #[arg(long, default_value = "owner")]
        agent: String,
        #[arg(long, default_value = "cli")]
        session: String,
        #[arg(long, default_value = "")]
        idempotency_key: String,
    },
}

#[derive(Subcommand)]
pub(crate) enum TokenAction {
    /// Print a new token for a client. Replaces one the client already has
    Add {
        client: String,
        /// The token stops working after this long, such as 12h or 30d. Without it the token never expires
        #[arg(long, value_parser = token::parse_duration)]
        expires: Option<u64>,
    },
    /// List each client's token: when it was created, last used and when it expires
    List {
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
    },
    /// Delete a client's token. A running server refuses it from the next request
    Revoke { client: String },
}

#[derive(Subcommand)]
pub(crate) enum ImportSource {
    /// Import Claude Code memory files into the vault
    ClaudeMemory {
        /// Claude projects directory (default: ~/.claude/projects)
        #[arg(long)]
        from: Option<PathBuf>,
        /// Home used to map worktrees to repos (default: $HOME)
        #[arg(long)]
        home: Option<PathBuf>,
    },
}

pub(crate) fn run(config_path: &Path, command: Command) -> anyhow::Result<()> {
    let config = config::load(config_path)?;
    match command {
        Command::Ingest => {
            let writer = Writer::open_ingest(&config)?;
            let stats = ingest::ingest(&config, &writer)?;
            print_stats("ingest", stats);
        }
        Command::Reindex { force } => {
            ingest::reset(
                &config,
                if force {
                    Missing::Drop
                } else {
                    Missing::Refuse
                },
            )?;
            let writer = Writer::open_ingest(&config)?;
            let stats = ingest::ingest(&config, &writer)?;
            print_stats("reindex", stats);
        }
        Command::Relink => {
            let done: BTreeMap<String, ingest::Relinked> = match maintenance(&config, Writer::open)?
            {
                Maintenance::Local(writer) => ingest::relink(&config, &writer)?,
                Maintenance::Server { base, token } => {
                    http::remote_admin(&base, &token, "relink", &())?
                }
            };
            let total =
                |count: fn(&ingest::Relinked) -> usize| -> usize { done.values().map(count).sum() };
            println!(
                "relink: read {} docs, wrote {} links, {} resolved",
                total(|source| source.docs),
                total(|source| source.links),
                total(|source| source.resolved)
            );
            for (name, source) in &done {
                println!(
                    "  {name}: read {} docs, wrote {} links, {} resolved",
                    source.docs, source.links, source.resolved
                );
            }
        }
        Command::ForgetSource { name } => {
            // Through the server when it runs, so its /health drops the source from missing
            let deleted: usize = match maintenance(&config, Writer::open)? {
                Maintenance::Local(writer) => ingest::forget_source(&config, &writer, &name)?,
                Maintenance::Server { base, token } => {
                    let req = ForgetSourceReq { name: name.clone() };
                    http::remote_admin(&base, &token, "forget-source", &req)?
                }
            };
            println!("forget-source {name}: deleted {deleted}");
        }
        Command::Purge { target, yes } => purge_target(
            &config,
            &target,
            if yes { Confirm::Given } else { Confirm::Ask },
        )?,
        Command::Serve { listen, acl } => {
            let acl = acl_path(acl, config_path)?;
            let writer = Writer::open_embedding(&config)?;
            let listen = listen
                .parse::<SocketAddr>()
                .with_context(|| format!("listen address {listen}"))?;
            http::serve(config, writer, &acl, listen)?;
        }
        Command::Eval {
            action:
                Some(EvalAction::Memory {
                    action:
                        MemoryAction::Run {
                            questions,
                            out,
                            index,
                            copy,
                            live_wait,
                            load,
                        },
                }),
            ..
        } => {
            let state = hook::state_dir();
            let questions = match questions {
                Some(questions) => questions,
                None => eval::memory::state_path(state.as_deref(), "questions.json")?,
            };
            let out = match out {
                Some(out) => out,
                None => eval::memory::state_path(state.as_deref(), "report.json")?,
            };
            let set: eval::memory::Set = eval::memory::read_json(&questions)?;
            let (seen, _) = load.check()?;
            let copy = copy.make(Kind::Data)?;
            copy::run_in(copy, |copy| {
                let searched = searched_config(&config, index, copy);
                // The brain arm searches as the server does, so it loads both models
                let writer = Writer::open_embedding(&searched)?;
                let report = eval::memory::run(&eval::memory::Running {
                    config: &searched,
                    writer: &writer,
                    set: &set,
                    vector_wait: if live_wait {
                        QUERY_VECTOR_WAIT
                    } else {
                        EVAL_VECTOR_WAIT
                    },
                    loaded: seen.loaded,
                })?;
                drop(writer);
                eval::memory::write_json(&out, &report)?;
                print!("{}", eval::memory::recall_table(&report));
                println!("report: {}", out.display());
                Ok(())
            })?;
        }
        Command::Eval {
            action:
                Some(EvalAction::Sessions {
                    set,
                    index,
                    copy,
                    out,
                    older_than,
                    live_wait,
                    debug,
                    load,
                }),
            ..
        } => {
            let (questions, hash) = eval::sessions::read_set(&set)?;
            let (seen, read) = load.check()?;
            let vector_wait = if live_wait {
                QUERY_VECTOR_WAIT
            } else {
                EVAL_VECTOR_WAIT
            };
            let mut log = eval::debug::Log::open(
                &debug.paths(out.as_deref(), "sessions"),
                eval::debug::Start {
                    seen: Some(seen.clone()),
                    read: Some(read),
                    vector_wait: Some(vector_wait),
                    depth: debug.depth,
                },
            )?;
            let copy = copy.make(Kind::Data)?;
            let ran = copy::run_in(copy, |copy| {
                let searched = searched_config(&config, index, copy);
                // The search runs as the server's does, so it loads both models
                let writer = Writer::open_embedding(&searched)?;
                let report = eval::sessions::run(
                    &eval::sessions::Running {
                        config: &searched,
                        writer: &writer,
                        questions: &questions,
                        set: &hash,
                        older_than: &older_than,
                        vector_wait,
                        load: seen,
                    },
                    &mut log,
                )?;
                drop(writer);
                if let Some(out) = &out {
                    write_report(out, &report)?;
                }

                print!("{}", eval::sessions::table(&report));
                let path =
                    eval::history::append(&config.data_dir, &eval::sessions::entry(&report))?;
                println!("history: {}", path.display());
                Ok(())
            });
            // The log ends also when only the removal of the copy failed, so the run's totals print
            finish_debug(log)?;
            ran?;
        }
        Command::Eval {
            action:
                Some(EvalAction::Queries {
                    file,
                    index,
                    copy,
                    out,
                    source,
                    also,
                    judged,
                    command,
                    cache,
                    jobs,
                    live_wait,
                    load,
                }),
            ..
        } => {
            let state = hook::state_dir();
            let file = match file {
                Some(file) => file,
                None => private_set(state.as_deref(), "notes/queries.txt")?,
            };
            let judged = match judged {
                Some(judged) => judged,
                None => private_set(state.as_deref(), "notes/judged.json")?,
            };
            let (queries, hash) = eval::queries::read_queries(&file)?;
            let mut systems = Vec::new();
            for arg in &also {
                let (name, path) = arg
                    .split_once('=')
                    .with_context(|| format!("--also {arg} is not name=<file>"))?;
                systems.push(eval::queries::read_other(
                    name,
                    Path::new(path),
                    &source,
                    queries.len(),
                )?);
            }
            let (seen, _) = load.check()?;
            // Only the search reads the copy, so it is removed before the judge's agent calls
            let copy = copy.make(Kind::Data)?;
            let found = copy::run_in(copy, |copy| {
                let searched = searched_config(&config, index, copy);
                let writer = Writer::open_embedding(&searched)?;
                eval::queries::search(&eval::queries::Running {
                    config: &searched,
                    writer: &writer,
                    queries: &queries,
                    source: &source,
                    vector_wait: if live_wait {
                        QUERY_VECTOR_WAIT
                    } else {
                        EVAL_VECTOR_WAIT
                    },
                })
            })?;
            systems.insert(0, found.system.clone());
            let (scores, cases, pool) = if let Some(command) = &command {
                let root = config
                    .sources
                    .iter()
                    .find(|each| each.name == source)
                    .with_context(|| format!("the config has no source {source}"))?
                    .path
                    .clone();
                let cache = eval::memory::cache_path(cache.as_deref(), state.as_deref())?;
                let today = clock::now_utc();
                let mut marks = eval::queries::judge(
                    &queries,
                    &systems,
                    &eval::queries::Judging {
                        command,
                        cache: &cache,
                        jobs,
                        root: &root,
                        today: today.get(..10).unwrap_or(&today),
                    },
                );
                let (scores, cases) = eval::queries::score(&queries, &systems, &marks);
                eval::queries::annotate(&mut marks, &cases);
                let pool = eval::queries::write_judged(&judged, &marks)?;
                println!("judged: {}", judged.display());
                (scores, cases, pool)
            } else {
                let (marks, pool) = eval::queries::read_judged(&judged)?;
                let (scores, cases) = eval::queries::score(&queries, &systems, &marks);
                (scores, cases, pool)
            };
            let report = eval::queries::report(found, scores, cases, &hash, &pool, &source, seen);
            if let Some(out) = &out {
                write_report(out, &report)?;
            }

            print!("{}", eval::queries::table(&report));
            let path = eval::history::append(&config.data_dir, &eval::queries::entry(&report))?;
            println!("history: {}", path.display());
        }
        Command::Eval {
            action: None,
            file,
            json,
        } => {
            let name = file.display().to_string();
            let queries =
                fs::read_to_string(&file).with_context(|| format!("failed to read {name}"))?;
            let suite = eval::parse(&name, &queries)?;
            // The pairs run on a fresh index of their own, beside a server too
            let newest = if suite.pairs.is_empty() {
                None
            } else {
                Some(eval::newest::run(&suite.pairs)?)
            };
            let mut outcome = if suite.cases.is_empty() && newest.is_some() {
                Outcome {
                    ran_at: clock::now_utc(),
                    reports: Vec::new(),
                    failures: Vec::new(),
                    newest: None,
                }
            } else {
                // The eval measures the path the server runs, so it loads both models
                match maintenance(&config, Writer::open_embedding)? {
                    Maintenance::Local(writer) => {
                        eval::run_text(&config, &writer, &name, &queries)?
                    }
                    Maintenance::Server { base, token } => http::remote_admin(
                        &base,
                        &token,
                        "eval",
                        &EvalReq {
                            name,
                            queries: queries.clone(),
                        },
                    )?,
                }
            };
            if let Some(report) = newest {
                outcome
                    .failures
                    .extend(eval::newest::check(&suite.thresholds, &report));
                let entry =
                    eval::newest::entry(&report, &eval::history::digest(queries.as_bytes()));
                let path = eval::history::append(&config.data_dir, &entry)?;
                eprintln!("history: {}", path.display());
                outcome.newest = Some(report);
            }

            if json {
                println!("{}", serde_json::to_string_pretty(&outcome)?);
            } else {
                print_eval(&outcome);
            }

            if !outcome.failures.is_empty() {
                bail!("{}", outcome.failures.join("; "));
            }
        }
        Command::Search { .. }
        | Command::Get { .. }
        | Command::Context { .. }
        | Command::Capture { .. }
        | Command::Login { .. } => {
            unreachable!("handled in main")
        }
        Command::Remember { .. }
        | Command::Edit { .. }
        | Command::Forget { .. }
        | Command::Handoff { .. }
        | Command::Save { .. } => unreachable!("handled in main"),
        Command::Rule { action } => match action {
            RuleAction::Approve {
                id,
                agent,
                session,
                idempotency_key,
            } => {
                let key = idempotency_key.clone();
                let req = Approve {
                    id,
                    agent,
                    session,
                    idempotency_key,
                };
                let sent = apply_write(
                    config_path,
                    "api/rules/approve",
                    req,
                    &key,
                    Delivery::Now,
                    write::approve,
                )?;
                print_sent(&sent)?;
            }
        },
        Command::Token { action } => match action {
            TokenAction::Add { client, expires } => {
                let token = token::add_expiring(&config, &client, expires)?;
                println!("{token}");
            }
            TokenAction::List { json } => {
                let tokens = token::list(&config)?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&tokens)?);
                } else {
                    print!("{}", token::table(&tokens));
                }
            }
            TokenAction::Revoke { client } => {
                token::revoke(&config, &client)?;
                println!("revoked the token of {client}");
            }
        },
        Command::Import { source } => match source {
            ImportSource::ClaudeMemory { from, home } => {
                let home = match home {
                    Some(home) => home,
                    None => import::default_home()?,
                };
                let from = from.unwrap_or_else(|| import::default_claude_projects(&home));
                let stats = import::claude_memory(&config, &from, &home)?;
                println!(
                    "import claude-memory: {} written, {} skipped, {} ignored",
                    stats.written, stats.skipped, stats.ignored
                );
            }
        },
        Command::Decay { dry_run, repos, on } => {
            let today = match on {
                Some(text) => clock::parse_day(&text)
                    .with_context(|| format!("--on {text} is not YYYY-MM-DD"))?,
                None => clock::today(),
            };
            let report = match maintenance(&config, Writer::open)? {
                Maintenance::Local(writer) => decay::run(
                    &writer,
                    &config,
                    &Options {
                        dry_run,
                        today,
                        repos,
                        scan: None,
                    },
                )?,
                Maintenance::Server { base, token } => {
                    let req = DecayReq {
                        dry_run,
                        today,
                        repos,
                    };
                    http::remote_admin(&base, &token, "decay", &req)?
                }
            };
            print_decay(&report);
        }
        Command::Consolidate { dry_run, on } => {
            let today = match on {
                Some(text) => clock::parse_day(&text)
                    .with_context(|| format!("--on {text} is not YYYY-MM-DD"))?,
                None => clock::today(),
            };
            let report = match maintenance(&config, Writer::open)? {
                Maintenance::Local(writer) => {
                    consolidate::run(&writer, &config, consolidate::Options { dry_run, today })?
                }
                Maintenance::Server { base, token } => {
                    let req = DayReq { dry_run, today };
                    http::remote_admin(&base, &token, "consolidate", &req)?
                }
            };
            let mode = if report.dry_run { "dry run" } else { "applied" };
            println!(
                "consolidate {mode}: {} changes, {}",
                report.changes.len(),
                report_note(report.path.as_deref())
            );
            for change in &report.changes {
                println!("{} {}: {}", change.kind, change.path, change.detail);
            }
        }
        Command::Lint { scopes: true, .. } => {
            let findings = lint::scopes(&config);
            println!("lint: {} findings, no report", findings.len());
            for finding in &findings {
                println!("scope {}: {}", finding.path, finding.detail);
            }
        }
        Command::Lint { on, .. } => {
            let today = match on {
                Some(text) => clock::parse_day(&text)
                    .with_context(|| format!("--on {text} is not YYYY-MM-DD"))?,
                None => clock::today(),
            };
            let report = match maintenance(&config, Writer::open)? {
                Maintenance::Local(writer) => lint::run(&writer, &config, lint::Options { today })?,
                Maintenance::Server { base, token } => {
                    let req = DayReq {
                        dry_run: false,
                        today,
                    };
                    http::remote_admin(&base, &token, "lint", &req)?
                }
            };
            println!(
                "lint: {} findings, {}",
                report.findings.len(),
                report_note(report.path.as_deref())
            );
            for finding in &report.findings {
                println!(
                    "{} {}: {}",
                    finding.kind.as_str(),
                    finding.path,
                    finding.detail
                );
            }
            if report.failed() {
                process::exit(1);
            }
        }
        Command::Restore { id } => {
            let written = match maintenance(&config, Writer::open)? {
                Maintenance::Local(writer) => decay::restore(&writer, &id)?,
                Maintenance::Server { base, token } => {
                    let req = RestoreReq { id };
                    http::remote_admin(&base, &token, "restore", &req)?
                }
            };
            print_written(&written)?;
        }
        Command::Collect {
            home,
            claude,
            codex,
            opencode,
            grok,
            agent,
            limit,
            ..
        } => {
            let opts = collect_opts(home, claude, codex, opencode, grok, agent.as_deref(), limit)?;
            print_collect(session::collect(&config, &opts)?);
        }
        // main takes this one, so the bridge starts without reading a config file
        Command::Mcp { .. }
        | Command::Eval {
            action: Some(_), ..
        }
        | Command::Setup { .. }
        | Command::Start { .. }
        | Command::Stop
        | Command::Source { .. }
        | Command::Models { .. }
        | Command::Code { .. } => unreachable!(),
        Command::Export {
            out,
            valid_percent,
            max_bytes,
            skip_projects,
        } => {
            let opts = export::Options {
                out,
                valid_percent: usize::from(valid_percent),
                max_bytes,
                skip_projects,
            };
            let report = export::export(&config, &opts)?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Command::Distill {
            file,
            limit,
            reduce,
        } => {
            let client = Client::from_config(&config)?;
            let mapped = if let Some(file) = file {
                let learnings = distill::map_file(&client, &file)?;
                vec![(file, learnings)]
            } else {
                distill::map_raw(&client, &config, limit)?
            };
            if reduce {
                let mut rows = Vec::new();
                for (path, learnings) in mapped {
                    rows.push((reduce::session_ref(&path)?, learnings));
                }
                let writer = Writer::open(&config)?;
                let run = format!("distill-{}", clock::now_utc());
                let reduced = reduce::reduce(&writer, &Access::all(), &run, &rows)?;
                println!(
                    "reduce: {} learnings, {} merged, {} topics written",
                    reduced.candidates,
                    reduced.merged,
                    reduced.written.len()
                );
                for written in &reduced.written {
                    println!("  {}", written.path);
                }
                return Ok(());
            }
            let mut rows = Vec::new();
            for (path, learnings) in mapped {
                let mut value = serde_json::to_value(learnings)?;
                if let serde_json::Value::Object(fields) = &mut value {
                    fields.insert(
                        "path".to_string(),
                        serde_json::Value::String(path.display().to_string()),
                    );
                }
                rows.push(value);
            }
            println!("{}", serde_json::to_string_pretty(&rows)?);
        }
    }
    Ok(())
}

/// Whether `brain purge` asks before it purges
#[derive(Clone, Copy, PartialEq, Eq)]
enum Confirm {
    Ask,
    /// `--yes`
    Given,
}

/// Shows what goes, asks on the terminal unless `--yes`, then purges here or on the server beside
fn purge_target(config: &Config, target: &str, confirm: Confirm) -> anyhow::Result<()> {
    // The server cannot resolve a path relative to this shell's folder
    let target = match Path::new(target) {
        rel if rel.is_relative() && rel.exists() => path::absolute(rel)?.display().to_string(),
        _ => target.to_string(),
    };
    let place = maintenance(config, Writer::open)?;
    let plan = match &place {
        Maintenance::Local(_) => purge::plan(config, &target)?,
        Maintenance::Server { base, token } => {
            let ask = PurgeReq {
                target: target.clone(),
                confirm: None,
                rev: None,
            };
            http::remote_admin::<Purged>(base, token, "purge", &ask)?.plan
        }
    };
    print!("{}", purge_preview(&plan));
    if confirm == Confirm::Ask {
        let stdin = io::stdin();
        let terminal = stdin.is_terminal();
        confirm_purge(terminal.then(|| stdin.lock()).as_mut())?;
    }

    let req = PurgeReq {
        target,
        confirm: Some(plan.id.clone()),
        rev: Some(plan.rev),
    };
    let done = match place {
        Maintenance::Local(writer) => purge::run(config, &writer, req, "cli")?,
        Maintenance::Server { base, token } => {
            http::remote_admin::<Purged>(&base, &token, "purge", &req)?
        }
    };
    println!("purged {} {}", done.plan.id, done.plan.path);
    println!("A purge cannot reach these:");
    for line in purge::unreached(&done.plan) {
        println!("- {line}");
    }
    Ok(())
}

fn purge_preview(plan: &Plan) -> String {
    let mut out = format!(
        "This purge removes the {} {}
",
        plan.kind.as_str(),
        plan.id
    );
    let _ = writeln!(out, "  path    {}", plan.path);
    let _ = writeln!(out, "  file    {}", plan.file.display());
    let _ = writeln!(out, "  title   {}", plan.title);
    match &plan.project {
        Some(project) => {
            let _ = writeln!(out, "  scope   {} ({project})", plan.scope);
        }
        None => {
            let _ = writeln!(out, "  scope   {}", plan.scope);
        }
    }
    let _ = writeln!(out, "  chunks  {}", plan.chunks);
    let _ = writeln!(
        out,
        "with its full-text rows, vectors and links. The ledger keeps one line with the id and path"
    );
    out
}

/// Reads `yes` from the terminal. Without one it refuses, so a script never purges by accident
fn confirm_purge(terminal: Option<&mut impl io::BufRead>) -> anyhow::Result<()> {
    let Some(input) = terminal else {
        bail!("brain purge asks on a terminal, and there is none. Run it with --yes to purge");
    };
    eprint!("Type yes to purge it for good: ");
    let mut answer = String::new();
    input.read_line(&mut answer)?;
    if !matches!(answer.trim(), "y" | "yes") {
        bail!("not purged");
    }

    Ok(())
}

fn report_note(path: Option<&str>) -> String {
    path.map_or_else(|| "no report".into(), |path| format!("report {path}"))
}

fn print_decay(report: &Report) {
    let mode = if report.dry_run { "dry run" } else { "applied" };
    println!(
        "decay {mode}: {} moves, {}",
        report.moves.len(),
        report_note(report.path.as_deref())
    );
    for next in &report.moves {
        println!(
            "{} {} {} -> {}: {}",
            next.id, next.path, next.from, next.to, next.reason
        );
    }
    for repo in &report.unjudged {
        println!("unjudged {repo}");
    }
}

fn print_stats(verb: &str, stats: ingest::Stats) {
    println!(
        "{verb}: {} upserted, {} skipped, {} deleted",
        stats.upserted, stats.skipped, stats.deleted
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn purge_asks_on_a_terminal_and_refuses_without_one() {
        let err = confirm_purge(None::<&mut &[u8]>).unwrap_err();
        assert!(format!("{err:#}").contains("--yes"), "{err:#}");
        assert!(
            confirm_purge(Some(&mut &b"no\n"[..])).is_err(),
            "only yes purges"
        );
        assert!(
            confirm_purge(Some(&mut &b"\n"[..])).is_err(),
            "an empty answer does not purge"
        );
        confirm_purge(Some(&mut &b"yes\n"[..])).unwrap();
    }

    #[test]
    fn a_run_with_no_report_names_no_path() {
        assert_eq!(report_note(None), "no report");
        assert_eq!(
            report_note(Some("inbox/lint-2026-10-29.md")),
            "report inbox/lint-2026-10-29.md"
        );
    }
}
