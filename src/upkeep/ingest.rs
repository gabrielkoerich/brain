use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::{fs, io};

use anyhow::{Context, Result};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};

use crate::config::{self, Config, Source};
use crate::store::catalog::{self, Snapshot, broken_dst, is_external, resolved_dst};
use crate::store::db::{Apply, ApplyCx, ApplyOut, RowMoved, Writer};
use crate::store::errors::Unreadable;
use crate::store::index::{
    Grew, Indexed, Tail, db_for, doc_hash, index_now, indexed_file, prepare, read_text, row_always,
    row_scope, sha256_hex, skip_vault_path, wrong_scope,
};
use crate::store::jobs::{Findings, Outcome, SourceMissing};
use crate::store::sqlite::{self, Db, open_reader};
use crate::text::marks::summary_ranges;
use crate::upkeep::probe::{Answer, WAIT};
use crate::vault::compaction;
use crate::vault::session::TailJob;
use crate::vault::write::{finish, nothing_written};
use crate::{
    LinkKind, parse,
    text::{frontmatter, redact},
    upkeep::probe,
    vault::inbox,
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    pub upserted: usize,
    pub skipped: usize,
    pub deleted: usize,
}

/// What a reset does while a source with indexed docs is missing
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Missing {
    Refuse,
    Drop,
}

/// Drops both databases
pub fn reset(config: &Config, missing: Missing) -> Result<()> {
    // A running server keeps writing to the files it has open, so a reset beside it would lose them
    let _lock = sqlite::lock_writer(&config.index_db())?;
    if missing == Missing::Refuse {
        let indexed = indexed_sources(config)?;
        for source in config.indexed_sources() {
            if source.name != config::SESSIONS
                && indexed.contains(&source.name)
                && probe::probe(&source).is_none()
            {
                anyhow::bail!(
                    "source {} at {} is missing, and a reindex would drop its docs until it is back. Mount it, or run brain reindex --force",
                    source.name,
                    source.path.display()
                );
            }
        }
    }
    remove_sqlite(&config.index_db())?;
    remove_sqlite(&config.personal_db())?;
    Ok(())
}

/// Names of the sources that have a doc in either database
fn indexed_sources(config: &Config) -> Result<BTreeSet<String>> {
    let mut names = BTreeSet::new();
    for path in [config.index_db(), config.personal_db()] {
        if !path.exists() {
            continue;
        }
        let conn = open_reader(&path)?;
        let mut stmt = conn.prepare(
            "SELECT DISTINCT substr(path, 1, instr(path, '/') - 1) FROM docs WHERE instr(path, '/') > 0",
        )?;
        for name in stmt.query_map([], |row| row.get::<_, String>(0))? {
            names.insert(name?);
        }
    }
    Ok(names)
}

/**
 * Deletes every doc of a source the owner emptied or dropped, which a pass keeps because an empty
 * root reads as an unmounted one. Only a root that answers empty or absent is forgotten. One that
 * still holds files would be indexed again by the next pass, and one that times out may be a slow
 * mount that still holds every file. A watcher pass can still index a mount that appears between the probe and
 * the delete, and the next pass then indexes it again
 **/
pub fn forget_source(config: &Config, writer: &Writer, name: &str) -> Result<usize> {
    if let Some(source) = config
        .indexed_sources()
        .iter()
        .find(|source| source.name == name)
    {
        match probe::check(source) {
            Answer::Empty | Answer::Absent => {}
            Answer::Present(_) => anyhow::bail!(
                "source {name} at {} still holds files, and the next pass would index them again",
                source.path.display()
            ),
            Answer::TimedOut => anyhow::bail!(
                "source {name} at {} did not answer within {:?}, and a slow mount may still hold its files",
                source.path.display(),
                WAIT
            ),
        }
    }

    let existing = load_existing(&config.index_db(), &config.personal_db(), None)?;
    let prefix = format!("{name}/");
    let mut deleted = 0;
    for (path, rows) in &existing {
        if !path.starts_with(&prefix) {
            continue;
        }

        for row in rows {
            delete_and_break(writer, row.db, path)?;
            deleted += 1;
        }
    }
    writer.record_findings(
        "ingest",
        &Findings {
            missing: Some((Some(&[name.to_string()]), &[])),
            ..Findings::default()
        },
    );
    Ok(deleted)
}

/// What `brain relink` did to the docs of one source
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Relinked {
    /// Docs whose file it read and whose links it wrote
    pub docs: usize,
    pub links: usize,
    /// Links that point at a doc, the others are stored as broken
    pub resolved: usize,
}

/**
 * Reads the links of every indexed file again and writes them, with no chunking and no embedding,
 * and returns the counts by source name. A doc whose file is gone, unreadable or changed since its
 * row was written keeps its links, since the next pass indexes the new content. Session archives
 * are left out. A run writes the same rows as the one before it
 **/
pub fn relink(config: &Config, writer: &Writer) -> Result<BTreeMap<String, Relinked>> {
    let sources = config.indexed_sources();
    let existing = load_existing(&config.index_db(), &config.personal_db(), None)?;
    let snapshot = catalog::get(config)?;
    let mut by_source: BTreeMap<String, Relinked> = BTreeMap::new();
    for (path, rows) in &existing {
        let Some((name, rel)) = path.split_once('/') else {
            continue;
        };
        let Some(source) = sources
            .iter()
            .find(|source| source.name == name && source.name != config::SESSIONS)
        else {
            continue;
        };
        let file = source.path.join(rel);
        if !indexed_file(source, &config.vault, &file, rel) {
            continue;
        }

        let Some((hash, text)) = read_text(source, &file)? else {
            continue;
        };
        let links = links_of(&text);
        for row in rows.iter().filter(|row| row.hash == hash) {
            let links = snapshot.resolve_links(path, &links);
            let done = by_source.entry(source.name.clone()).or_default();
            done.docs += 1;
            done.links += links.len();
            done.resolved += links
                .iter()
                .filter(|link| !link.dst.starts_with("broken:"))
                .count();
            writer.set_links(row.db, row.id, links)?;
        }
    }
    Ok(by_source)
}

/// The links a doc stores, from the text the way a pass indexes it
fn links_of(text: &str) -> Vec<crate::Link> {
    parse(Path::new("note.md"), &redact::redact(text).text).links
}

pub fn run(config: &Config) -> Result<Stats> {
    let writer = Writer::open(config)?;
    ingest(config, &writer)
}

// Tests rebuild with no model. `brain reindex` loads the embedder in main
pub fn reindex(config: &Config, missing: Missing) -> Result<Stats> {
    reset(config, missing)?;
    run(config)
}

/// A drop is labeled from the index, so a reindex that starts empty indexes once before it drains
pub fn ingest(config: &Config, writer: &Writer) -> Result<Stats> {
    report(writer, None, ingest_all(config, writer, None)).map(|pass| pass.stats)
}

/// The sources one watcher pass covers, and whether it files the inbox
#[derive(Debug, Clone)]
pub struct Lane {
    pub sources: Vec<String>,
    pub inbox: bool,
    /// Sources the watcher found present just before the pass, which the pass does not probe again
    pub present: Vec<String>,
}

/**
 * A watcher pass over the sources of `lane`: a full walk of them, or only `paths`. It returns the
 * paths it skipped because their source did not answer, the root for a full walk, so a slow
 * source that is still mounted gets them on a retry
 **/
pub fn ingest_lane(
    config: &Config,
    writer: &Writer,
    lane: &Lane,
    paths: Option<&[PathBuf]>,
) -> Result<Vec<PathBuf>> {
    let pass = match paths {
        None => ingest_all(config, writer, Some(lane)),
        Some(paths) => ingest_some(config, writer, Some(lane), paths),
    };
    report(writer, Some(&lane.sources), pass).map(|pass| pass.deferred)
}

/// What a pass did. A missing source is a warning, an unreadable file is the pass's error
#[derive(Default)]
struct Pass {
    stats: Stats,
    missing: Vec<SourceMissing>,
    unreadable: Option<Unreadable>,
    /// Paths in sources that did not answer, for the watcher to retry
    deferred: Vec<PathBuf>,
    /// Files a full pass walked, per source, which `/health` compares with the rows held
    walked: Vec<(String, u64)>,
    /// Each file the pass read or found gone, and whether its scope is wrong
    scopes: Vec<(String, bool)>,
}

impl Pass {
    /// Adds one index step. Unreadable paths merge, so a later file is never hidden by an earlier one
    fn absorb(&mut self, step: Pass) {
        self.stats.upserted += step.stats.upserted;
        self.stats.skipped = step.stats.skipped;
        self.stats.deleted += step.stats.deleted;
        for source in step.missing {
            if !self.missing.iter().any(|known| known.name == source.name) {
                self.missing.push(source);
            }
        }
        for path in step.deferred {
            if !self.deferred.contains(&path) {
                self.deferred.push(path);
            }
        }
        self.walked.extend(step.walked);
        self.scopes.extend(step.scopes);
        if let Some(more) = step.unreadable {
            match &mut self.unreadable {
                Some(known) => known.absorb(more),
                none => *none = Some(more),
            }
        }
    }
}

/**
 * Records the outcome for /health and warns of missing sources, which never fail a pass. A lane's
 * pass records only its own part, so it never clears a failure another lane still retries
 **/
fn report(writer: &Writer, only: Option<&[String]>, result: Result<Pass>) -> Result<Pass> {
    let part = only.map(|names| names.join(","));
    let mut pass = match result {
        Ok(pass) => pass,
        Err(err) => {
            writer.record("ingest", part.as_deref(), Outcome::Failed(&err));
            return Err(err);
        }
    };
    writer.record_findings(
        "ingest",
        &Findings {
            missing: Some((only, &pass.missing)),
            walked: &pass.walked,
            scopes: &pass.scopes,
            unjudged: None,
        },
    );
    for source in &pass.missing {
        eprintln!("ingest: warning: {source}");
    }
    if let Some(unreadable) = pass.unreadable.take() {
        let err = anyhow::Error::new(unreadable);
        writer.record("ingest", part.as_deref(), Outcome::Failed(&err));
        return Err(err);
    }

    writer.record("ingest", part.as_deref(), Outcome::Done);
    Ok(pass)
}

fn ingest_all(config: &Config, writer: &Writer, lane: Option<&Lane>) -> Result<Pass> {
    let mut pass = Pass::default();
    if lane.is_none_or(|lane| lane.inbox) {
        if inbox::pending(config)? {
            pass.absorb(index_only(config, writer, lane, None)?);
        }
        inbox::drain(config, Some(writer))?;
    }
    pass.absorb(index_only(config, writer, lane, None)?);
    Ok(pass)
}

/**
 * Indexes only `paths`, the files and folders a file watcher saw change, so one edit reads one
 * file. A path that no longer exists deletes its doc, or every doc under it for a folder
 **/
pub fn ingest_paths(config: &Config, writer: &Writer, paths: &[PathBuf]) -> Result<Stats> {
    report(writer, None, ingest_some(config, writer, None, paths)).map(|pass| pass.stats)
}

fn ingest_some(
    config: &Config,
    writer: &Writer,
    lane: Option<&Lane>,
    paths: &[PathBuf],
) -> Result<Pass> {
    let mut pass = index_only(config, writer, lane, Some(paths))?;
    if lane.is_none_or(|lane| lane.inbox) && inbox::pending(config)? {
        let filed = inbox::drain_filed(config, Some(writer))?;
        pass.absorb(index_only(config, writer, lane, Some(&filed))?);
    }
    Ok(pass)
}

/// The files to read and the doc paths that are gone, for a full walk or for some paths
struct Plan {
    files: Vec<(Source, PathBuf)>,
    /// Doc paths whose file is gone. A folder that is gone covers every doc below it
    gone: Vec<String>,
    full: bool,
    /// The indexed sources that are missing, reported after the rest is indexed
    missing: Vec<SourceMissing>,
    /// Sources whose root is a folder with no entries, missing only while the index holds their docs
    empty: Vec<SourceMissing>,
    /// Names of missing sources, whose docs a pass never deletes
    unmounted: Vec<String>,
    /// Names of the sources a full pass walked, the only ones whose unseen docs it may delete
    walked: Vec<String>,
    /// Paths of the pass inside missing sources, or their roots for a full walk
    deferred: Vec<PathBuf>,
}

fn plan(config: &Config, lane: Option<&Lane>, paths: Option<&[PathBuf]>) -> Result<Plan> {
    let mut plan = Plan {
        files: Vec::new(),
        gone: Vec::new(),
        full: paths.is_none(),
        missing: Vec::new(),
        empty: Vec::new(),
        unmounted: Vec::new(),
        walked: Vec::new(),
        deferred: Vec::new(),
    };
    for source in config.indexed_sources() {
        if lane.is_some_and(|lane| !lane.sources.contains(&source.name)) {
            continue;
        }

        let present = lane.is_some_and(|lane| lane.present.contains(&source.name));
        let answer = if present {
            None
        } else {
            Some(probe::check(&source))
        };
        if let Some(answer) = answer.filter(|answer| !matches!(answer, Answer::Present(_))) {
            // The other sources still index while this one is unmounted, and its docs stay.
            // The session archive folder may not exist yet, so it is never reported missing
            if source.name != config::SESSIONS {
                let found = SourceMissing {
                    name: source.name.clone(),
                    path: source.path.clone(),
                };
                if answer == Answer::Empty {
                    plan.empty.push(found);
                } else {
                    plan.missing.push(found);
                }
            }
            plan.unmounted.push(source.name.clone());
            // A slow root may still be mounted, so its paths go back to the watcher
            match paths {
                None => plan.deferred.push(source.path.clone()),
                Some(paths) => plan.deferred.extend(
                    paths
                        .iter()
                        .filter(|path| inside_missing(&source, path))
                        .cloned(),
                ),
            }
            continue;
        }
        let Some(paths) = paths else {
            for file in walk_files(&source, &config.vault)? {
                plan.files.push((source.clone(), file));
            }
            plan.walked.push(source.name.clone());
            continue;
        };
        for path in paths {
            let Some(path) = inside(&source, path) else {
                continue;
            };
            if path.is_dir() {
                let mut found = Vec::new();
                visit(&path, &source, &config.vault, &mut found)?;
                // A coalesced folder event can hide removed files, so unseen docs below it go
                let rel = source.rel(&path);
                let folder = if rel.is_empty() {
                    source.name.clone()
                } else {
                    format!("{}/{}", source.name, rel.trim_end_matches('/'))
                };
                plan.gone.push(folder);
                plan.files
                    .extend(found.into_iter().map(|file| (source.clone(), file)));
            } else if path.is_file() {
                let rel = source.rel(&path);
                if source.matches_rel(&rel) && !skip_vault_path(&config.vault, &path) {
                    plan.files.push((source.clone(), path));
                }
            } else {
                plan.gone
                    .push(format!("{}/{}", source.name, source.rel(&path)));
            }
        }
    }
    plan.files.sort_by(|a, b| a.1.cmp(&b.1));
    plan.files
        .dedup_by(|a, b| a.0.name == b.0.name && a.1 == b.1);
    Ok(plan)
}

/// `path` under the source root as the config names it, when it lies in the source
fn inside(source: &Source, path: &Path) -> Option<PathBuf> {
    if let Ok(rest) = path.strip_prefix(&source.path) {
        return Some(source.path.join(rest));
    }

    let canonical = fs::canonicalize(&source.path).ok()?;
    let rest = path.strip_prefix(canonical).ok()?;
    Some(source.path.join(rest))
}

/// Whether `path` lies in a source that did not answer. It never touches the root, which may hang
fn inside_missing(source: &Source, path: &Path) -> bool {
    if path.starts_with(&source.path) {
        return true;
    }

    let (Some(parent), Some(name)) = (source.path.parent(), source.path.file_name()) else {
        return false;
    };
    fs::canonicalize(parent).is_ok_and(|parent| path.starts_with(parent.join(name)))
}

fn index_only(
    config: &Config,
    writer: &Writer,
    lane: Option<&Lane>,
    paths: Option<&[PathBuf]>,
) -> Result<Pass> {
    fs::create_dir_all(config.raw_dir())
        .with_context(|| format!("create {}", config.raw_dir().display()))?;
    let plan = plan(config, lane, paths)?;
    let only = lane.map(|lane| lane.sources.as_slice());
    let existing = if plan.full {
        load_existing(&config.index_db(), &config.personal_db(), None)?
    } else {
        let keys: Vec<String> = plan
            .files
            .iter()
            .map(|(source, file)| format!("{}/{}", source.name, source.rel(file)))
            .collect();
        load_existing(
            &config.index_db(),
            &config.personal_db(),
            Some((&keys, &plan.gone)),
        )?
    };
    let mut seen = HashSet::new();
    let mut to_upsert = Vec::new();
    let mut unlinked = Vec::new();
    let mut stats = Stats::default();
    let mut failed: Option<io::Error> = None;
    let mut unreadable = Vec::new();

    let walked: Vec<(String, u64)> = plan
        .walked
        .iter()
        .map(|name| {
            let files = plan
                .files
                .iter()
                .filter(|(source, _)| &source.name == name)
                .count();
            (name.clone(), u64::try_from(files).unwrap_or(u64::MAX))
        })
        .collect();
    let mut tails = Vec::new();
    let mut scopes = Vec::new();
    // Session docs whose indexed text holds a compaction summary, for the handoff
    let mut summarized = Vec::new();
    for (source, file) in &plan.files {
        let rel = source.rel(file);
        let path_key = format!("{}/{}", source.name, rel);
        // A session archive only grows, so a known prefix needs no read and a longer file only its tail
        if source.name == config::SESSIONS
            && let Some(grew) = grown(file, existing.get(&path_key))
        {
            seen.insert(path_key);
            match grew {
                Grew::Same => stats.skipped += 1,
                Grew::Longer(from) => tails.push((source.clone(), file.clone(), from)),
            }
            continue;
        }

        let bytes = match fs::read(file) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => {
                // The rest of the pass still runs, and the caller retries the failed file
                seen.insert(path_key);
                unreadable.push(file.clone());
                failed.get_or_insert(err);
                continue;
            }
        };
        seen.insert(path_key.clone());
        let hash = doc_hash(source, &bytes);
        let Ok(text) = String::from_utf8(bytes) else {
            eprintln!("skip {}: not utf-8", file.display());
            stats.skipped += 1;
            continue;
        };
        if source.name != config::SESSIONS {
            scopes.push((
                path_key.clone(),
                !source.is_repo() && wrong_scope(source, file, &text).is_some(),
            ));
        }
        // A session row from before tail hashes holds the file's sha, which still says unchanged
        let rows = existing.get(&path_key);
        if unchanged(source, file, &hash, &text, rows)
            || (source.name == config::SESSIONS
                && unchanged(source, file, &sha256_hex(text.as_bytes()), &text, rows))
        {
            stats.skipped += 1;
            // An earlier pass may have stopped after the row and before its links, and the hash then
            // reads unchanged for good
            if source.name != config::SESSIONS
                && let Some(row) =
                    rows.and_then(|rows| rows.iter().find(|row| row.hash == hash && !row.linked))
            {
                let links = links_of(&text);
                if links
                    .iter()
                    .any(|link| link.kind == LinkKind::Wiki || !is_external(&link.target))
                {
                    unlinked.push((row.db, row.id, path_key, links));
                }
            }
            continue;
        }
        if lane.is_some() && source.name == config::SESSIONS && !summary_ranges(&text).is_empty() {
            summarized.push(path_key.clone());
        }
        let prep = prepare(source, file, path_key, hash, &text, &existing);
        to_upsert.push((source, file, prep));
    }

    for (path, rows) in &existing {
        if seen.contains(path) {
            continue;
        }

        let under = |name: &String| {
            path.strip_prefix(name.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
        };
        if plan.unmounted.iter().any(under) || only.is_some_and(|names| !names.iter().any(under)) {
            continue;
        }

        let gone = (plan.full && plan.walked.iter().any(under))
            || plan.gone.iter().any(|gone| {
                path == gone
                    || path
                        .strip_prefix(gone.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
            });
        if !gone {
            continue;
        }

        scopes.push((path.clone(), false));
        for row in rows {
            delete_and_break(writer, row.db, path)?;
            stats.deleted += 1;
        }
    }

    let mut upserted = Vec::new();
    for (source, file, prep) in to_upsert {
        if let Some(rows) = existing.get(&prep.doc.path) {
            for row in rows {
                if row.db != prep.db {
                    delete_and_break(writer, row.db, &prep.doc.path)?;
                }
            }
        }
        let db = prep.db;
        let links = prep.links;
        let meta = prep.meta;
        let path = prep.doc.path.clone();
        let event = if prep.redacted.is_empty() {
            None
        } else {
            Some((
                "redact".to_string(),
                redact::event_payload(&prep.doc.path, &prep.redacted),
            ))
        };
        let id = match writer.upsert_doc_tasks(db, prep.doc, prep.chunks, prep.tasks, event) {
            Ok(id) => id,
            Err(err) if err.is::<RowMoved>() => {
                writer.apply(Box::new(FileAgain {
                    source: source.clone(),
                    file: file.clone(),
                }))?;
                stats.upserted += 1;
                continue;
            }
            Err(err) => return Err(err),
        };
        writer.set_meta(db, id, meta)?;
        upserted.push((db, id, path, links));
        stats.upserted += 1;
    }
    for (source, file, from) in tails {
        writer.apply(Box::new(TailJob {
            source,
            file,
            from,
            append: None,
            handoff: lane.is_some(),
        }))?;
        stats.upserted += 1;
    }

    if stats.upserted > 0 || stats.deleted > 0 || !unlinked.is_empty() {
        let snapshot = catalog::get(config)?;
        for (db, id, path, links) in upserted.iter().chain(&unlinked) {
            writer.set_links(*db, *id, snapshot.resolve_links(path, links))?;
        }
        if stats.upserted > 0 {
            repair_broken(writer, config, &snapshot)?;
        }
    }
    // Only the watcher passes a lane, so `brain ingest`, `brain reindex` and the start pass write no handoff
    if lane.is_some() {
        for path in &summarized {
            compaction::after_index(writer, path);
        }
    }
    // A fresh install starts with empty roots, and only one that held docs may be an unmount
    let mut missing = plan.missing;
    for source in plan.empty {
        if has_docs(config, &source.name)? {
            missing.push(source);
        }
    }
    Ok(Pass {
        stats,
        missing,
        unreadable: failed.map(|error| Unreadable::new(unreadable, error)),
        deferred: plan.deferred,
        walked,
        scopes,
    })
}

/// Reads and indexes one file on the writer, for a file a write changed while the pass held its old text
struct FileAgain {
    source: Source,
    file: PathBuf,
}

impl Apply for FileAgain {
    fn apply(self: Box<Self>, cx: &ApplyCx<'_>) -> ApplyOut {
        finish(
            index_now(cx, &self.source, &[self.file]).map(|embeds| ApplyOut {
                embeds,
                ..nothing_written()
            }),
        )
    }
}

/// Whether either database holds a doc of the source `name`
fn has_docs(config: &Config, name: &str) -> Result<bool> {
    // `0` sorts right after `/`, so the range covers every path under `name/` and uses its index
    let (from, to) = (format!("{name}/"), format!("{name}0"));
    for path in [config.index_db(), config.personal_db()] {
        if !path.exists() {
            continue;
        }

        let found = open_reader(&path)?
            .query_row(
                "SELECT 1 FROM docs WHERE path >= ?1 AND path < ?2 LIMIT 1",
                [&from, &to],
                |_| Ok(()),
            )
            .optional()?;
        if found.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

// SQLite reuses a deleted rowid on the next insert, so rewrite links before any upsert
fn delete_and_break(writer: &Writer, db: Db, path: &str) -> Result<()> {
    if let Some(id) = writer.delete_doc(db, path)? {
        writer.replace_dst(&resolved_dst(db, id), &broken_dst(path))?;
    }
    Ok(())
}

/// How a session file stands against its one stored row, `None` when it needs a full parse
fn grown(file: &Path, rows: Option<&Vec<Indexed>>) -> Option<Grew> {
    let [row] = rows?.as_slice() else {
        return None;
    };
    let tail = Tail::parse(&row.hash)?;
    let mut handle = fs::File::open(file).ok()?;
    tail.check(&mut handle).ok().flatten()
}

/// True when the one stored row has this hash, scope and always flag. Only the frontmatter is read for
/// the scope, so an unchanged file skips redaction, chunking and the task scan. A second row is what a
/// crash between the commits of the two databases leaves, and it can be the wider one
fn unchanged(
    source: &Source,
    file: &Path,
    hash: &str,
    text: &str,
    rows: Option<&Vec<Indexed>>,
) -> bool {
    let Some(rows) = rows.filter(|rows| rows.iter().any(|row| row.hash == hash)) else {
        return false;
    };
    let (fm, _) = frontmatter::split_and_parse(text);
    let scope = row_scope(source, file, fm.scope.as_deref());
    let always = row_always(source, fm.always);
    rows.len() == 1
        && rows.iter().all(|row| {
            row.hash == hash
                && row.db == db_for(scope)
                && row.scope == scope.as_str()
                && row.always == always
        })
}

pub(crate) fn walk_files(source: &Source, vault: &Path) -> Result<Vec<PathBuf>> {
    let root = source.path.as_path();
    let mut out = Vec::new();
    if root.is_file() {
        let rel = source.rel(root);
        if source.matches_rel(&rel) {
            out.push(root.to_path_buf());
        }
        return Ok(out);
    }
    visit(root, source, vault, &mut out)?;
    out.sort();
    Ok(out)
}

fn visit(dir: &Path, source: &Source, vault: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let entries = fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))?;
    for entry in entries {
        let entry = entry.with_context(|| format!("read {}", dir.display()))?;
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        let path = entry.path();
        let file_type = entry
            .file_type()
            .with_context(|| format!("stat {}", path.display()))?;
        if skip_vault_path(vault, &path) {
            continue;
        }
        if file_type.is_dir() {
            visit(&path, source, vault, out)?;
        } else if file_type.is_file() {
            let rel = source.rel(&path);
            if source.matches_rel(&rel) {
                out.push(path);
            }
        }
    }
    Ok(())
}

/// The stored docs, all of them or only `(paths, folders)`: exact doc paths and every doc below
/// each folder
fn load_existing(
    index: &Path,
    personal: &Path,
    only: Option<(&[String], &[String])>,
) -> Result<HashMap<String, Vec<Indexed>>> {
    let mut out: HashMap<String, Vec<Indexed>> = HashMap::new();
    for (db, path) in [(Db::Index, index), (Db::Personal, personal)] {
        if !path.exists() {
            continue;
        }
        let conn = open_reader(path)?;
        let mut add = |row: &rusqlite::Row<'_>| -> rusqlite::Result<()> {
            out.entry(row.get(0)?).or_default().push(Indexed {
                db,
                hash: row.get(1)?,
                rev: row.get(2)?,
                scope: row.get(3)?,
                id: row.get(4)?,
                linked: row.get(5)?,
                always: row.get(6)?,
            });
            Ok(())
        };
        let Some((paths, folders)) = only else {
            let mut stmt = conn.prepare("SELECT path, hash, rev, scope, id, EXISTS (SELECT 1 FROM links WHERE src = docs.id), always FROM docs")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                add(row)?;
            }
            continue;
        };
        let mut exact = conn.prepare(
            "SELECT path, hash, rev, scope, id, EXISTS (SELECT 1 FROM links WHERE src = docs.id), always
             FROM docs WHERE path = ?1",
        )?;
        for key in paths.iter().chain(folders) {
            let mut rows = exact.query([key])?;
            while let Some(row) = rows.next()? {
                add(row)?;
            }
        }
        let mut below = conn.prepare(
            "SELECT path, hash, rev, scope, id, EXISTS (SELECT 1 FROM links WHERE src = docs.id), always
             FROM docs WHERE path > ?1 || '/' AND path < ?1 || '0'",
        )?;
        for folder in folders {
            let mut rows = below.query([folder])?;
            while let Some(row) = rows.next()? {
                add(row)?;
            }
        }
    }
    Ok(out)
}

fn repair_broken(writer: &Writer, config: &Config, snapshot: &Snapshot) -> Result<()> {
    let mut broken = HashSet::new();
    for path in [config.index_db(), config.personal_db()] {
        let conn = open_reader(&path)?;
        let mut stmt = conn.prepare("SELECT DISTINCT dst FROM links WHERE dst LIKE 'broken:%'")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        for dst in rows {
            broken.insert(dst?);
        }
    }
    for dst in broken {
        let Some(target) = dst.strip_prefix("broken:") else {
            continue;
        };
        if let Some((db, id)) = snapshot.resolve(target) {
            writer.replace_dst(&dst, &resolved_dst(db, id))?;
        }
    }
    Ok(())
}

fn remove_sqlite(path: &Path) -> Result<()> {
    for suffix in ["", "-wal", "-shm"] {
        let mut file = path.as_os_str().to_os_string();
        file.push(suffix);
        match fs::remove_file(&file) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).with_context(|| format!("remove {}", Path::new(&file).display()));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use std::{fs, slice, thread};

    use rusqlite::Connection;

    use super::*;
    use crate::clock;
    use crate::ml::device::Device;
    use crate::ml::embed::{Embedder, HashEmbedder};
    use crate::store::db::create_vault;
    use crate::store::index::tests::prepared;
    use crate::store::sqlite::open_reader;
    use crate::text::redact;

    struct Tree {
        _dir: tempfile::TempDir,
        config: Config,
        vault: PathBuf,
        notes: PathBuf,
    }

    impl Tree {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let vault = dir.path().join("vault");
            let notes = dir.path().join("webapp").join("md");
            let data = dir.path().join("data");
            fs::create_dir_all(vault.join("projects/shop")).unwrap();
            fs::create_dir_all(vault.join("projects/tenor")).unwrap();
            fs::create_dir_all(notes.join("journal")).unwrap();
            fs::create_dir_all(notes.join("investment")).unwrap();
            fs::create_dir_all(&data).unwrap();
            write(
                &vault.join("projects/shop/linker.md"),
                "---\nname: linker\nscope: global\nproject: shop\ntype: project\n---\n\nSee [[md/journal/hello|hi]] and [[tenor/other]] and [[does-not-exist]].\n",
            );
            write(
                &vault.join("projects/tenor/other.md"),
                "---\nname: other\nproject: tenor\nscope: project\ntype: project\n---\n\nOther project note.\n",
            );
            write(
                &notes.join("journal/hello.md"),
                "---\ndate: 2026-10-01\n---\n\n# Hello\n\nNote body.\n",
            );
            write(
                &notes.join("investment/holdings.md"),
                "# Holdings\n\nFinance note.\n",
            );
            let config = parse_tree(&vault, &notes, &data);
            Self {
                _dir: dir,
                config,
                vault,
                notes,
            }
        }
    }

    fn parse_tree(vault: &Path, notes: &Path, data: &Path) -> Config {
        let text = format!(
            r#"
vault = "{}"
data_dir = "{}"
[[sources]]
name = "vault"
path = "{}"
glob = "**/*.md"
scope = "global"
read_only = false
[[sources]]
name = "notes"
path = "{}"
glob = "**/*.md"
scope = "personal"
read_only = true
[[sources.scope_rules]]
glob = "investment/**"
scope = "finance"
"#,
            vault.display(),
            data.display(),
            vault.display(),
            notes.display()
        );
        config::parse(&text).unwrap()
    }

    #[test]
    fn the_vault_folder_is_created_and_an_external_or_read_only_root_never_is() {
        let dir = tempfile::tempdir().unwrap();
        let (vault, notes) = (dir.path().join("vault"), dir.path().join("webapp/md"));
        let config = parse_tree(&vault, &notes, &dir.path().join("data"));
        assert!(create_vault(&config).unwrap());
        assert!(vault.is_dir());
        assert!(!notes.exists());
        assert!(!create_vault(&config).unwrap());

        // The fresh vault is empty, which is no missing source, and the absent external root is one
        let writer = Writer::open(&config).unwrap();
        ingest(&config, &writer).unwrap();
        let (jobs, _) = writer.jobs().snapshot(clock::now_secs());
        assert_eq!(jobs["ingest"].missing.len(), 1, "{jobs:?}");
        assert!(jobs["ingest"].missing[0].starts_with("notes: "), "{jobs:?}");

        let mut read_only = config;
        read_only.vault = dir.path().join("mounted");
        read_only.sources[0].path.clone_from(&read_only.vault);
        read_only.sources[0].read_only = true;
        assert!(!create_vault(&read_only).unwrap());
        assert!(!read_only.vault.exists());
    }

    fn write(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    fn count(path: &Path, table: &str) -> i64 {
        let conn = open_reader(path).unwrap();
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .unwrap()
    }

    fn matches(conn: &rusqlite::Connection, table: &str, query: &str) -> i64 {
        conn.query_row(
            &format!("SELECT COUNT(*) FROM {table} WHERE {table} MATCH ?1"),
            [query],
            |row| row.get(0),
        )
        .unwrap()
    }

    fn doc_id(path: &Path, doc_path: &str) -> i64 {
        let conn = open_reader(path).unwrap();
        conn.query_row("SELECT id FROM docs WHERE path = ?", [doc_path], |row| {
            row.get(0)
        })
        .unwrap()
    }

    fn doc_scope(path: &Path, doc_path: &str) -> String {
        let conn = open_reader(path).unwrap();
        conn.query_row("SELECT scope FROM docs WHERE path = ?", [doc_path], |row| {
            row.get(0)
        })
        .unwrap()
    }

    fn links_of(path: &Path, src: i64) -> Vec<String> {
        let conn = open_reader(path).unwrap();
        let mut stmt = conn
            .prepare("SELECT dst FROM links WHERE src = ? ORDER BY dst")
            .unwrap();
        stmt.query_map([src], |row| row.get(0))
            .unwrap()
            .map(|row| row.unwrap())
            .collect()
    }

    fn dump(config: &Config) -> (Vec<String>, Vec<String>, Vec<String>) {
        let mut docs = Vec::new();
        let mut chunks = Vec::new();
        let mut ids = HashMap::new();
        for (label, path) in [
            ("index", config.index_db()),
            ("personal", config.personal_db()),
        ] {
            let conn = open_reader(&path).unwrap();
            let mut stmt = conn
                .prepare(
                    "SELECT id, path, hash, type, scope, IFNULL(project, ''), status,
                            IFNULL(created, ''), IFNULL(updated, ''), IFNULL(agent, ''),
                            IFNULL(source, '')
                     FROM docs ORDER BY path",
                )
                .unwrap();
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, String>(6)?,
                        row.get::<_, String>(7)?,
                        row.get::<_, String>(8)?,
                        row.get::<_, String>(9)?,
                        row.get::<_, String>(10)?,
                    ))
                })
                .unwrap();
            for row in rows {
                let (
                    id,
                    doc_path,
                    hash,
                    doc_type,
                    scope,
                    project,
                    status,
                    created,
                    updated,
                    agent,
                    source,
                ) = row.unwrap();
                ids.insert(format!("{label}:{id}"), doc_path.clone());
                docs.push(format!(
                    "{label}\t{doc_path}\t{hash}\t{doc_type}\t{scope}\t{project}\t{status}\t{created}\t{updated}\t{agent}\t{source}"
                ));
            }
            let mut stmt = conn
                .prepare(
                    "SELECT d.path, c.ordinal, IFNULL(c.heading, ''), c.text
                     FROM chunks c JOIN docs d ON d.id = c.doc_id
                     ORDER BY d.path, c.ordinal",
                )
                .unwrap();
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                })
                .unwrap();
            for row in rows {
                let (doc_path, ordinal, heading, text) = row.unwrap();
                chunks.push(format!(
                    "{label}\t{doc_path}\t{ordinal}\t{heading}\t{}",
                    text.replace('\n', "\\n")
                ));
            }
        }
        let mut links = Vec::new();
        for (label, path) in [
            ("index", config.index_db()),
            ("personal", config.personal_db()),
        ] {
            let conn = open_reader(&path).unwrap();
            let mut stmt = conn
                .prepare(
                    "SELECT d.path, l.dst FROM links l JOIN docs d ON d.id = l.src ORDER BY d.path, l.dst",
                )
                .unwrap();
            let rows = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .unwrap();
            for row in rows {
                let (src, dst) = row.unwrap();
                let dest = if dst.starts_with("broken:") {
                    dst
                } else {
                    ids.get(&dst).cloned().unwrap_or(dst)
                };
                links.push(format!("{label}\t{src}\t{dest}"));
            }
        }
        docs.sort();
        chunks.sort();
        links.sort();
        (docs, chunks, links)
    }

    #[test]
    fn second_ingest_writes_nothing() {
        let tree = Tree::new();
        let first = run(&tree.config).unwrap();
        assert_eq!(first.upserted, 4);
        assert_eq!(first.deleted, 0);
        let second = run(&tree.config).unwrap();
        assert_eq!(
            second,
            Stats {
                upserted: 0,
                skipped: 4,
                deleted: 0,
            }
        );
        assert_eq!(count(&tree.config.index_db(), "docs"), 2);
        assert_eq!(count(&tree.config.personal_db(), "docs"), 2);
    }

    #[test]
    fn reindex_matches_incremental() {
        let tree = Tree::new();
        run(&tree.config).unwrap();
        let incremental = dump(&tree.config);

        let data = tree.config.data_dir.parent().unwrap().join("data-reindex");
        fs::create_dir_all(&data).unwrap();
        let mut fresh = tree.config;
        fresh.data_dir = data;
        reindex(&fresh, Missing::Refuse).unwrap();
        assert_eq!(dump(&fresh), incremental);
    }

    #[test]
    fn resolves_wikilinks_and_stores_broken() {
        let tree = Tree::new();
        run(&tree.config).unwrap();
        let linker = doc_id(&tree.config.index_db(), "vault/projects/shop/linker.md");
        let other = doc_id(&tree.config.index_db(), "vault/projects/tenor/other.md");
        let hello = doc_id(&tree.config.personal_db(), "notes/journal/hello.md");
        let mut got = links_of(&tree.config.index_db(), linker);
        got.sort();
        let mut want = vec![
            resolved_dst(Db::Index, other),
            resolved_dst(Db::Personal, hello),
            broken_dst("does-not-exist"),
        ];
        want.sort();
        assert_eq!(got, want);
        assert_eq!(
            doc_scope(&tree.config.personal_db(), "notes/investment/holdings.md"),
            "finance"
        );
        assert_eq!(
            doc_scope(&tree.config.personal_db(), "notes/journal/hello.md"),
            "personal"
        );
    }

    #[test]
    fn a_link_to_an_alias_resolves_and_the_note_keeps_its_tags() {
        let tree = Tree::new();
        write(
            &tree.vault.join("projects/shop/aliaser.md"),
            "---\nname: aliaser\nscope: global\naliases: [Big Plan, bp]\ntags: [Work]\n---\n\nThe plan, see #work/q4 and #idea.\n",
        );
        write(
            &tree.vault.join("projects/shop/linker.md"),
            "---\nname: linker\nscope: global\nproject: shop\ntype: project\n---\n\nSee [[big plan]] and [[bp|the plan]].\n",
        );
        run(&tree.config).unwrap();
        let linker = doc_id(&tree.config.index_db(), "vault/projects/shop/linker.md");
        let aliaser = doc_id(&tree.config.index_db(), "vault/projects/shop/aliaser.md");
        assert_eq!(
            links_of(&tree.config.index_db(), linker),
            vec![resolved_dst(Db::Index, aliaser)]
        );
        let conn = open_reader(&tree.config.index_db()).unwrap();
        let (tags, aliases): (String, String) = conn
            .query_row(
                "SELECT (SELECT group_concat(tag) FROM (SELECT tag FROM doc_tags WHERE doc_id = ?1 ORDER BY tag)),
                 aliases FROM docs WHERE id = ?1",
                [aliaser],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(tags, "idea,work,work/q4");
        assert_eq!(aliases, r#"["Big Plan","bp"]"#);
        let found: i64 = conn
            .query_row(
                "SELECT count(*) FROM chunks_fts JOIN chunks c ON c.id = chunks_fts.rowid
                 WHERE chunks_fts MATCH '\"big plan\"' AND c.doc_id = ?",
                [aliaser],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(found, 1);
    }

    #[test]
    fn heading_links_and_relative_markdown_links_resolve() {
        let tree = Tree::new();
        write(
            &tree.vault.join("projects/shop/linker.md"),
            "---\nname: linker\nscope: global\nproject: shop\ntype: project\n---\n\nSee [[tenor/other#Some Heading]] and [rel](../tenor/other.md#top) and [gone](../tenor/gone.md).\n",
        );
        run(&tree.config).unwrap();
        let linker = doc_id(&tree.config.index_db(), "vault/projects/shop/linker.md");
        let other = doc_id(&tree.config.index_db(), "vault/projects/tenor/other.md");
        assert_eq!(
            links_of(&tree.config.index_db(), linker),
            vec![
                broken_dst("../tenor/gone.md"),
                resolved_dst(Db::Index, other)
            ]
        );
    }

    #[test]
    fn ingest_deletes_removed_files() {
        let tree = Tree::new();
        run(&tree.config).unwrap();
        fs::remove_file(tree.notes.join("journal/hello.md")).unwrap();
        let stats = run(&tree.config).unwrap();
        assert_eq!(stats.deleted, 1);
        assert_eq!(count(&tree.config.personal_db(), "docs"), 1);
        let linker = doc_id(&tree.config.index_db(), "vault/projects/shop/linker.md");
        let got = links_of(&tree.config.index_db(), linker);
        assert!(got.iter().any(|dst| dst == "broken:notes/journal/hello.md"));
        assert!(!got.iter().any(|dst| dst.starts_with("personal:")));
    }

    #[test]
    fn ingest_updates_an_edited_file() {
        let tree = Tree::new();
        run(&tree.config).unwrap();
        write(
            &tree.vault.join("projects/tenor/other.md"),
            "---\nname: other\nproject: tenor\nscope: project\ntype: project\n---\n\nEdited.\n",
        );
        let stats = run(&tree.config).unwrap();
        assert_eq!(stats.upserted, 1);
        assert_eq!(stats.skipped, 3);
        let conn = open_reader(&tree.config.index_db()).unwrap();
        let text: String = conn
            .query_row(
                "SELECT text FROM chunks WHERE doc_id = (SELECT id FROM docs WHERE path = ?)",
                ["vault/projects/tenor/other.md"],
                |row| row.get(0),
            )
            .unwrap();
        assert!(text.contains("Edited."));
    }

    #[test]
    fn adding_a_target_repairs_broken_links() {
        let tree = Tree::new();
        run(&tree.config).unwrap();
        let linker = doc_id(&tree.config.index_db(), "vault/projects/shop/linker.md");
        assert!(links_of(&tree.config.index_db(), linker).contains(&broken_dst("does-not-exist")));

        write(
            &tree.vault.join("projects/shop/does-not-exist.md"),
            "---\nname: does-not-exist\nproject: shop\nscope: project\n---\n\nNow it exists.\n",
        );
        let stats = run(&tree.config).unwrap();
        assert_eq!(stats.upserted, 1);
        let new_id = doc_id(
            &tree.config.index_db(),
            "vault/projects/shop/does-not-exist.md",
        );
        let got = links_of(&tree.config.index_db(), linker);
        assert!(got.contains(&resolved_dst(Db::Index, new_id)));
        assert!(!got.iter().any(|dst| dst == "broken:does-not-exist"));
    }

    #[test]
    fn rename_plus_link_update_resolves_to_the_new_doc() {
        let tree = Tree::new();
        run(&tree.config).unwrap();
        fs::remove_file(tree.vault.join("projects/tenor/other.md")).unwrap();
        write(
            &tree.vault.join("projects/shop/new.md"),
            "---\nname: new\nproject: shop\nscope: project\n---\n\nRenamed.\n",
        );
        write(
            &tree.vault.join("projects/shop/linker.md"),
            "---\nname: linker\nscope: global\nproject: shop\ntype: project\n---\n\nSee [[md/journal/hello|hi]] and [[new]] and [[does-not-exist]].\n",
        );
        run(&tree.config).unwrap();
        let linker = doc_id(&tree.config.index_db(), "vault/projects/shop/linker.md");
        let new_id = doc_id(&tree.config.index_db(), "vault/projects/shop/new.md");
        let got = links_of(&tree.config.index_db(), linker);
        assert!(got.contains(&resolved_dst(Db::Index, new_id)));
        assert!(
            !got.iter()
                .any(|dst| dst == "broken:vault/projects/tenor/other.md")
        );

        let incremental = dump(&tree.config);
        let data = tree.config.data_dir.parent().unwrap().join("data-reindex");
        fs::create_dir_all(&data).unwrap();
        let mut fresh = tree.config;
        fresh.data_dir = data;
        reindex(&fresh, Missing::Refuse).unwrap();
        assert_eq!(dump(&fresh), incremental);
    }

    #[test]
    fn scope_change_moves_between_dbs() {
        let tree = Tree::new();
        run(&tree.config).unwrap();
        write(
            &tree.vault.join("projects/tenor/other.md"),
            "---\nname: other\nproject: tenor\nscope: personal\ntype: project\n---\n\nNow personal.\n",
        );
        run(&tree.config).unwrap();
        assert_eq!(count(&tree.config.index_db(), "docs"), 1);
        assert_eq!(count(&tree.config.personal_db(), "docs"), 3);
        assert_eq!(
            doc_scope(&tree.config.personal_db(), "vault/projects/tenor/other.md"),
            "personal"
        );
        let linker = doc_id(&tree.config.index_db(), "vault/projects/shop/linker.md");
        let other = doc_id(&tree.config.personal_db(), "vault/projects/tenor/other.md");
        let got = links_of(&tree.config.index_db(), linker);
        assert!(got.contains(&resolved_dst(Db::Personal, other)));
    }

    #[test]
    fn ingest_redacts_secrets_from_chunks_fts_and_vectors() {
        let tree = Tree::new();
        let (body, secrets) = redact::fixture_body();
        write(
            &tree.vault.join("global/leaked.md"),
            &format!("---\nname: leaked\nscope: global\n---\n\n{body}"),
        );
        let embedder = HashEmbedder::new("test-redact", 32, Device::Cpu);
        let writer =
            Writer::spawn_configured(&tree.config, Some(Box::new(embedder)), None, None).unwrap();
        ingest(&tree.config, &writer).unwrap();

        let conn = open_reader(&tree.config.index_db()).unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT c.text FROM chunks c JOIN docs d ON d.id = c.doc_id
                 WHERE d.path = 'vault/global/leaked.md' ORDER BY c.id",
            )
            .unwrap();
        let texts: Vec<String> = stmt
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(|row| row.unwrap())
            .collect();
        assert_ne!(texts, Vec::<String>::new());
        for text in &texts {
            assert!(text.contains("[REDACTED:aws-access-token]"), "{text}");
            assert!(text.contains("[REDACTED:github-pat]"), "{text}");
            assert!(text.contains("[REDACTED:private-key]"), "{text}");
        }
        let mut stmt = conn.prepare("SELECT text FROM chunks").unwrap();
        let chunks: Vec<String> = stmt
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(|row| row.unwrap())
            .collect();
        let mut stmt = conn.prepare("SELECT text FROM chunks_fts").unwrap();
        let fts: Vec<String> = stmt
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(|row| row.unwrap())
            .collect();
        for text in chunks.iter().chain(&fts) {
            for secret in &secrets {
                assert!(!text.contains(secret), "{text}");
            }
        }
        let payload: String = conn
            .query_row(
                "SELECT payload FROM events WHERE kind = 'redact'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let json: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(json["path"], "vault/global/leaked.md");
        assert!(json["count"].as_u64().unwrap() >= 3, "{payload}");

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let count: i64 = open_reader(&tree.config.index_db())
                .unwrap()
                .query_row(
                    "SELECT COUNT(*) FROM vectors WHERE model = 'test-redact'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            if count > 0 {
                break;
            }
            assert!(Instant::now() < deadline, "timed out waiting for vectors");
            thread::sleep(Duration::from_millis(10));
        }
        drop(writer);
        let conn = open_reader(&tree.config.index_db()).unwrap();
        let mut stmt = conn
            .prepare("SELECT vec FROM vectors WHERE model = 'test-redact'")
            .unwrap();
        let blobs: Vec<Vec<u8>> = stmt
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(|row| row.unwrap())
            .collect();
        for blob in &blobs {
            for secret in &secrets {
                if secret.len() <= blob.len() {
                    assert!(
                        !blob
                            .windows(secret.len())
                            .any(|window| window == secret.as_bytes()),
                        "vector stored a secret"
                    );
                }
            }
        }
    }

    #[test]
    fn ingest_indexes_raw_sessions_in_word_fts_only() {
        let tree = Tree::new();
        write(
            &tree.config.raw_dir().join("claude/2026-10/sess.md"),
            "---\nname: sess\ntitle: raw session\ntype: session\nscope: project\nproject: shop\nstatus: active\n---\n\n# raw session\n\nsessiononlytrigramtoken in the archive.\n",
        );
        let stats = run(&tree.config).unwrap();
        assert_eq!(stats.upserted, 5);
        let conn = open_reader(&tree.config.index_db()).unwrap();
        let path: String = conn
            .query_row(
                "SELECT path FROM docs WHERE path LIKE 'sessions/%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(path, "sessions/claude/2026-10/sess.md");
        assert_eq!(matches(&conn, "session_fts", "sessiononlytrigramtoken"), 1);
        assert_eq!(matches(&conn, "chunks_fts", "sessiononlytrigramtoken"), 0);
        assert_eq!(matches(&conn, "chunks_tri", "sessiononlytrigramtoken"), 0);
    }

    #[test]
    fn a_quoted_or_malformed_mark_neither_sets_updated_nor_leaves_the_index() {
        let tree = Tree::new();
        let head = "---\nname: q\ntitle: quoted\ntype: session\nscope: project\nproject: shop\nupdated: 2026-11-18T09:00:00Z\n---\n\n# quoted\n";
        let quoted = format!(
            "{head}\n## user\n\nshow the archive\n\n### tool: bash\n\n```\ncat s.md\n```\n\n```\nend of turn\n\n<!-- brain-updated: 2099-01-01T00:00:00Z -->\n```\n"
        );
        let garbage = format!("{head}\n## user\n\nhello\n\n<!-- brain-updated: soon -->\n");
        let real = format!(
            "{head}\n## user\n\nhello\n\n<!-- brain-updated: 2026-11-18T10:00:00Z -->\n\n## assistant\n\nhi\n\n<!-- brain-updated: 2026-11-18T10:05:00Z -->\n"
        );
        for (name, text) in [("quoted", &quoted), ("garbage", &garbage), ("real", &real)] {
            write(
                &tree
                    .config
                    .raw_dir()
                    .join(format!("claude/2026-11/{name}.md")),
                text,
            );
        }
        run(&tree.config).unwrap();

        let conn = open_reader(&tree.config.index_db()).unwrap();
        let row = |name: &str| -> (String, String, i64) {
            conn.query_row(
                "SELECT d.updated, group_concat(c.text, '|'), MIN(c.byte_start) FROM docs d
                 JOIN chunks c ON c.doc_id = d.id WHERE d.path = ?1",
                [format!("sessions/claude/2026-11/{name}.md")],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap()
        };
        let (updated, texts, _) = row("quoted");
        assert_eq!(updated, "2026-11-18T09:00:00Z");
        assert!(
            texts.contains("<!-- brain-updated: 2099-01-01T00:00:00Z -->"),
            "{texts}"
        );
        let (updated, texts, _) = row("garbage");
        assert_eq!(updated, "2026-11-18T09:00:00Z");
        assert!(texts.contains("brain-updated: soon"), "{texts}");
        let (updated, texts, _) = row("real");
        assert_eq!(updated, "2026-11-18T10:05:00Z");
        assert!(!texts.contains("brain-updated"), "{texts}");
        assert!(texts.contains("hello\n\n## assistant\n\nhi"), "{texts}");

        let mut stmt = conn
            .prepare(
                "SELECT c.text, c.byte_start FROM chunks c JOIN docs d ON d.id = c.doc_id
                 WHERE d.path = 'sessions/claude/2026-11/real.md'",
            )
            .unwrap();
        let chunks: Vec<(String, i64)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        for (text, start) in chunks {
            let at = usize::try_from(start).unwrap();
            let first = text.lines().next().unwrap();
            assert!(real[at..].starts_with(first), "{text} at {at}");
        }
    }

    #[test]
    fn a_watched_edit_prepares_only_the_changed_file() {
        let tree = Tree::new();
        for n in 0..2000 {
            write(
                &tree.vault.join(format!("bulk/note-{n}.md")),
                &format!("# Note {n}\n\nbody {n}\n"),
            );
        }
        run(&tree.config).unwrap();
        let edited = tree.vault.join("bulk/note-7.md");
        write(&edited, "# Note 7\n\nedited body\n");

        let writer = Writer::open(&tree.config).unwrap();
        let count = || prepared(&tree.vault) + prepared(&tree.notes);
        let before = count();
        let stats = ingest_paths(&tree.config, &writer, slice::from_ref(&edited)).unwrap();
        assert_eq!(count() - before, 1);
        assert_eq!(stats.upserted, 1);

        // Unchanged files, with or without a scope in their frontmatter, skip `prepare`
        let before = count();
        let stats = ingest(&tree.config, &writer).unwrap();
        assert_eq!(count() - before, 0);
        assert_eq!(stats.upserted, 0);
    }

    fn link_rows(config: &Config) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for path in [config.index_db(), config.personal_db()] {
            let conn = open_reader(&path).unwrap();
            let mut stmt = conn
                .prepare("SELECT docs.path, links.dst FROM links JOIN docs ON docs.id = links.src")
                .unwrap();
            out.extend(
                stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                    .unwrap()
                    .map(Result::unwrap),
            );
        }
        out.sort();
        out
    }

    fn drop_link_rows(config: &Config, path: &str) {
        for file in [config.index_db(), config.personal_db()] {
            let conn = Connection::open(file).unwrap();
            conn.execute(
                "DELETE FROM links WHERE src IN (SELECT id FROM docs WHERE path LIKE '%' || ?1)",
                [path],
            )
            .unwrap();
        }
    }

    #[test]
    fn a_pass_writes_again_the_links_of_a_doc_that_lost_them() {
        let tree = Tree::new();
        run(&tree.config).unwrap();
        let before = link_rows(&tree.config);
        assert_eq!(before.len(), 3, "{before:?}");

        // The state a pass leaves when it stops after the row and before its links
        drop_link_rows(&tree.config, "projects/shop/linker.md");
        assert_eq!(link_rows(&tree.config).len(), 0);
        let stats = run(&tree.config).unwrap();
        assert_eq!(stats.upserted, 0);
        assert_eq!(link_rows(&tree.config), before);
    }

    #[test]
    fn relink_writes_the_links_back_and_a_second_run_changes_nothing() {
        let tree = Tree::new();
        write(
            &tree.notes.join("journal/back.md"),
            "---\ndate: 2026-10-02\n---\n\nSee [hello](hello.md) and [site](https://example.com).\n",
        );
        run(&tree.config).unwrap();
        let before = link_rows(&tree.config);
        assert_eq!(before.len(), 4, "{before:?}");

        let writer = Writer::open(&tree.config).unwrap();
        drop_link_rows(&tree.config, "projects/shop/linker.md");
        drop_link_rows(&tree.config, "journal/back.md");
        assert_eq!(link_rows(&tree.config).len(), 0);

        let done = relink(&tree.config, &writer).unwrap();
        assert_eq!(link_rows(&tree.config), before);
        // The vault's linker holds two links that resolve and one that is broken
        let counts = |docs, links, resolved| Relinked {
            docs,
            links,
            resolved,
        };
        assert_eq!(done["vault"], counts(2, 3, 2), "{done:?}");
        assert_eq!(done["notes"], counts(3, 1, 1), "{done:?}");
        assert_eq!(done.len(), 2, "{done:?}");

        assert_eq!(relink(&tree.config, &writer).unwrap(), done);
        assert_eq!(link_rows(&tree.config), before);
    }

    #[test]
    fn a_watched_pass_deletes_a_removed_file_and_folder() {
        let tree = Tree::new();
        write(&tree.vault.join("old/a.md"), "# A\n\nalpha\n");
        write(&tree.vault.join("old/b.md"), "# B\n\nbeta\n");
        write(&tree.vault.join("solo.md"), "# Solo\n\nsolo\n");
        run(&tree.config).unwrap();
        let docs = count(&tree.config.index_db(), "docs");

        fs::remove_file(tree.vault.join("solo.md")).unwrap();
        fs::remove_dir_all(tree.vault.join("old")).unwrap();
        let writer = Writer::open(&tree.config).unwrap();
        let stats = ingest_paths(
            &tree.config,
            &writer,
            &[tree.vault.join("solo.md"), tree.vault.join("old")],
        )
        .unwrap();
        drop(writer);
        assert_eq!(stats.deleted, 3);
        assert_eq!(count(&tree.config.index_db(), "docs"), docs - 3);
    }

    struct Recorder {
        inner: HashEmbedder,
        texts: Arc<Mutex<Vec<String>>>,
    }

    impl Embedder for Recorder {
        fn model_name(&self) -> &str {
            self.inner.model_name()
        }

        fn dim(&self) -> i32 {
            self.inner.dim()
        }

        fn embed(&mut self, texts: &[String]) -> Result<Vec<Vec<i8>>> {
            self.texts.lock().unwrap().extend_from_slice(texts);
            self.inner.embed(texts)
        }
    }

    fn session_vectors(path: &Path) -> Vec<(i64, Vec<u8>)> {
        let conn = open_reader(path).unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT v.chunk_id, v.vec FROM vectors v JOIN chunks c ON c.id = v.chunk_id
                 JOIN docs d ON d.id = c.doc_id WHERE d.path LIKE 'sessions/%' ORDER BY v.chunk_id",
            )
            .unwrap();
        stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(|row| row.unwrap())
            .collect()
    }

    fn wait_for_session_vectors(path: &Path) -> Vec<(i64, Vec<u8>)> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let chunks: i64 = open_reader(path)
                .unwrap()
                .query_row(
                    "SELECT COUNT(*) FROM chunks c JOIN docs d ON d.id = c.doc_id
                     WHERE d.path LIKE 'sessions/%'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            let vectors = session_vectors(path);
            if i64::try_from(vectors.len()).unwrap() == chunks {
                return vectors;
            }
            assert!(
                Instant::now() < deadline,
                "{} of {chunks} session vectors",
                vectors.len()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn an_appended_session_embeds_only_its_new_chunks() {
        let tree = Tree::new();
        let session = tree.config.raw_dir().join("claude/2026-10/s.md");
        let turn = |n: usize| format!("## Turn {n}\n\n{}\n\n", format!("word{n} ").repeat(700));
        let mut text = "---\ntype: session\nscope: project\nproject: shop\n---\n\n".to_string();
        for n in 0..6 {
            text.push_str(&turn(n));
        }
        write(&session, &text);
        let texts = Arc::new(Mutex::new(Vec::new()));
        let writer = Writer::spawn_configured(
            &tree.config,
            Some(Box::new(Recorder {
                inner: HashEmbedder::new("test-model", 8, Device::Cpu),
                texts: Arc::clone(&texts),
            })),
            None,
            None,
        )
        .unwrap();
        ingest(&tree.config, &writer).unwrap();
        let before = wait_for_session_vectors(&tree.config.index_db());
        texts.lock().unwrap().clear();

        for n in 6..8 {
            text.push_str(&turn(n));
        }
        write(&session, &text);
        let stats = ingest_paths(&tree.config, &writer, slice::from_ref(&session)).unwrap();
        assert_eq!(stats.upserted, 1);
        let after = wait_for_session_vectors(&tree.config.index_db());
        drop(writer);

        let kept: Vec<_> = after.iter().filter(|row| before.contains(row)).collect();
        assert!(
            kept.len() + 1 >= before.len(),
            "{} of {} kept",
            kept.len(),
            before.len()
        );
        // The fixture's personal notes can still embed after the session's first vectors are in
        let embedded = texts
            .lock()
            .unwrap()
            .iter()
            .filter(|text| text.contains("Turn ") || text.contains("word"))
            .count();
        assert_eq!(embedded, after.len() - kept.len());
        assert!(embedded < before.len(), "re-embedded {embedded} chunks");
    }
}
