use std::env;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use brain::config::Config;
use brain::read::code::{CodeIndex, Mode, StartMap};
use brain::read::search::{self, Hit, Note, Part, Ref, trace};
use brain::serve::http::LocalServer;
use brain::store::filters::{Ask, DETAILED_HITS, Filters, QUERY_VECTOR_WAIT};
use brain::store::sqlite::{self, WriterBusy};
use brain::text::operators::DocFilter;
use brain::vault::session::{Spool, UNREACHABLE};
use brain::{
    config,
    read::{code, context, hook},
    serve::http,
    vault::session,
};
use clap::{Args, Subcommand};

use super::{brain_token, brain_url, need, project};

#[derive(Subcommand)]
pub(crate) enum CodeAction {
    /// Index the worktree that holds a directory, parsing only files no view has yet
    Index {
        /// Any directory in the worktree. Defaults to the current one
        path: Option<PathBuf>,
        /// Seconds to wait for another indexer, which indexes the queued worktree when this gives up
        #[arg(long, default_value_t = brain::read::code::INDEX_WAIT.as_secs())]
        wait: u64,
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
    },
    /// Print the repo map: the best ranked definitions under their files, cut to a token budget
    Map {
        /// Files to rank from, such as the ones being edited
        #[arg(long = "focus")]
        focus: Vec<String>,
        /// Words whose names and files rank higher
        #[arg(long)]
        query: Option<String>,
        #[arg(long, default_value_t = brain::read::code::BUDGET_DEFAULT)]
        budget: usize,
        /// Any directory in the worktree. Defaults to the current one
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Print where a symbol is defined
    Where {
        symbol: String,
        /// Any directory in the worktree. Defaults to the current one
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Print the lines that use a symbol, matched by name
    Refs {
        symbol: String,
        #[arg(long, default_value_t = brain::read::code::REFS_DEFAULT)]
        limit: usize,
        /// Any directory in the worktree. Defaults to the current one
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Print the files a file uses and the files that use it
    Related {
        file: String,
        /// Any directory in the worktree. Defaults to the current one
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Print the definitions and references of a name in the current worktree
    Find {
        name: String,
        /// Any directory in the worktree. Defaults to the current one
        #[arg(long)]
        path: Option<PathBuf>,
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
    },
}

#[derive(Args)]
pub(crate) struct FilterArgs {
    /// global, project, personal or finance
    #[arg(long)]
    scope: Option<String>,
    #[arg(long)]
    project: Option<String>,
    /// Source name from the config, such as vault or notes
    #[arg(long)]
    source: Option<String>,
    #[arg(long = "type")]
    doc_type: Option<String>,
    /// active, stale, archived, superseded, or any
    #[arg(long)]
    status: Option<String>,
    /// Boost this project without hiding the others
    #[arg(long)]
    boost_project: Option<String>,
    #[arg(long, default_value_t = 10)]
    limit: usize,
    /// Skip the cross-encoder over the top 20 and return RRF order
    #[arg(long = "no-rerank", action = clap::ArgAction::SetFalse)]
    rerank: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Output {
    Text,
    Json,
}

/// `Reader` opens the index read-only and never calls a server, even with `BRAIN_URL` set
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Via {
    Auto,
    Reader,
}

pub(crate) fn search(
    config_path: &Path,
    query: &str,
    filters: FilterArgs,
    output: Output,
    via: Via,
    trace_rows: Option<usize>,
) -> anyhow::Result<()> {
    let mut filters: Filters = filters.into();
    if filters.project.is_none() && filters.boost_project.is_none() {
        filters.boost_project = project::current();
    }
    filters.debug.rows = trace_rows;

    let url = match via {
        Via::Reader => None,
        Via::Auto => brain_url()?,
    };
    let result = match url {
        None if via == Via::Reader => {
            search::search_reader(&config::load(config_path)?, query, &filters)?
        }
        Some(base) => reachable(http::remote_search(&base, &brain_token()?, query, &filters))?,
        None => read_here(
            config_path,
            |base, token| http::remote_search(base, token, query, &filters),
            |config| search::search(config, query, &filters),
        )?,
    };
    if output == Output::Json {
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else {
        print_hits(&result.hits);
        if let Some(record) = &result.trace {
            print!("\n{}", trace::table(record));
        }
    }
    if trace_rows.is_some() && result.trace.is_none() {
        eprintln!("no trace: the server returns one only to the owner's token");
    }
    Ok(())
}

pub(crate) fn get(
    config_path: &Path,
    id: &str,
    part: Part<'_>,
    output: Output,
) -> anyhow::Result<()> {
    let note = match brain_url()? {
        Some(base) => reachable(http::remote_get(&base, &brain_token()?, id, part))?,
        None => read_here(
            config_path,
            |base, token| http::remote_get(base, token, id, part),
            |config| search::get_local(config, id, part),
        )?,
    };
    if output == Output::Json {
        println!("{}", serde_json::to_string_pretty(&note)?);
    } else {
        print_note(&note);
    }
    Ok(())
}

/// `brain handoff --project <repo>` with no `--body` prints the handoff and writes nothing
pub(crate) fn handoff_read(config_path: &Path, project: Option<String>) -> anyhow::Result<()> {
    let project = need(project, "project")?;
    let note = match brain_url()? {
        Some(base) => reachable(http::remote_handoff(&base, &brain_token()?, &project))?,
        None => read_here(
            config_path,
            |base, token| http::remote_handoff(base, token, &project),
            |config| context::handoff_here(config, &project),
        )?,
    };
    match note {
        Some(note) => print_note(&note),
        None => println!("{}", context::no_handoff(&project)),
    }
    Ok(())
}

pub(crate) fn context(
    config_path: &Path,
    project: Option<String>,
    cwd: Option<&Path>,
    session: Option<&str>,
    output: Output,
) -> anyhow::Result<()> {
    print!(
        "{}",
        context_text(config_path, project, cwd, session, output)?
    );
    Ok(())
}

/// What `brain context` prints, so the hook can add the repo map to it
fn context_text(
    config_path: &Path,
    project: Option<String>,
    cwd: Option<&Path>,
    session: Option<&str>,
    output: Output,
) -> anyhow::Result<String> {
    let project = context_project(project, cwd)?;
    let ctx = match brain_url()? {
        Some(base) => {
            let token = brain_token()?;
            if Spool::from_env().is_some_and(|spool| spool.has_writes()) {
                hook::send_later();
            }
            match http::remote_context(&base, &token, &project, session) {
                Ok(ctx) => ctx,
                // A session always starts, so the agent learns brain is down and goes on
                Err(err) if session::unreachable(&err) => {
                    return Ok(format!("{UNREACHABLE}\n"));
                }
                Err(err) => return Err(err),
            }
        }
        None => read_here(
            config_path,
            |base, token| http::remote_context(base, token, &project, session),
            |config| context::load(config, &project, session),
        )?,
    };
    if output == Output::Json {
        Ok(format!("{}\n", serde_json::to_string_pretty(&ctx)?))
    } else {
        Ok(ctx.text)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum HookFormat {
    Text,
    Codex,
}

/**
 * The `SessionStart` hook: the session context, then the repo map of the cwd. The map starts first
 * and runs beside the context call, and the hook waits for it only until its own limit. A compact
 * start prepends one line that names the session to search. Nothing here fails or prints an error,
 * so a session always starts
 **/
pub(crate) fn context_hook(
    config_path: &Path,
    project: Option<String>,
    cwd: Option<&Path>,
    start: &hook::HookStart,
    output: Output,
    format: HookFormat,
) {
    let map = cwd
        .map(Path::to_path_buf)
        .or_else(|| env::current_dir().ok())
        .filter(|_| output == Output::Text && Mode::from_env().map())
        .map(code::start_map);
    let mut text = context_text(config_path, project, cwd, start.session.as_deref(), output)
        .unwrap_or_default();
    if let Some(map) = map.and_then(StartMap::finish) {
        if !text.is_empty() {
            if !text.ends_with('\n') {
                text.push('\n');
            }

            text.push('\n');
        }

        text.push_str("# Code map\n\n");
        text.push_str(&map);
        text.push('\n');
    }

    if start.compact
        && let Some(session) = start.session.as_deref()
    {
        let mut combined = hook::compact_line(session);
        combined.push('\n');
        if !text.is_empty() {
            combined.push('\n');
            combined.push_str(&text);
        }

        text = combined;
    }

    if format == HookFormat::Codex {
        let json = serde_json::json!({
            "hookSpecificOutput": {
                "hookEventName": "SessionStart",
                "additionalContext": text,
            }
        });
        println!("{json}");
    } else {
        print!("{text}");
    }
}

/// A read while the server is down fails with one line that says writes are still safe
fn reachable<T>(result: anyhow::Result<T>) -> anyhow::Result<T> {
    result.map_err(|err| {
        if session::unreachable(&err) {
            anyhow::anyhow!(UNREACHABLE)
        } else {
            err
        }
    })
}

fn context_project(project: Option<String>, cwd: Option<&Path>) -> anyhow::Result<String> {
    project
        .or_else(|| match cwd {
            Some(dir) => project::current_in(dir),
            None => project::current(),
        })
        .context("no project: pass --project, or run inside a git checkout")
}

pub(crate) fn code(action: CodeAction) -> anyhow::Result<()> {
    let index = CodeIndex::local()?;
    let here = || env::current_dir().context("no current directory");
    match action {
        CodeAction::Index { path, wait, json } => {
            let dir = path.map_or_else(here, Ok)?;
            let stats = index.index(&dir, Duration::from_secs(wait))?;
            if json {
                println!("{}", serde_json::to_string(&stats)?);
            } else if stats.queued {
                println!("queued, the indexer that holds the lock indexes it next");
            } else {
                println!("{} files, {} parsed", stats.files, stats.parsed);
            }
        }
        CodeAction::Map {
            focus,
            query,
            budget,
            path,
        } => {
            let dir = path.map_or_else(here, Ok)?;
            println!("{}", index.map(&dir, &focus, query.as_deref(), budget)?);
        }
        CodeAction::Where { symbol, path } => {
            let dir = path.map_or_else(here, Ok)?;
            println!("{}", index.where_is(&dir, &symbol)?);
        }
        CodeAction::Refs {
            symbol,
            limit,
            path,
        } => {
            let dir = path.map_or_else(here, Ok)?;
            println!("{}", index.refs(&dir, &symbol, limit)?);
        }
        CodeAction::Related { file, path } => {
            let dir = path.map_or_else(here, Ok)?;
            println!("{}", index.related(&dir, &file)?);
        }
        CodeAction::Find { name, path, json } => {
            let dir = path.map_or_else(here, Ok)?;
            let found = index.find(&dir, &name)?;
            if json {
                println!("{}", serde_json::to_string(&found)?);
                return Ok(());
            }

            for hit in &found.hits {
                let text = if hit.sig.is_empty() {
                    &hit.name
                } else {
                    &hit.sig
                };
                println!("{}:{} {} {} {text}", hit.path, hit.line, hit.role, hit.kind);
            }
            if found.stats.pending > 0 {
                println!(
                    "{} files are still being indexed, so this can miss some",
                    found.stats.pending
                );
            }
        }
    }
    Ok(())
}

/// The live server in `server.json` while it holds the writer, so a read gets its full search.
/// With no `server.json` nothing is opened, and a missing index stays the read's own error
fn server_beside(config: &Config) -> anyhow::Result<Option<LocalServer>> {
    if http::local_server(config).is_none() {
        return Ok(None);
    }

    match sqlite::lock_writer(&config.index_db()) {
        Ok(_) => Ok(None),
        Err(err) if err.downcast_ref::<WriterBusy>().is_some() => {
            Ok(http::live_local_server(config))
        }
        Err(err) => Err(err),
    }
}

/// A read with no `BRAIN_URL`: through the server beside this CLI while it holds the writer, else here
fn read_here<T>(
    config_path: &Path,
    remote: impl FnOnce(&str, &str) -> anyhow::Result<T>,
    local: impl FnOnce(&Config) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let config = config::load(config_path)?;
    match server_beside(&config)? {
        Some(server) => remote(&server.url, &server.token),
        None => local(&config),
    }
}

impl From<FilterArgs> for Filters {
    fn from(args: FilterArgs) -> Self {
        Self {
            hide_agents: Vec::new(),
            reviews: false,
            scope: args.scope,
            project: args.project,
            source: args.source,
            doc_type: args.doc_type,
            status: args.status,
            boost_project: args.boost_project,
            limit: args.limit,
            rerank: args.rerank,
            ops: DocFilter::default(),
            evidence: true,
            vector_wait: QUERY_VECTOR_WAIT,
            detailed: DETAILED_HITS,
            debug: Ask::default(),
        }
    }
}

fn print_hits(hits: &[Hit]) {
    if hits.is_empty() {
        println!("no hits");
        return;
    }

    for hit in hits {
        let line = hit.line.map(|line| format!(":{line}")).unwrap_or_default();
        println!("{}  {:.4}  {}{line}", hit.id, hit.score, hit.path);
        println!("  {}", hit.title);
        if let Some(heading) = hit.heading.as_deref().filter(|h| *h != hit.title) {
            println!("  {heading}");
        }

        println!("  {}", hit.snippet.replace('\n', " "));
        if let Some(parent) = &hit.parent {
            println!("  sub-agent of {}  {}", parent.id, parent.title);
        }

        if hit.reruns > 0 {
            println!("  {} more sessions with this title", hit.reruns);
        }

        if let Some(url) = &hit.url {
            println!("  {url}");
        }

        println!();
    }
}

fn print_note(note: &Note) {
    println!("{}  {}", note.id, note.path);
    println!("title: {}", note.title);
    println!(
        "type: {}  scope: {}  project: {}  status: {}  rev: {}",
        note.doc_type,
        note.scope,
        note.project.as_deref().unwrap_or("-"),
        note.status,
        note.rev
    );
    for (label, value) in [("created", &note.created), ("updated", &note.updated)] {
        if let Some(value) = value {
            println!("{label}: {value}");
        }
    }

    if let Some(url) = &note.url {
        println!("url: {url}");
    }

    print_refs("links", &note.links);
    print_refs("backlinks", &note.backlinks);
    if !note.broken.is_empty() {
        println!("broken: {}", note.broken.join(", "));
    }

    println!("\n{}", note.body);
}

fn print_refs(label: &str, refs: &[Ref]) {
    if refs.is_empty() {
        return;
    }

    println!("{label}:");
    for reference in refs {
        println!(
            "  {}  {}  {}",
            reference.id, reference.path, reference.title
        );
    }
}
