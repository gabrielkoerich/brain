mod cli;

use std::io;
use std::path::PathBuf;

use brain::client::discover::Consent;
use brain::eval::copy::{self, Kind};
use brain::eval::{self, EVAL_VECTOR_WAIT};
use brain::ml::device::Device;
use brain::read::search::{Part, trace};
use brain::store::filters::QUERY_VECTOR_WAIT;
use brain::vault::capture::Target;
use brain::{
    ml::{jail, models},
    read::hook,
    vault::import,
};
use clap::{Parser, Subcommand};

use self::cli::brain_token;
use self::cli::eval::{
    EvalAction, MemoryAction, codemap, finish_debug, kept_options, record_history,
};
use self::cli::maintenance::{ImportSource, ModelsAction, RuleAction, TokenAction, run};
use self::cli::read::{
    CodeAction, FilterArgs, HookFormat, Output, Via, code, context, context_hook, get,
    handoff_read, search,
};
use self::cli::serve::bridge;
use self::cli::setup::{login, setup, setup_all};
use self::cli::source::{SourceAction, source};
use self::cli::start::{config_path, start, stop};
use self::cli::write::{
    HandoffAction, HandoffWrite, capture, collect_skips_config, run_collect_job, save, save_hook,
    write_command,
};

/// One knowledge base for every agent
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// The config file. Defaults to `BRAIN_CONFIG`, then brain.toml here, then
    /// ~/.config/brain/brain.toml, which `brain start` writes
    #[arg(short, long, env = "BRAIN_CONFIG", global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Walk every source and update the index
    Ingest,
    /// Drop both databases and rebuild them from the files
    Reindex {
        /// Rebuild even while a source with indexed docs is missing, which drops its docs
        #[arg(long)]
        force: bool,
    },
    /// Read the links of every indexed note again and write them, with no chunking or embedding
    Relink,
    /// Add, list and remove the folders brain indexes
    Source {
        #[command(subcommand)]
        action: SourceAction,
    },
    /// Delete the docs of a source that is empty or gone on purpose
    ForgetSource {
        /// Source name from brain.toml
        name: String,
    },
    /// Remove one note or one session for good: its file and every row that holds it. Owner only
    Purge {
        /// Doc id such as index:12, doc path, file path, or session id
        target: String,
        /// Purge without asking on the terminal
        #[arg(long)]
        yes: bool,
    },
    /// Run the server in the background, now and at each login. With no config it writes one that
    /// keeps the vault and the index in ~/.local/share/brain
    Start {
        /// Address the server listens on
        #[arg(long, default_value = "127.0.0.1:8787")]
        listen: String,
    },
    /// Stop the background server and remove it from login
    Stop,
    /// Watch sources and serve the HTTP API
    Serve {
        /// Address to listen on
        #[arg(long, default_value = "127.0.0.1:8787")]
        listen: String,
        /// Grants file, which must exist. Defaults to acl.toml next to the config, and with no file
        /// there every token has full access
        #[arg(long)]
        acl: Option<PathBuf>,
    },
    /// Bridge stdio MCP to the server, adding the current project
    Mcp {
        /// Server base URL. Defaults to `BRAIN_URL`
        #[arg(long)]
        url: Option<String>,
        /// Project to add to calls. Defaults to the git remote of the cwd
        #[arg(long)]
        project: Option<String>,
    },
    /// Connect this machine: find the server and log in when needed, check that it answers, then add
    /// brain to every installed agent. With an agent, only add brain to that agent's config
    Setup {
        /// claude, codex, opencode, pi, grok or cursor. Without one, every agent that is installed
        #[arg(value_parser = brain::client::setup::AGENTS)]
        agent: Option<String>,
        /// Home that holds the agent's config (default: $HOME)
        #[arg(long)]
        home: Option<PathBuf>,
        /// Server base URL to log in to, with the token on stdin or typed on the terminal. Without
        /// it a machine with no login looks for the server on its tailnet, then asks
        #[arg(long, conflicts_with = "agent")]
        url: Option<String>,
        /// Use the server discovery found even when its name is not one the tailnet vouches for
        #[arg(long, conflicts_with = "agent")]
        yes: bool,
    },
    /// Find notes by keyword
    Search {
        query: String,
        #[command(flatten)]
        filters: FilterArgs,
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
        /// Open the index read-only and ignore `BRAIN_URL`, so a check beside a running server opens no writer
        #[arg(long)]
        reader: bool,
        /// After the hits, print why they ranked as they did: each list, the fused order, the
        /// reranker, the boosts and what was dropped. With `--json` the trace is in the JSON
        #[arg(long)]
        trace: bool,
    },
    /// Measure search quality and speed against a query file
    #[command(args_conflicts_with_subcommands = true)]
    Eval {
        #[command(subcommand)]
        action: Option<EvalAction>,
        /// Queries, their expected doc paths and the thresholds
        #[arg(long, default_value = "eval/queries.toml")]
        file: PathBuf,
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
    },
    /// Print one note with its links and backlinks
    Get {
        /// Doc id, such as 12 or personal:12
        id: String,
        /// Print only this heading's section or ^id block
        #[arg(long)]
        section: Option<String>,
        /// Print only these lines of a note, such as 120-180
        #[arg(long, conflicts_with_all = ["section", "turns"])]
        lines: Option<String>,
        /// Print only these turns of a session, such as 40-60, at most 60
        #[arg(long, conflicts_with_all = ["section", "lines"])]
        turns: Option<String>,
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
    },
    /// Print the always-rules, profile, project index and handoff
    Context {
        /// Repo name, such as infra or webapp. Defaults to the project of the cwd
        #[arg(long)]
        project: Option<String>,
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
        /// Run as a hook: exit 0 on any error, print only that brain is unreachable, and add the
        /// repo map of the cwd, read from the local code index
        #[arg(long)]
        hook: bool,
        /// The directory the session started in, for the project and the repo map (default: the cwd)
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// With --hook, print Codex's `SessionStart` JSON instead of text
        #[arg(long)]
        codex: bool,
        /// The session that is starting, left out of Recent sessions. With --hook it defaults to the
        /// `session_id` of the hook's JSON on stdin
        #[arg(long)]
        session: Option<String>,
    },
    /// Save the server URL and a token from stdin to the credentials file
    Login {
        /// Server base URL
        #[arg(long)]
        url: String,
    },
    /// Add a note. The same name supersedes the active note
    Remember {
        /// The file name, made from the title or the first words when absent
        #[arg(long, default_value = "", hide_default_value = true)]
        name: String,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        body: String,
        #[arg(long = "type")]
        doc_type: Option<String>,
        /// global, project, personal or finance. Default: project with --project, else global
        #[arg(long)]
        scope: Option<String>,
        #[arg(long)]
        project: Option<String>,
        /// With --type learning, append to this topic's learnings
        #[arg(long)]
        topic: Option<String>,
        /// Default: `BRAIN_AGENT`, else cli
        #[arg(long)]
        agent: Option<String>,
        /// Default: `BRAIN_SESSION`, else a new id per run
        #[arg(long)]
        session: Option<String>,
        /// Default: a hash of the arguments
        #[arg(long)]
        idempotency_key: Option<String>,
        /// Write a normal note and add it to the proposal list
        #[arg(long)]
        propose_always: bool,
        /// Create an always-rule. Needs the owner
        #[arg(long)]
        always: bool,
        /// Send now and print the server's reply, instead of saving it to send in the background
        #[arg(long)]
        wait: bool,
    },
    /// Replace one section, or the whole body without --section
    Edit {
        /// Doc id, such as index:12
        id: String,
        #[arg(long)]
        rev: i64,
        #[arg(long)]
        section: Option<String>,
        #[arg(long)]
        body: String,
        #[arg(long)]
        force: bool,
        /// Default: `BRAIN_AGENT`, else cli
        #[arg(long)]
        agent: Option<String>,
        /// Default: `BRAIN_SESSION`, else a new id per run
        #[arg(long)]
        session: Option<String>,
        /// Default: a hash of the arguments
        #[arg(long)]
        idempotency_key: Option<String>,
        /// Send now and print the server's reply, instead of saving it to send in the background
        #[arg(long)]
        wait: bool,
    },
    /// Mark a note superseded and record the reason
    Forget {
        /// Doc id, such as index:12
        id: String,
        #[arg(long)]
        rev: i64,
        #[arg(long)]
        reason: String,
        /// Default: `BRAIN_AGENT`, else cli
        #[arg(long)]
        agent: Option<String>,
        /// Default: `BRAIN_SESSION`, else a new id per run
        #[arg(long)]
        session: Option<String>,
        /// Default: a hash of the arguments
        #[arg(long)]
        idempotency_key: Option<String>,
        /// Send now and print the server's reply, instead of saving it to send in the background
        #[arg(long)]
        wait: bool,
    },
    /// Append a timestamped bullet to today's daily note, or drop a note in the inbox. Needs the owner token
    Capture {
        /// The text, read from stdin when absent
        text: Option<String>,
        #[arg(long)]
        url: Option<String>,
        /// The link's title
        #[arg(long)]
        title: Option<String>,
        /// Send it to the inbox instead of today's note
        #[arg(long)]
        inbox: bool,
    },
    /// Overwrite the project's handoff note with --body, or print it without
    #[command(args_conflicts_with_subcommands = true)]
    Handoff {
        #[command(flatten)]
        write: HandoffWrite,
        #[command(subcommand)]
        action: Option<HandoffAction>,
    },
    /// Owner actions for always-rules
    Rule {
        #[command(subcommand)]
        action: RuleAction,
    },
    /// Manage bearer tokens
    Token {
        #[command(subcommand)]
        action: TokenAction,
    },
    /// Copy external notes into the vault
    Import {
        #[command(subcommand)]
        source: ImportSource,
    },
    /// Score notes and move them through stale and archived
    Decay {
        /// Write the report and leave every note as it is
        #[arg(long)]
        dry_run: bool,
        /// Checkouts named by project, for broken references
        #[arg(long)]
        repos: Option<PathBuf>,
        /// Score as of this day, YYYY-MM-DD
        #[arg(long)]
        on: Option<String>,
    },
    /// Promote shared rules, merge duplicates, fix relative dates, cap indexes and compile learnings
    Consolidate {
        /// Write the report and leave every note as it is
        #[arg(long)]
        dry_run: bool,
        /// Run as of this day, YYYY-MM-DD
        #[arg(long)]
        on: Option<String>,
    },
    /// Find contradictions, stale claims and orphan notes, and check the always-rules caps
    Lint {
        /// Lint as of this day, YYYY-MM-DD
        #[arg(long)]
        on: Option<String>,
        /// Only list the notes whose scope brain does not know, from the files and with no server
        #[arg(long, conflicts_with = "on")]
        scopes: bool,
    },
    /// Put an archived or pruned note back to active
    Restore {
        /// Doc id, such as index:12
        id: String,
    },
    /// Parse agent sessions and write redacted archives to raw/
    Collect {
        /// Home used to map worktrees to repos (default: $HOME)
        #[arg(long)]
        home: Option<PathBuf>,
        /// Claude projects directory (default: ~/.claude/projects)
        #[arg(long)]
        claude: Option<PathBuf>,
        /// Codex sessions directory (default: ~/.codex/sessions)
        #[arg(long)]
        codex: Option<PathBuf>,
        /// opencode database (default: ~/.local/share/opencode/opencode.db)
        #[arg(long)]
        opencode: Option<PathBuf>,
        /// grok sessions directory (default: ~/.grok/sessions)
        #[arg(long)]
        grok: Option<PathBuf>,
        /// Collect from this agent only
        #[arg(long, value_parser = ["claude", "codex", "opencode", "grok"])]
        agent: Option<String>,
        /// Stop after this many sessions per agent
        #[arg(long)]
        limit: Option<usize>,
        /// Folder whose files are uploaded to the server inbox (default: ~/Brain/Inbox)
        #[arg(long)]
        inbox: Option<PathBuf>,
        /// Send the spooled pushes and read no sources
        #[arg(long, conflicts_with_all = ["install", "uninstall", "status"])]
        flush: bool,
        /// Print the spool count and the oldest entry's time
        #[arg(long, conflicts_with_all = ["install", "uninstall"])]
        status: bool,
        /// Write a launchd agent that runs collect on a timer
        #[arg(long, conflicts_with = "uninstall")]
        install: bool,
        /// Remove the launchd agent
        #[arg(long)]
        uninstall: bool,
    },
    /// Manage the search models
    Models {
        #[command(subcommand)]
        action: ModelsAction,
    },
    /**
     * Send the spooled writes and sessions. With --session, push that session too and ask the server
     * to distill it into learnings and a handoff
     **/
    Save {
        /// The agent session id
        #[arg(long)]
        session: Option<String>,
        /// The Claude transcript of the session
        #[arg(long, requires = "session")]
        transcript: Option<PathBuf>,
        /// Run as a Stop or `PreCompact` hook: start a detached save for the hook's session and exit
        #[arg(long, conflicts_with_all = ["session", "transcript"])]
        hook: bool,
    },
    /// Turn collected sessions into JSON learnings
    Distill {
        /// One raw session markdown file. Default: every file under `data_dir/raw`
        #[arg(long)]
        file: Option<PathBuf>,
        /// Stop after this many sessions
        #[arg(long)]
        limit: Option<usize>,
        /// Dedup the learnings and append them to the learnings topics
        #[arg(long)]
        reduce: bool,
    },
    /// Write agent sessions and notes as chat JSONL for a fine-tune, leaving personal and finance out
    Export {
        /// The folder train.jsonl and valid.jsonl go to
        out: PathBuf,
        /// The newest docs held out in valid.jsonl, in percent
        #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u8).range(0..=50))]
        valid_percent: u8,
        /// The most bytes of text in one example. A longer session is split into windows
        #[arg(long, default_value_t = 24_000)]
        max_bytes: usize,
        /// Leave this project out, such as one whose sessions read personal notes. Repeat for more
        #[arg(long = "skip-project", value_name = "PROJECT")]
        skip_projects: Vec<String>,
    },
    /// The local code index of the repos agents work in, kept in code.db in the state folder
    Code {
        #[command(subcommand)]
        action: CodeAction,
    },
}

fn main() -> anyhow::Result<()> {
    let mut cli = Cli::parse();
    if collect_skips_config(&cli) {
        return run_collect_job(&cli);
    }
    let config = config_path(cli.config.take());
    match cli.command {
        Command::Start { listen } => start(&config, listen),
        Command::Stop => stop(),
        // It reads and writes the config file as text
        Command::Source { action } => source(&config, action),
        // The bridge needs a URL and a token only, so an agent machine runs it with no config file
        Command::Mcp { url, project } => bridge(url, project),
        Command::Setup {
            agent: Some(agent),
            home,
            ..
        } => setup(&agent, home),
        Command::Setup {
            agent: None,
            home,
            url,
            yes,
        } => {
            let consent = if yes { Consent::Given } else { Consent::Ask };
            setup_all(&config, home, url, consent)
        }
        Command::Login { url } => login(&url),
        // A hook never fails or holds up the agent, so it starts the save and exits 0
        Command::Handoff {
            action: Some(HandoffAction::Check { hook }),
            ..
        } => {
            if hook {
                save_hook();
            }

            Ok(())
        }
        Command::Save { hook: true, .. } => {
            save_hook();
            Ok(())
        }
        Command::Save {
            session,
            transcript,
            ..
        } => save(&config, session, transcript),
        // The code index lives in the state folder and needs no config file
        Command::Code { action } => code(action),
        // The code map eval needs no config file
        Command::Eval {
            action: Some(EvalAction::Codemap { action }),
            ..
        } => codemap(action),
        // The LoCoMo eval builds its own temp index, so it needs no config file
        Command::Eval {
            action:
                Some(EvalAction::Locomo {
                    data,
                    out,
                    limit,
                    base,
                    live_wait,
                    part,
                    index,
                    copy,
                    debug,
                    load,
                }),
            ..
        } => {
            let query_wait = if live_wait {
                QUERY_VECTOR_WAIT
            } else {
                EVAL_VECTOR_WAIT
            };
            // A busy machine stops the run here, before any file is written
            let (seen, read) = load.check()?;
            let mut log = eval::debug::Log::open(
                &debug.paths(out.as_deref(), "locomo"),
                eval::debug::Start {
                    seen: Some(seen),
                    read: Some(read),
                    vector_wait: Some(query_wait),
                    depth: debug.depth,
                },
            )?;
            let copy = copy.make(Kind::Kept)?;
            let ran = copy::run_in(copy, |copy| {
                let report = eval::locomo::run(
                    &data,
                    out.as_deref(),
                    limit,
                    part.part(),
                    base.as_deref(),
                    &kept_options(&index, copy),
                    &mut log,
                )?;
                print!("{}", eval::locomo::table(&report));
                // A run cut short by --limit is not a number to keep
                if limit.is_none()
                    && let Some(entry) = eval::history::locomo(&report, part.part())
                {
                    record_history(&config, &entry);
                }

                Ok(())
            });
            // The log ends also when only the removal of the copy failed, so the run's totals print
            finish_debug(log)?;
            ran
        }
        // The reader of a debug log needs no config file
        Command::Eval {
            action: Some(EvalAction::Lost { run, base }),
            ..
        } => {
            print!("{}", eval::lost::report(&run, base.as_deref())?);
            Ok(())
        }
        // The LongMemEval eval builds its own temp index, so it needs no config file
        Command::Eval {
            action:
                Some(EvalAction::Longmemeval {
                    data,
                    out,
                    limit,
                    live_wait,
                    sample,
                    index,
                    copy,
                    debug,
                    load,
                }),
            ..
        } => {
            let query_wait = if live_wait {
                QUERY_VECTOR_WAIT
            } else {
                EVAL_VECTOR_WAIT
            };
            let selection = eval::longmemeval::Selection::new(limit, sample)?;
            let (seen, read) = load.check()?;
            let mut log = eval::debug::Log::open(
                &debug.paths(out.as_deref(), "longmemeval"),
                eval::debug::Start {
                    seen: Some(seen),
                    read: Some(read),
                    vector_wait: Some(query_wait),
                    depth: debug.depth,
                },
            )?;
            let copy = copy.make(Kind::Kept)?;
            let ran = copy::run_in(copy, |copy| {
                let report = eval::longmemeval::run(
                    &data,
                    out.as_deref(),
                    selection,
                    &kept_options(&index, copy),
                    &mut log,
                )?;
                print!("{}", eval::longmemeval::table(&report));
                if report.sample.is_none()
                    && limit.is_none()
                    && let Some(entry) = eval::history::longmemeval(&report)
                {
                    record_history(&config, &entry);
                }

                Ok(())
            });
            // The log ends also when only the removal of the copy failed, so the run's totals print
            finish_debug(log)?;
            ran
        }
        // The judge reads a report and calls an agent, so it needs no config file
        Command::Eval {
            action:
                Some(EvalAction::Judge {
                    report,
                    command,
                    protocol,
                    judge_command,
                    out,
                    cache,
                    all,
                    jobs,
                    served,
                    two_step,
                    search_loop,
                    url,
                    steps,
                    base,
                    part,
                    no_debug,
                }),
            ..
        } => {
            let state = hook::state_dir();
            let debug = if no_debug {
                None
            } else {
                eval::debug::debug_path(out.as_deref(), state.as_deref(), "judge")
            };
            let token = if search_loop {
                brain_token()?
            } else {
                String::new()
            };
            let verdicts = eval::judge::run(&eval::judge::Args {
                report: &report,
                protocol,
                command: &command,
                judge_command: judge_command.as_deref(),
                out: out.as_deref(),
                cache: cache.as_deref(),
                state: state.as_deref(),
                all,
                jobs,
                served,
                two_step,
                search_loop: url
                    .as_deref()
                    .filter(|_| search_loop)
                    .map(|url| eval::judge::Loop {
                        url,
                        token: &token,
                        steps,
                        timeout: eval::judge::SERVER_TIMEOUT,
                    }),
                part: part.part(),
                base: base.as_deref(),
                debug: debug.as_deref(),
            })?;
            print!("{}", eval::judge::table(&verdicts));
            if let Some(debug) = debug {
                eprintln!("debug log: {}", debug.display());
            }
            Ok(())
        }
        // The memory set and its judging read files and call an agent, so they need no config file
        Command::Eval {
            action:
                Some(EvalAction::Memory {
                    action:
                        MemoryAction::Questions {
                            memory,
                            command,
                            out,
                            cache,
                            jobs,
                        },
                }),
            ..
        } => {
            let state = hook::state_dir();
            let home = import::default_home()?;
            let memory = memory.unwrap_or_else(|| import::default_claude_projects(&home));
            let out = match out {
                Some(out) => out,
                None => eval::memory::state_path(state.as_deref(), "questions.json")?,
            };
            let cache = eval::memory::cache_path(cache.as_deref(), state.as_deref())?;
            let set = eval::memory::questions(&eval::memory::Writing {
                memory: &memory,
                home: &home,
                command: command.as_deref(),
                cache: &cache,
                jobs,
            })?;
            eval::memory::write_json(&out, &set)?;
            println!("{}", eval::memory::set_summary(&set));
            println!("set: {}", out.display());
            Ok(())
        }
        Command::Eval {
            action:
                Some(EvalAction::Memory {
                    action:
                        MemoryAction::Judge {
                            report,
                            command,
                            judge_command,
                            out,
                            cache,
                            jobs,
                        },
                }),
            ..
        } => {
            let state = hook::state_dir();
            let report = match report {
                Some(report) => report,
                None => eval::memory::state_path(state.as_deref(), "report.json")?,
            };
            let out = match out {
                Some(out) => out,
                None => eval::memory::state_path(state.as_deref(), "verdicts.json")?,
            };
            let cache = eval::memory::cache_path(cache.as_deref(), state.as_deref())?;
            let report: eval::memory::Report = eval::memory::read_json(&report)?;
            let verdicts = eval::memory::judge(&eval::memory::Judging {
                report: &report,
                command: &command,
                judge_command: judge_command.as_deref(),
                cache: &cache,
                jobs,
            })?;
            eval::memory::write_json(&out, &verdicts)?;
            print!("{}", eval::memory::verdict_table(&verdicts));
            println!("verdicts: {}", out.display());
            Ok(())
        }
        // Fetching models needs no config file and no data folder
        Command::Models {
            action: ModelsAction::Fetch { all },
        } => {
            let device = if all { Device::Cuda } else { Device::auto() };
            models::fetch(&mut io::stdout(), device)
        }
        Command::Models {
            action:
                ModelsAction::Bench {
                    vram_mb,
                    rerank,
                    in_sandbox: true,
                },
        } => models::bench_in_sandbox(&mut io::stdout(), vram_mb, &rerank, &jail::home()?),
        Command::Models {
            action: ModelsAction::Bench {
                vram_mb, rerank, ..
            },
        } => models::bench_sandboxed(vram_mb, &rerank, sandbox_jail::Backend::detect()),
        Command::Handoff {
            action: None,
            write,
        } if write.body.is_none() => handoff_read(&config, write.project),
        // The write commands call the server when a URL is set, which needs no config file
        Command::Remember { .. }
        | Command::Edit { .. }
        | Command::Forget { .. }
        | Command::Handoff { action: None, .. } => write_command(&config, cli.command),
        Command::Capture {
            text,
            url,
            title,
            inbox,
        } => capture(
            &config,
            text,
            url,
            title,
            if inbox { Target::Inbox } else { Target::Daily },
        ),
        // Search and get call the server when a URL is set, which needs no config file
        Command::Search {
            query,
            filters,
            json,
            reader,
            trace,
        } => search(
            &config,
            &query,
            filters,
            if json { Output::Json } else { Output::Text },
            if reader { Via::Reader } else { Via::Auto },
            trace.then_some(trace::TOP),
        ),
        Command::Get {
            id,
            section,
            lines,
            turns,
            json,
        } => {
            let part = Part {
                section: section.as_deref(),
                lines: lines.as_deref(),
                turns: turns.as_deref(),
            };
            get(
                &config,
                &id,
                part,
                if json { Output::Json } else { Output::Text },
            )
        }
        // The SessionStart hook runs on agent machines that have a URL and a token but no config file
        Command::Context {
            project,
            json,
            hook: true,
            cwd,
            codex,
            session,
        } => {
            let parsed = hook::starting_hook(hook::HOOK_INPUT_WAIT);
            let start = hook::HookStart {
                session: session.or(parsed.session),
                compact: parsed.compact,
            };
            context_hook(
                &config,
                project,
                cwd.as_deref(),
                &start,
                if json { Output::Json } else { Output::Text },
                if codex {
                    HookFormat::Codex
                } else {
                    HookFormat::Text
                },
            );
            Ok(())
        }
        Command::Context {
            project,
            json,
            hook: false,
            cwd,
            session,
            ..
        } => context(
            &config,
            project,
            cwd.as_deref(),
            session.as_deref(),
            if json { Output::Json } else { Output::Text },
        ),
        command => run(&config, command),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use brain::store::filters::Filters;
    use clap::CommandFactory;

    use super::*;
    use crate::cli::serve::acl_path;

    #[test]
    fn cli_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn sample_refuses_limit_and_index_rebuild_needs_an_index() {
        let parses = |flags: &[&str]| {
            let args = ["brain", "eval", "longmemeval", "longmemeval_s"];
            Cli::try_parse_from(args.iter().chain(flags)).is_ok()
        };
        assert!(parses(&["--sample", "5"]));
        assert!(parses(&["--limit", "20"]));
        assert!(!parses(&["--sample", "5", "--limit", "20"]));
        assert!(parses(&["--index", "kept", "--index-rebuild"]));
        assert!(!parses(&["--index-rebuild"]));
    }

    #[test]
    fn copy_of_refuses_index_and_copy_dir_needs_copy_of() {
        let evals: [&[&str]; 5] = [
            &["locomo", "locomo10.json"],
            &["longmemeval", "longmemeval_s"],
            &["sessions", "set.jsonl", "--older-than", "2026-10"],
            &["queries"],
            &["memory", "run"],
        ];
        for eval in evals {
            let parses = |flags: &[&str]| {
                let args = ["brain", "eval"].iter().chain(eval).chain(flags);
                Cli::try_parse_from(args).is_ok()
            };
            assert!(parses(&["--copy-of", "live"]), "{eval:?}");
            assert!(
                parses(&["--copy-of", "live", "--copy-dir", "/srv/tmp"]),
                "{eval:?}"
            );
            assert!(parses(&["--index", "kept"]), "{eval:?}");
            assert!(
                !parses(&["--index", "kept", "--copy-of", "live"]),
                "{eval:?} took --index with --copy-of"
            );
            assert!(
                !parses(&["--copy-dir", "/srv/tmp"]),
                "{eval:?} took --copy-dir alone"
            );
        }
    }

    #[test]
    fn cli_lists_the_commands() {
        let names: Vec<_> = Cli::command()
            .get_subcommands()
            .map(|cmd| cmd.get_name().to_string())
            .collect();
        assert_eq!(
            names,
            [
                "ingest",
                "reindex",
                "relink",
                "source",
                "forget-source",
                "purge",
                "start",
                "stop",
                "serve",
                "mcp",
                "setup",
                "search",
                "eval",
                "get",
                "context",
                "login",
                "remember",
                "edit",
                "forget",
                "capture",
                "handoff",
                "rule",
                "token",
                "import",
                "decay",
                "consolidate",
                "lint",
                "restore",
                "collect",
                "models",
                "save",
                "distill",
                "export",
                "code"
            ]
        );
        let cli = Cli::command();
        let import = cli.find_subcommand("import").unwrap();
        let import_names: Vec<_> = import
            .get_subcommands()
            .map(|cmd| cmd.get_name().to_string())
            .collect();
        assert_eq!(import_names, ["claude-memory"]);
    }

    #[test]
    fn rule_approve_defaults_the_actor() {
        let cli = Cli::try_parse_from(["brain", "rule", "approve", "index:3"]).unwrap();
        let Command::Rule {
            action:
                RuleAction::Approve {
                    id,
                    agent,
                    session,
                    idempotency_key,
                },
        } = cli.command
        else {
            panic!("not rule approve");
        };
        assert_eq!(id, "index:3");
        assert_eq!(agent, "owner");
        assert_eq!(session, "cli");
        assert_eq!(idempotency_key, "");
    }

    #[test]
    fn distill_parses_file_and_limit() {
        let cli = Cli::try_parse_from([
            "brain",
            "distill",
            "--file",
            "raw/claude/2026-10/s.md",
            "--limit",
            "3",
        ])
        .unwrap();
        let Command::Distill { file, limit, .. } = cli.command else {
            panic!("not distill");
        };
        assert_eq!(file.unwrap(), PathBuf::from("raw/claude/2026-10/s.md"));
        assert_eq!(limit, Some(3));
    }

    #[test]
    fn serve_and_token_parse() {
        let cli = Cli::try_parse_from([
            "brain",
            "--config",
            "brain.toml",
            "serve",
            "--listen",
            "0.0.0.0:8787",
            "--acl",
            "acl.toml",
        ])
        .unwrap();
        let Command::Serve { listen, acl } = cli.command else {
            panic!("not serve");
        };
        assert_eq!(listen, "0.0.0.0:8787");
        assert_eq!(acl.unwrap(), PathBuf::from("acl.toml"));

        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("brain.toml");
        assert_eq!(
            acl_path(None, &config).unwrap(),
            dir.path().join("acl.toml")
        );
        let named = dir.path().join("grants.toml");
        let err = acl_path(Some(named.clone()), &config).unwrap_err();
        assert!(err.to_string().contains("does not exist"), "{err:#}");
        fs::write(&named, "").unwrap();
        assert_eq!(acl_path(Some(named.clone()), &config).unwrap(), named);

        let cli = Cli::try_parse_from(["brain", "token", "add", "alice-cli"]).unwrap();
        let Command::Token {
            action: TokenAction::Add { client, expires },
        } = cli.command
        else {
            panic!("not token add");
        };
        assert_eq!(client, "alice-cli");
        assert_eq!(expires, None);

        let cli =
            Cli::try_parse_from(["brain", "token", "add", "laptop", "--expires", "30d"]).unwrap();
        let Command::Token {
            action: TokenAction::Add { expires, .. },
        } = cli.command
        else {
            panic!("not token add");
        };
        assert_eq!(expires, Some(2_592_000));
        assert!(
            Cli::try_parse_from(["brain", "token", "add", "laptop", "--expires", "30"]).is_err()
        );
    }

    #[test]
    fn collect_takes_one_agent_and_a_limit() {
        let cli = Cli::try_parse_from([
            "brain",
            "collect",
            "--agent",
            "codex",
            "--codex",
            "/tmp/codex",
            "--limit",
            "100",
        ])
        .unwrap();
        let Command::Collect {
            agent,
            codex,
            limit,
            claude,
            install,
            uninstall,
            ..
        } = cli.command
        else {
            panic!("not collect");
        };
        assert_eq!(agent.as_deref(), Some("codex"));
        assert_eq!(codex.unwrap(), PathBuf::from("/tmp/codex"));
        assert_eq!(limit, Some(100));
        assert!(claude.is_none());
        assert!(!install);
        assert!(!uninstall);
        assert!(Cli::try_parse_from(["brain", "collect", "--agent", "pi"]).is_err());
        let cli = Cli::try_parse_from(["brain", "collect", "--install"]).unwrap();
        let Command::Collect { install, .. } = cli.command else {
            panic!("not collect");
        };
        assert!(install);
        assert!(Cli::try_parse_from(["brain", "collect", "--install", "--uninstall"]).is_err());
    }

    #[test]
    fn collect_takes_an_inbox_folder() {
        let cli = Cli::try_parse_from(["brain", "collect", "--inbox", "/tmp/in"]).unwrap();
        let Command::Collect { inbox, .. } = cli.command else {
            panic!("not collect");
        };
        assert_eq!(inbox.unwrap(), PathBuf::from("/tmp/in"));
    }

    #[test]
    fn context_requires_the_project() {
        let cli = Cli::try_parse_from(["brain", "context", "--project", "infra"]).unwrap();
        let Command::Context { project, json, .. } = cli.command else {
            panic!("not context");
        };
        assert_eq!(project.as_deref(), Some("infra"));
        assert!(!json);
        let cli = Cli::try_parse_from(["brain", "context"]).unwrap();
        let Command::Context { project, .. } = cli.command else {
            panic!("not context");
        };
        assert_eq!(project, None);
    }

    #[test]
    fn eval_defaults_to_the_repo_query_file() {
        let cli = Cli::try_parse_from(["brain", "eval"]).unwrap();
        let Command::Eval { file, json, .. } = cli.command else {
            panic!("not an eval");
        };
        assert_eq!(file, PathBuf::from("eval/queries.toml"));
        assert!(!json);
        let cli = Cli::try_parse_from(["brain", "eval", "--json"]).unwrap();
        let Command::Eval { json, .. } = cli.command else {
            panic!("not an eval");
        };
        assert!(json);
    }

    #[test]
    fn eval_memory_judge_needs_a_command_and_questions_does_not() {
        assert!(Cli::try_parse_from(["brain", "eval", "memory", "judge"]).is_err());
        let cli = Cli::try_parse_from(["brain", "eval", "memory", "questions"]).unwrap();
        let Command::Eval {
            action:
                Some(EvalAction::Memory {
                    action: MemoryAction::Questions { command, jobs, .. },
                }),
            ..
        } = cli.command
        else {
            panic!("not eval memory questions");
        };
        assert_eq!(command, None);
        assert_eq!(jobs, 4);
    }

    #[test]
    fn search_takes_every_filter() {
        let cli = Cli::try_parse_from([
            "brain",
            "search",
            "café",
            "--project",
            "shop",
            "--source",
            "notes",
            "--scope",
            "global",
            "--type",
            "learning",
            "--status",
            "any",
            "--boost-project",
            "shop",
            "--limit",
            "3",
            "--no-rerank",
            "--json",
        ])
        .unwrap();
        let Command::Search {
            query,
            filters,
            json,
            ..
        } = cli.command
        else {
            panic!("not a search");
        };
        assert_eq!(query, "café");
        assert!(json);
        let filters: Filters = filters.into();
        assert_eq!(filters.project.as_deref(), Some("shop"));
        assert_eq!(filters.source.as_deref(), Some("notes"));
        assert_eq!(filters.scope.as_deref(), Some("global"));
        assert_eq!(filters.doc_type.as_deref(), Some("learning"));
        assert_eq!(filters.status.as_deref(), Some("any"));
        assert_eq!(filters.boost_project.as_deref(), Some("shop"));
        assert_eq!(filters.limit, 3);
        assert!(!filters.rerank);
    }

    #[test]
    fn rerank_is_on_until_no_rerank_is_passed() {
        let cli = Cli::try_parse_from(["brain", "search", "café"]).unwrap();
        let Command::Search { filters, .. } = cli.command else {
            panic!("not a search");
        };
        assert!(Filters::from(filters).rerank);
        assert!(Cli::try_parse_from(["brain", "search", "café", "--rerank", "false"]).is_err());
    }
}
