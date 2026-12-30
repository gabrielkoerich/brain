//! Nightly consolidation: promote shared rules, merge duplicates, absolute dates, index caps and compiled learnings

use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

use crate::clock::{format_day, parse_day};
use crate::config::{self, Config};
use crate::store::db::{Apply, ApplyCx, ApplyOut, Readers, Stopped, Writer, Written};
use crate::store::jobs::Run;
use crate::store::sqlite::Db;
use crate::text::entries::{MERGE_SIMILARITY, parse_entries, similarity};
use crate::text::frontmatter::{split_raw, upsert_fields};
use crate::text::marks::REVIEW_TYPE;
use crate::upkeep::report::{Line, deserialize_path, is_private, serialize_path, write_report};
use crate::vault::write::{
    NewRow, NoteText, Planned, body_of, doc_id, ensure_trailing_nl, ensure_writable, file_of,
    insert_doc, join_doc, log_event, log_ledger, render_note, replace_body, restamp, restore,
    sha256_hex, vault_source, write_files, yaml_quote,
};
use crate::{clock, text::redact};

/// A core index keeps at most this many body lines
pub const INDEX_LINE_CAP: usize = 200;
const RULE_TYPES: [&str; 2] = ["user", "feedback"];
pub(crate) const MERGE_TYPES: [&str; 4] = ["user", "feedback", "project", "reference"];
const MIN_WORDS: usize = 3;
const AGENT: &str = "brain";
/// Notes per writer command, so a write queued behind consolidate waits for one batch only
const BATCH: usize = 50;

#[derive(Debug, Clone, Copy)]
pub struct Options {
    pub dry_run: bool,
    pub today: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub kind: String,
    pub path: String,
    pub detail: String,
    /// The paths of the other notes the change names or is made from
    #[serde(skip)]
    others: Vec<String>,
}

impl Change {
    fn line(&self) -> String {
        format!("{} `{}`: {}", self.kind, self.path, self.detail)
    }

    fn names_only(&self, open: &HashSet<String>) -> bool {
        open.contains(&self.path) && self.others.iter().all(|path| open.contains(path))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub date: String,
    pub dry_run: bool,
    /// `None` when the run had nothing to report, so it wrote no file
    #[serde(
        default,
        serialize_with = "serialize_path",
        deserialize_with = "deserialize_path"
    )]
    pub path: Option<String>,
    pub changes: Vec<Change>,
}

/// Planned notes the writer commits by group, a group only if each of its notes is unchanged since the plan
struct CommitBatch {
    groups: Vec<Vec<Note>>,
    report: String,
    skipped: Arc<Mutex<Vec<String>>>,
}

struct ReportJob {
    date: String,
    run: Run,
    changes: Vec<Change>,
    lines: Vec<Line>,
}

#[derive(Debug, Clone)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "always and pinned are frontmatter fields, dirty and superseded are plan state, each set on its own"
)]
struct Note {
    db: Db,
    /// None until the note is inserted
    doc_id: Option<i64>,
    path: String,
    rev: i64,
    name: String,
    title: String,
    doc_type: String,
    scope: String,
    project: Option<String>,
    status: String,
    always: bool,
    pinned: bool,
    day: Option<i64>,
    created: Option<String>,
    raw: String,
    /// The hash of the file the plan read, for a note that has a row
    seen: String,
    dirty: bool,
    superseded: bool,
    /// The index in the plan of the note this one is superseded into
    kept_by: Option<usize>,
    /// In the personal database, or private in its file when the index has not seen a change yet
    private: bool,
}

impl Note {
    fn body(&self) -> String {
        body_of(&self.raw)
    }

    fn active(&self) -> bool {
        self.status == "active"
    }

    fn frozen(&self) -> bool {
        self.always || self.pinned
    }

    /// How another project's note names this one
    fn link_name(&self) -> String {
        match (&self.scope[..], &self.project) {
            ("project", Some(project)) => format!("{project}/{}", self.name),
            _ => self.name.clone(),
        }
    }

    fn owner(&self) -> String {
        match (&self.scope[..], &self.project) {
            ("project", Some(project)) => format!("project:{project}"),
            _ => self.scope.clone(),
        }
    }
}

pub fn run(writer: &Writer, config: &Config, options: Options) -> Result<Report> {
    let result = run_job(writer, config, options);
    writer.record("consolidate", None, &result);
    result
}

/**
 * Plans on read-only connections, so the writer only commits the changed notes, a batch at a time.
 * A keeper and the notes it supersedes commit in one batch, so a stop between batches never leaves
 * a rule with no active copy. Groups with a superseded note go first, so a link in a later batch
 * resolves against the new statuses
 **/
fn run_job(writer: &Writer, config: &Config, options: Options) -> Result<Report> {
    run_batched(writer, config, options, BATCH, &|| {})
}

fn run_batched(
    writer: &Writer,
    config: &Config,
    options: Options,
    batch: usize,
    after_batch: &dyn Fn(),
) -> Result<Report> {
    let date = format_day(options.today);
    let closing = writer.closing_flag();
    let (notes, mut changes) = plan(&Readers::open(config)?.cx(config), &date, &closing)?;
    writer.check_open()?;
    let mut open = open_paths(config, &notes)?;
    let report = report_path(config, &date);
    if !options.dry_run {
        for groups in batches(notes, batch) {
            writer.check_open()?;
            let skipped = Arc::new(Mutex::new(Vec::new()));
            writer.apply(Box::new(CommitBatch {
                groups,
                report: report.clone(),
                skipped: Arc::clone(&skipped),
            }))?;
            for path in skipped
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .drain(..)
            {
                // The change can be the owner making it private
                open.remove(&path);
                changes.push(Change {
                    kind: "skip".into(),
                    path,
                    detail: "changed since the plan, left for the next run".into(),
                    others: Vec::new(),
                });
            }
            after_batch();
        }
    }
    let written = writer.apply(Box::new(ReportJob {
        date: date.clone(),
        run: if options.dry_run {
            Run::DryRun
        } else {
            Run::Apply
        },
        lines: changes
            .iter()
            .map(|change| change.names_only(&open).then(|| change.line()))
            .collect(),
        changes: changes.clone(),
    }))?;
    Ok(Report {
        date,
        dry_run: options.dry_run,
        path: (!changes.is_empty()).then_some(written.path),
        changes,
    })
}

/// The notes a global report may name. A new note over a file the plan did not load is not one
fn open_paths(config: &Config, notes: &[Note]) -> Result<HashSet<String>> {
    let mut open = HashSet::new();
    for note in notes.iter().filter(|note| !note.private) {
        if note.doc_id.is_some() || !file_of(config, &note.path)?.try_exists()? {
            open.insert(note.path.clone());
        }
    }
    for note in notes.iter().filter(|note| note.private) {
        open.remove(&note.path);
    }
    Ok(open)
}

/// The dirty notes in groups joined by supersedes, packed into batches of about `size` notes
fn batches(notes: Vec<Note>, size: usize) -> Vec<Vec<Vec<Note>>> {
    fn find(root: &mut [usize], mut at: usize) -> usize {
        while root[at] != at {
            root[at] = root[root[at]];
            at = root[at];
        }
        at
    }

    let mut root: Vec<usize> = (0..notes.len()).collect();
    for (at, note) in notes.iter().enumerate() {
        if let Some(keeper) = note.kept_by {
            let (a, b) = (find(&mut root, at), find(&mut root, keeper));
            root[a] = b;
        }
    }
    let mut groups: Vec<(usize, Vec<Note>)> = Vec::new();
    for (at, note) in notes.into_iter().enumerate() {
        if !note.dirty {
            continue;
        }

        let top = find(&mut root, at);
        match groups.iter_mut().find(|(id, _)| *id == top) {
            Some((_, group)) => group.push(note),
            None => groups.push((top, vec![note])),
        }
    }
    let (superseding, rest): (Vec<_>, Vec<_>) = groups
        .into_iter()
        .map(|(_, group)| group)
        .partition(|group| group.iter().any(|note| note.superseded));
    let mut out: Vec<Vec<Vec<Note>>> = Vec::new();
    let mut count = 0;
    for group in superseding.into_iter().chain(rest) {
        if out.is_empty() || count + group.len() > size.max(1) && count > 0 {
            out.push(Vec::new());
            count = 0;
        }

        count += group.len();
        out.last_mut().expect("a batch was pushed").push(group);
    }
    out
}

fn report_path(config: &Config, date: &str) -> String {
    config
        .vault
        .join("inbox")
        .join(format!("consolidate-{date}.md"))
        .display()
        .to_string()
}

fn job_written(path: String, run: Run) -> Written {
    Written {
        id: "consolidate".into(),
        path,
        rev: 0,
        status: run.status().into(),
        scope: "global".into(),
        project: None,
        superseded: Vec::new(),
    }
}

impl Apply for CommitBatch {
    fn apply(self: Box<Self>, cx: &ApplyCx<'_>) -> ApplyOut {
        let committed = cx
            .config
            .context("writer has no vault")
            .and_then(|config| commit(cx, config, &self.groups));
        match committed {
            Ok((embeds, skipped)) => {
                *self.skipped.lock().unwrap_or_else(PoisonError::into_inner) = skipped;
                ApplyOut {
                    result: Ok(job_written(self.report, Run::Apply)),
                    changed: !embeds.is_empty(),
                    embeds,
                }
            }
            Err(err) => ApplyOut {
                result: Err(err),
                embeds: Vec::new(),
                changed: false,
            },
        }
    }
}

impl Apply for ReportJob {
    fn apply(self: Box<Self>, cx: &ApplyCx<'_>) -> ApplyOut {
        let result = (|| {
            let config = cx.config.context("writer has no vault")?;
            if self.run == Run::Apply {
                let tx = cx.index.unchecked_transaction()?;
                log_event(&tx, "consolidate", &serde_json::to_string(&self.changes)?)?;
                tx.commit()?;
            }
            let path = write_report(config, ("Consolidate", &self.date), self.run, &self.lines)?;
            Ok(job_written(path, self.run))
        })();
        ApplyOut {
            result,
            embeds: Vec::new(),
            changed: false,
        }
    }
}

/// Every note with the passes applied in memory, and what changed, read from `cx`, a reader. Fails with `Stopped` once `stop` is set
fn plan(cx: &ApplyCx<'_>, date: &str, stop: &AtomicBool) -> Result<(Vec<Note>, Vec<Change>)> {
    let config = cx.config.context("writer has no vault")?;
    let mut notes = load_notes(cx, config)?;
    let mut changes = Vec::new();
    promote(config, &mut notes, date, &mut changes, stop)?;
    merge(&mut notes, date, &mut changes, stop)?;
    absolute_dates_pass(&mut notes, &mut changes);
    cap_indexes(&mut notes, &mut changes);
    compile_learnings(&mut notes, date, &mut changes);
    Ok((notes, changes))
}

fn load_notes(cx: &ApplyCx<'_>, config: &Config) -> Result<Vec<Note>> {
    let mut notes = Vec::new();
    load_db(cx.index, Db::Index, config, &mut notes)?;
    load_db(cx.personal, Db::Personal, config, &mut notes)?;
    Ok(notes)
}

fn load_db(conn: &Connection, db: Db, config: &Config, notes: &mut Vec<Note>) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT id, path, rev, type, scope, project, status, name, title, always, created, updated
         FROM docs ORDER BY path",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, Option<String>>(5)?,
            row.get::<_, String>(6)?,
            row.get::<_, Option<String>>(7)?,
            row.get::<_, String>(8)?,
            row.get::<_, i64>(9)? != 0,
            row.get::<_, Option<String>>(10)?,
            row.get::<_, Option<String>>(11)?,
        ))
    })?;
    for row in rows {
        let (
            id,
            path,
            rev,
            doc_type,
            scope,
            project,
            status,
            name,
            title,
            always,
            created,
            updated,
        ) = row?;
        if ensure_writable(config, &path).is_err() {
            continue;
        }
        let Ok(raw) = fs::read_to_string(file_of(config, &path)?) else {
            continue;
        };
        let parsed = crate::parse(Path::new(&path), &raw);
        let name = parsed.name.clone().or(name).unwrap_or_else(|| {
            Path::new(&path)
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or("note")
                .to_string()
        });
        let day = parsed
            .updated
            .as_deref()
            .or(updated.as_deref())
            .or(parsed.created.as_deref())
            .or(created.as_deref())
            .and_then(parse_day);
        notes.push(Note {
            private: is_private(config, db, &path, parsed.scope.as_deref()),
            db,
            doc_id: Some(id),
            path,
            rev,
            name,
            title,
            doc_type: parsed.doc_type.clone().unwrap_or(doc_type),
            scope,
            project: parsed.project.clone().or(project),
            status,
            always: always || parsed.always.unwrap_or(false),
            pinned: parsed.pinned.unwrap_or(false),
            day,
            created: parsed.created.or(created),
            seen: sha256_hex(raw.as_bytes()),
            raw,
            dirty: false,
            superseded: false,
            kept_by: None,
        });
    }
    Ok(())
}

fn word_count(text: &str) -> usize {
    text.split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|word| !word.is_empty())
        .count()
}

/// Newest first: the later day wins, then the later row
fn newest(notes: &[Note], members: &[usize]) -> usize {
    *members
        .iter()
        .max_by_key(|&&at| (notes[at].day, notes[at].doc_id))
        .expect("a cluster has members")
}

/// What makes two notes one cluster
#[derive(Clone, Copy, PartialEq, Eq)]
enum Join {
    Body,
    BodyOrName,
}

/// Groups of indexes whose bodies are at least `MERGE_SIMILARITY` alike, or share a name with `Join::BodyOrName`
fn clusters(
    notes: &[Note],
    pool: &[usize],
    join: Join,
    stop: &AtomicBool,
) -> Result<Vec<Vec<usize>>> {
    let bodies: Vec<String> = pool.iter().map(|&at| notes[at].body()).collect();
    let mut taken = vec![false; pool.len()];
    let mut out = Vec::new();
    for i in 0..pool.len() {
        // Every pair is compared, so a stopping server would otherwise wait for the whole pass
        if stop.load(Ordering::SeqCst) {
            return Err(Stopped.into());
        }
        if taken[i] {
            continue;
        }

        taken[i] = true;
        let mut group = vec![pool[i]];
        for j in i + 1..pool.len() {
            if taken[j] {
                continue;
            }

            let same_name = join == Join::BodyOrName && notes[pool[i]].name == notes[pool[j]].name;
            let alike = word_count(&bodies[i]) >= MIN_WORDS
                && word_count(&bodies[j]) >= MIN_WORDS
                && similarity(&bodies[i], &bodies[j]) >= MERGE_SIMILARITY;
            if same_name || alike {
                taken[j] = true;
                group.push(pool[j]);
            }
        }
        if group.len() > 1 {
            out.push(group);
        }
    }
    Ok(out)
}

/// One rule in two or more projects becomes one rule in `global/`, and the copies are superseded
fn promote(
    config: &Config,
    notes: &mut Vec<Note>,
    date: &str,
    changes: &mut Vec<Change>,
    stop: &AtomicBool,
) -> Result<()> {
    let pool: Vec<usize> = (0..notes.len())
        .filter(|&at| {
            let note = &notes[at];
            note.active()
                && note.db == Db::Index
                && RULE_TYPES.contains(&note.doc_type.as_str())
                && matches!(note.scope.as_str(), "global" | "project")
        })
        .collect();
    for group in clusters(notes, &pool, Join::Body, stop)? {
        let owners: HashSet<String> = group.iter().map(|&at| notes[at].owner()).collect();
        if owners.len() < 2 {
            continue;
        }

        if group.iter().any(|&at| notes[at].frozen()) {
            propose(notes, &group, changes);
            continue;
        }

        let globals: Vec<usize> = group
            .iter()
            .copied()
            .filter(|&at| notes[at].scope == "global")
            .collect();
        let keeper = if globals.is_empty() {
            let source = newest(notes, &group);
            let note = global_copy(config, notes, source, date)?;
            changes.push(Change {
                kind: "promote".into(),
                path: note.path.clone(),
                detail: format!(
                    "shared by {}",
                    group
                        .iter()
                        .map(|&at| notes[at].link_name())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                others: group.iter().map(|&at| notes[at].path.clone()).collect(),
            });
            notes.push(note);
            notes.len() - 1
        } else {
            newest(notes, &globals)
        };
        let losers: Vec<usize> = group.into_iter().filter(|&at| at != keeper).collect();
        supersede_into(notes, keeper, &losers, date, "promoted to", changes);
    }
    Ok(())
}

fn global_copy(config: &Config, notes: &[Note], source: usize, date: &str) -> Result<Note> {
    let from = &notes[source];
    let vault = vault_source(config)?;
    let mut name = from.name.clone();
    let mut path = format!("{}/global/{name}.md", vault.name);
    let mut n = 2;
    while notes.iter().any(|note| note.path == path) || file_of(config, &path)?.exists() {
        name = format!("{}-{n}", from.name);
        path = format!("{}/global/{name}.md", vault.name);
        n += 1;
    }
    let source_ref = format!("{AGENT}:consolidate/{date}");
    let raw = render_note(&NoteText {
        name: &name,
        title: &from.title,
        doc_type: &from.doc_type,
        scope: "global",
        project: None,
        status: "active",
        always: false,
        supersedes: &[],
        source: Some(&source_ref),
        agent: Some(AGENT),
        created: Some(date),
        updated: Some(date),
        body: &from.body(),
    });
    Ok(Note {
        db: Db::Index,
        doc_id: None,
        path,
        rev: 0,
        name,
        title: from.title.clone(),
        doc_type: from.doc_type.clone(),
        scope: "global".into(),
        project: None,
        status: "active".into(),
        always: false,
        pinned: false,
        day: from.day,
        created: Some(date.to_string()),
        raw,
        seen: String::new(),
        dirty: true,
        superseded: false,
        kept_by: None,
        private: from.private,
    })
}

/// Duplicates and same-name notes of one type, scope and project: the newest stays
fn merge(
    notes: &mut [Note],
    date: &str,
    changes: &mut Vec<Change>,
    stop: &AtomicBool,
) -> Result<()> {
    let mut keys: Vec<(Db, String, Option<String>, String)> = Vec::new();
    for note in notes.iter() {
        if !note.active() || !MERGE_TYPES.contains(&note.doc_type.as_str()) {
            continue;
        }

        let key = (
            note.db,
            note.scope.clone(),
            note.project.clone(),
            note.doc_type.clone(),
        );
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    for (db, scope, project, doc_type) in keys {
        let pool: Vec<usize> = (0..notes.len())
            .filter(|&at| {
                let note = &notes[at];
                note.active()
                    && note.db == db
                    && note.scope == scope
                    && note.project == project
                    && note.doc_type == doc_type
            })
            .collect();
        for group in clusters(notes, &pool, Join::BodyOrName, stop)? {
            if group.iter().any(|&at| notes[at].frozen()) {
                propose(notes, &group, changes);
                continue;
            }

            let keeper = newest(notes, &group);
            let keeper_body = notes[keeper].body();
            let (dups, contradicted): (Vec<usize>, Vec<usize>) = group
                .into_iter()
                .filter(|&at| at != keeper)
                .partition(|&at| similarity(&notes[at].body(), &keeper_body) >= MERGE_SIMILARITY);
            supersede_into(notes, keeper, &dups, date, "duplicate of", changes);
            supersede_into(
                notes,
                keeper,
                &contradicted,
                date,
                "contradicted by",
                changes,
            );
        }
    }
    Ok(())
}

/// Always-rules and pinned notes are never merged, the report proposes it to the owner
fn propose(notes: &[Note], group: &[usize], changes: &mut Vec<Change>) {
    let paths: Vec<&str> = group.iter().map(|&at| notes[at].path.as_str()).collect();
    changes.push(Change {
        kind: "propose".into(),
        path: paths[0].to_string(),
        detail: format!("merge needs the owner: {}", paths.join(", ")),
        others: paths.iter().map(ToString::to_string).collect(),
    });
}

fn supersede_into(
    notes: &mut [Note],
    keeper: usize,
    losers: &[usize],
    date: &str,
    why: &str,
    changes: &mut Vec<Change>,
) {
    if losers.is_empty() {
        return;
    }

    let keeper_name = notes[keeper].link_name();
    let keeper_owner = notes[keeper].owner();
    let keeper_path = notes[keeper].path.clone();
    let mut names = Vec::new();
    for &at in losers {
        let note = &mut notes[at];
        note.raw = upsert_fields(&note.raw, &[("status", "superseded"), ("status_at", date)]);
        note.status = "superseded".into();
        note.dirty = true;
        note.superseded = true;
        note.kept_by = Some(keeper);
        names.push(if note.owner() == keeper_owner {
            note.name.clone()
        } else {
            note.link_name()
        });
        changes.push(Change {
            kind: "supersede".into(),
            path: note.path.clone(),
            detail: format!("{why} {keeper_name}"),
            others: vec![keeper_path.clone()],
        });
    }
    let note = &mut notes[keeper];
    note.raw = add_supersedes(&note.raw, &names);
    note.dirty = true;
}

fn add_supersedes(raw: &str, names: &[String]) -> String {
    let parsed = crate::parse(Path::new("note.md"), raw);
    let mut all = parsed.supersedes;
    for name in names {
        if !all.contains(name) {
            all.push(name.clone());
        }
    }
    let Some((yaml, body)) = split_raw(raw) else {
        return raw.to_string();
    };
    let mut kept = String::new();
    let mut in_list = false;
    for line in yaml.split_inclusive('\n') {
        let bare = line.trim_end_matches(['\n', '\r']);
        if bare.starts_with("supersedes:") {
            in_list = true;
            continue;
        }

        if in_list && (bare.starts_with(' ') || bare.starts_with('-')) {
            continue;
        }

        in_list = false;
        kept.push_str(line);
    }
    if !kept.is_empty() && !kept.ends_with('\n') {
        kept.push('\n');
    }
    let items = all
        .iter()
        .map(|name| yaml_quote(name))
        .collect::<Vec<_>>()
        .join(", ");
    let _ = writeln!(kept, "supersedes: [{items}]");
    join_doc(&kept, body)
}

fn absolute_dates_pass(notes: &mut [Note], changes: &mut Vec<Change>) {
    for note in notes.iter_mut() {
        if !note.active() || note.always || note.doc_type.starts_with("learning") {
            continue;
        }

        // A review stays as its agent wrote it, and a rewrite would block the agent's next update
        if note.path.contains("/inbox/") || note.doc_type == REVIEW_TYPE {
            continue;
        }

        let Some(anchor) = note.day else {
            continue;
        };
        let Some((yaml, body)) = split_raw(&note.raw) else {
            continue;
        };
        let fixed = absolute_dates(body, anchor);
        if fixed == body {
            continue;
        }

        note.raw = join_doc(yaml, &fixed);
        note.dirty = true;
        changes.push(Change {
            kind: "date".into(),
            path: note.path.clone(),
            detail: format!("relative dates set from {}", format_day(anchor)),
            others: Vec::new(),
        });
    }
}

/// Replace today, yesterday, tomorrow, `N days ago` and `in N days` with the date they meant on `anchor`
pub fn absolute_dates(body: &str, anchor: i64) -> String {
    let mut out = String::with_capacity(body.len());
    let mut fence: Option<&str> = None;
    for line in body.split_inclusive('\n') {
        let trimmed = line.trim_start();
        let marker = ["```", "~~~"].into_iter().find(|m| trimmed.starts_with(m));
        match (fence, marker) {
            (None, Some(m)) => {
                fence = Some(m);
                out.push_str(line);
                continue;
            }
            (Some(open), Some(m)) if open == m => {
                fence = None;
                out.push_str(line);
                continue;
            }
            (Some(_), _) => {
                out.push_str(line);
                continue;
            }
            _ => {}
        }
        for (n, part) in line.split('`').enumerate() {
            if n > 0 {
                out.push('`');
            }
            if n % 2 == 1 {
                out.push_str(part);
            } else {
                out.push_str(&prose_dates(part, anchor));
            }
        }
    }
    out
}

const BARE_BEFORE: [&str; 9] = [
    "on", "since", "until", "by", "from", "before", "after", "of", "to",
];

fn prose_dates(text: &str, anchor: i64) -> String {
    let words: Vec<(usize, usize, String)> = word_spans(text);
    let gap_is_space = |a: usize, b: usize| text[a..b].chars().all(|c| c == ' ' || c == '\t');
    let mut hits: Vec<(usize, usize, i64)> = Vec::new();
    let mut i = 0;
    while i < words.len() {
        let (start, end, lower) = &words[i];
        let next = words.get(i + 1);
        let after = words.get(i + 2);
        let offset = match lower.as_str() {
            "today" => Some((0, *end)),
            "yesterday" => Some((-1, *end)),
            "tomorrow" => Some((1, *end)),
            "in" => match (next, after) {
                (Some(n), Some(unit))
                    if is_days(&unit.2) && gap_is_space(*end, n.0) && gap_is_space(n.1, unit.0) =>
                {
                    count(&n.2).map(|days| (days, unit.1))
                }
                _ => None,
            },
            _ => match (count(lower), next, after) {
                (Some(days), Some(unit), Some(ago))
                    if is_days(&unit.2)
                        && ago.2 == "ago"
                        && gap_is_space(*end, unit.0)
                        && gap_is_space(unit.1, ago.0) =>
                {
                    Some((-days, ago.1))
                }
                _ => None,
            },
        };
        match offset {
            Some((days, stop)) if !text[stop..].starts_with(['\'', '\u{2019}']) => {
                hits.push((*start, stop, days));
                i = words
                    .iter()
                    .position(|w| w.0 >= stop)
                    .unwrap_or(words.len());
            }
            _ => i += 1,
        }
    }
    let mut out = text.to_string();
    for (start, stop, days) in hits.into_iter().rev() {
        let date = format_day(anchor + days);
        let before = words
            .iter()
            .rev()
            .find(|w| w.1 <= start)
            .filter(|w| gap_is_space(w.1, start));
        let bare = before.is_some_and(|w| BARE_BEFORE.contains(&w.2.as_str()));
        let capital = text[start..].starts_with(|c: char| c.is_uppercase());
        let replacement = match (bare, capital) {
            (true, _) => date,
            (false, true) => format!("On {date}"),
            (false, false) => format!("on {date}"),
        };
        out.replace_range(start..stop, &replacement);
    }
    out
}

fn word_spans(text: &str) -> Vec<(usize, usize, String)> {
    let mut out = Vec::new();
    let mut start = None;
    for (at, c) in text.char_indices() {
        if c.is_alphanumeric() {
            start.get_or_insert(at);
        } else if let Some(begin) = start.take() {
            out.push((begin, at, text[begin..at].to_lowercase()));
        }
    }
    if let Some(begin) = start {
        out.push((begin, text.len(), text[begin..].to_lowercase()));
    }
    out
}

fn is_days(word: &str) -> bool {
    word == "day" || word == "days"
}

fn count(word: &str) -> Option<i64> {
    let words = [
        "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten",
    ];
    if let Some(at) = words.iter().position(|w| *w == word) {
        return Some(i64::try_from(at).expect("the list has ten words") + 1);
    }

    word.parse::<i64>().ok().filter(|n| (1..=366).contains(n))
}

fn is_memory_index(note: &Note) -> bool {
    if note.name.eq_ignore_ascii_case("memory") || note.name.eq_ignore_ascii_case("index") {
        return true;
    }

    let path = note.path.to_ascii_lowercase();
    path.ends_with("/memory.md") || path.ends_with("/memory/index.md")
}

/// Drop index lines that point at superseded notes, then move lines past the cap to an overflow note
fn cap_indexes(notes: &mut Vec<Note>, changes: &mut Vec<Change>) {
    let gone: HashSet<String> = notes
        .iter()
        .filter(|note| !note.active())
        .map(|note| note.name.clone())
        .collect();
    let live: HashSet<String> = notes
        .iter()
        .filter(|note| note.active())
        .map(|note| note.name.clone())
        .collect();
    let mut extra = Vec::new();
    for at in 0..notes.len() {
        if !notes[at].active() || !is_memory_index(&notes[at]) {
            continue;
        }

        let Some((yaml, body)) =
            split_raw(&notes[at].raw).map(|(y, b)| (y.to_string(), b.to_string()))
        else {
            continue;
        };
        let lines: Vec<&str> = body.lines().collect();
        if lines.len() <= INDEX_LINE_CAP {
            continue;
        }

        let mut kept: Vec<&str> = lines
            .iter()
            .copied()
            .filter(|line| {
                let targets = line_targets(line);
                targets.is_empty()
                    || !targets
                        .iter()
                        .all(|t| gone.contains(t) && !live.contains(t))
            })
            .collect();
        let dropped = lines.len() - kept.len();
        let mut moved = Vec::new();
        let overflow_name = format!("{}-overflow", notes[at].name);
        if kept.len() > INDEX_LINE_CAP {
            moved = kept.split_off(INDEX_LINE_CAP - 1);
            kept.push("");
        }
        let mut new_body = kept.join("\n");
        if !moved.is_empty() {
            let _ = write!(new_body, "More in [[{overflow_name}]]");
        }
        let index = &mut notes[at];
        index.raw = join_doc(&yaml, &ensure_trailing_nl(&new_body));
        index.dirty = true;
        changes.push(Change {
            kind: "cap".into(),
            path: index.path.clone(),
            detail: format!(
                "{} lines to {}: {dropped} dead pointers dropped, {} moved",
                lines.len(),
                new_body.lines().count(),
                moved.len()
            ),
            others: Vec::new(),
        });
        if moved.is_empty() {
            continue;
        }

        let moved_text = moved.join("\n");
        let (dir, file) = index.path.rsplit_once('/').unwrap_or(("", &index.path));
        let stem = file.trim_end_matches(".md");
        let path = format!("{dir}/{stem}-overflow.md");
        let existing = notes.iter().position(|note| note.path == path);
        if let Some(other) = existing {
            let note = &mut notes[other];
            let body = ensure_trailing_nl(&note.body());
            let yaml = split_raw(&note.raw)
                .map(|(y, _)| y.to_string())
                .unwrap_or_default();
            note.raw = join_doc(&yaml, &format!("{body}{moved_text}\n"));
            note.dirty = true;
        } else {
            let index = &notes[at];
            let title = format!("{} overflow", index.title);
            let raw = render_note(&NoteText {
                name: &overflow_name,
                title: &title,
                doc_type: &index.doc_type,
                scope: &index.scope,
                project: index.project.as_deref(),
                status: "active",
                always: false,
                supersedes: &[],
                source: Some("brain:consolidate"),
                agent: Some(AGENT),
                created: index.created.as_deref(),
                updated: index.created.as_deref(),
                body: &format!("{moved_text}\n"),
            });
            extra.push(Note {
                doc_id: None,
                path,
                rev: 0,
                name: overflow_name,
                title,
                raw,
                dirty: true,
                superseded: false,
                status: "active".into(),
                always: false,
                pinned: false,
                ..index.clone()
            });
        }
    }
    notes.extend(extra);
}

/// Wikilink names and markdown link file stems on one line
fn line_targets(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in line.split("[[").skip(1) {
        if let Some((inner, _)) = part.split_once("]]") {
            let target = inner.split('|').next().unwrap_or(inner).trim();
            out.push(target.rsplit('/').next().unwrap_or(target).to_string());
        }
    }
    for part in line.split("](").skip(1) {
        if let Some((target, _)) = part.split_once(')')
            && config::is_note_name(target)
            && !target.contains("://")
        {
            let file = target.rsplit('/').next().unwrap_or(target);
            out.push(file.trim_end_matches(".md").to_string());
        }
    }
    out
}

/// Rebuild `README.md` next to each `entries.md` whose body changed since the last compile
fn compile_learnings(notes: &mut Vec<Note>, date: &str, changes: &mut Vec<Change>) {
    let mut extra = Vec::new();
    for at in 0..notes.len() {
        let entries = &notes[at];
        if entries.doc_type != "learning-entry" || !entries.path.ends_with("/entries.md") {
            continue;
        }

        let body = entries.body();
        let hash = sha256_hex(body.as_bytes());
        let dir = entries.path.trim_end_matches("/entries.md");
        let topic = dir.rsplit('/').next().unwrap_or("learnings").to_string();
        let path = format!("{dir}/README.md");
        let existing = notes.iter().position(|note| note.path == path);
        if let Some(other) = existing
            && compiled_from(&notes[other].raw).as_deref() == Some(hash.as_str())
        {
            continue;
        }

        let compiled = compile_topic(&topic, &entries.name, &body, date);
        let name = entries
            .name
            .strip_suffix("-entries")
            .unwrap_or(&entries.name)
            .to_string();
        let created = existing
            .and_then(|other| notes[other].created.clone())
            .unwrap_or_else(|| date.to_string());
        let source_ref = format!("{AGENT}:consolidate/{date}");
        let raw = render_note(&NoteText {
            name: &name,
            title: &topic,
            doc_type: "learning",
            scope: &entries.scope,
            project: entries.project.as_deref(),
            status: "active",
            always: false,
            supersedes: &[],
            source: Some(&source_ref),
            agent: Some(AGENT),
            created: Some(&created),
            updated: Some(date),
            body: &compiled,
        });
        let raw = upsert_fields(&raw, &[("compiled_from", &hash)]);
        changes.push(Change {
            kind: "compile".into(),
            path: path.clone(),
            detail: format!("from {}", entries.path),
            others: vec![entries.path.clone()],
        });
        if let Some(other) = existing {
            let note = &mut notes[other];
            note.raw = raw;
            note.status = "active".into();
            note.doc_type = "learning".into();
            note.dirty = true;
        } else {
            let entries = &notes[at];
            extra.push(Note {
                doc_id: None,
                path,
                rev: 0,
                name,
                title: topic,
                doc_type: "learning".into(),
                status: "active".into(),
                always: false,
                pinned: false,
                created: Some(created),
                raw,
                dirty: true,
                superseded: false,
                ..entries.clone()
            });
        }
    }
    notes.extend(extra);
}

fn compiled_from(raw: &str) -> Option<String> {
    let (yaml, _) = split_raw(raw)?;
    yaml.lines()
        .find_map(|line| line.strip_prefix("compiled_from:"))
        .map(|value| value.trim().trim_matches('"').to_string())
}

/// Every entry, newest first, each line linked to the entry it comes from
pub fn compile_topic(topic: &str, entries_name: &str, entries_body: &str, date: &str) -> String {
    let mut entries = parse_entries(entries_body);
    entries.retain(|entry| !entry.text.is_empty());
    entries.sort_by(|a, b| b.date.cmp(&a.date));
    let mut out = format!(
        "# {topic}\n\nCompiled from [[{entries_name}]] on {date}, {} entries, newest first.\n\n",
        entries.len()
    );
    for entry in &entries {
        let text = match parse_day(&entry.date) {
            Some(day) => absolute_dates(&entry.text, day),
            None => entry.text.clone(),
        };
        let _ = write!(
            out,
            "- {}: {text} [[{entries_name}|{}]]",
            entry.date, entry.id
        );
        if !entry.sessions.is_empty() {
            let sources = entry
                .sessions
                .iter()
                .map(|session| format!("[[{session}]]"))
                .collect::<Vec<_>>()
                .join(", ");
            let _ = write!(out, " Sources: {sources}");
        }
        out.push('\n');
    }
    out
}

/// The rows to embed, and the paths left for the next run
type Committed = (Vec<(Db, i64)>, Vec<String>);

/// Commits the groups whose notes are all as planned, so a loser never goes without its keeper
fn commit(cx: &ApplyCx<'_>, config: &Config, groups: &[Vec<Note>]) -> Result<Committed> {
    let index_tx = cx.index.unchecked_transaction()?;
    let personal_tx = cx.personal.unchecked_transaction()?;
    let now = clock::now_utc();
    let mut planned = Vec::new();
    let mut rows = Vec::new();
    let mut skipped = Vec::new();
    let mut notes = Vec::new();
    for group in groups {
        let mut fresh = true;
        for note in group {
            fresh &= as_planned(pick_tx(note.db, &index_tx, &personal_tx), config, note)?;
        }
        if fresh {
            notes.extend(group);
        } else {
            skipped.extend(group.iter().map(|note| note.path.clone()));
        }
    }
    // Rows and statuses first, so links in the bodies resolve against the new state
    for note in notes {
        let tx = pick_tx(note.db, &index_tx, &personal_tx);

        let mut text = redact::redact(&note.raw).text;
        if note.doc_id.is_some() {
            text = restamp(&fs::read_to_string(file_of(config, &note.path)?)?, text);
        }
        let bytes = text.into_bytes();
        let hash = sha256_hex(&bytes);
        let id = match note.doc_id {
            Some(id) => {
                tx.execute(
                    "UPDATE docs SET hash = ?1, rev = ?2, status = ?3, type = ?4 WHERE id = ?5",
                    params![hash, note.rev + 1, note.status, note.doc_type, id],
                )?;
                id
            }
            None => insert_doc(
                tx,
                &NewRow {
                    path: &note.path,
                    hash: &hash,
                    rev: 1,
                    title: &note.title,
                    doc_type: &note.doc_type,
                    scope: &note.scope,
                    project: note.project.as_deref(),
                    status: &note.status,
                    created: note.created.as_deref(),
                    updated: Some(&now),
                    agent: Some(AGENT),
                    source: Some("brain:consolidate"),
                    name: Some(&note.name),
                    always: false,
                },
            )?,
        };
        if note.superseded {
            log_ledger(
                tx,
                "supersede",
                &note.path,
                &serde_json::json!({ "id": doc_id(note.db, id), "agent": AGENT, "session": "consolidate" })
                    .to_string(),
            )?;
        }
        planned.push(Planned {
            path: file_of(config, &note.path)?,
            bytes: Some(bytes.clone()),
        });
        rows.push((note.db, id, bytes));
    }
    for (db, id, bytes) in &rows {
        let other = match db {
            Db::Index => cx.personal,
            Db::Personal => cx.index,
        };
        replace_body(
            pick_tx(*db, &index_tx, &personal_tx),
            other,
            *db,
            *id,
            bytes,
        )?;
    }
    let saved = write_files(&planned)?;
    if let Err(err) = index_tx.commit() {
        restore(&saved);
        return Err(err.into());
    }
    if let Err(err) = personal_tx.commit() {
        restore(&saved);
        return Err(err.into());
    }
    let embeds = rows.into_iter().map(|(db, id, _)| (db, id)).collect();
    Ok((embeds, skipped))
}

/// A note with a row still has the plan's rev and file, and the row was made from that file. A new
/// note's path is still free
fn as_planned(conn: &Connection, config: &Config, note: &Note) -> Result<bool> {
    let file = file_of(config, &note.path)?;
    let Some(id) = note.doc_id else {
        return Ok(!file.exists());
    };
    let row: Option<(i64, String)> = conn
        .query_row("SELECT rev, hash FROM docs WHERE id = ?1", [id], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()?;
    let seen = fs::read(&file).is_ok_and(|bytes| sha256_hex(&bytes) == note.seen);
    Ok(row.is_some_and(|(rev, hash)| rev == note.rev && hash == note.seen) && seen)
}

fn pick_tx<'a>(
    db: Db,
    index: &'a Transaction<'a>,
    personal: &'a Transaction<'a>,
) -> &'a Transaction<'a> {
    match db {
        Db::Index => index,
        Db::Personal => personal,
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::mem;
    use std::path::PathBuf;

    use super::*;
    use crate::upkeep::ingest::ingest;
    use crate::{config, store::sqlite};

    struct Tree {
        writer: Writer,
        config: Config,
        vault: PathBuf,
        _dir: tempfile::TempDir,
    }

    fn tree() -> Tree {
        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("vault");
        let data = dir.path().join("data");
        fs::create_dir_all(&vault).unwrap();
        fs::create_dir_all(&data).unwrap();
        let config = config::parse(&format!(
            r#"
            vault = "{vault}"
            data_dir = "{data}"
            [[sources]]
            name = "vault"
            path = "{vault}"
            glob = "**/*.md"
            scope = "global"
            read_only = false
            "#,
            vault = vault.display(),
            data = data.display(),
        ))
        .unwrap();
        let writer = Writer::spawn_configured(&config, None, None, None).unwrap();
        Tree {
            writer,
            config,
            vault,
            _dir: dir,
        }
    }

    fn put(tree: &Tree, rel: &str, text: &str) {
        let path = tree.vault.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn rule(name: &str, project: &str, updated: &str, body: &str) -> String {
        format!(
            "---\nname: {name}\ntype: feedback\nscope: project\nproject: {project}\nstatus: active\nupdated: {updated}\n---\n\n{body}\n"
        )
    }

    fn read(tree: &Tree, rel: &str) -> String {
        fs::read_to_string(tree.vault.join(rel)).unwrap()
    }

    fn options(run: Run) -> Options {
        Options {
            dry_run: run == Run::DryRun,
            today: parse_day("2026-10-29").unwrap(),
        }
    }

    #[test]
    fn the_report_names_only_notes_that_are_not_private() {
        let tree = tree();
        let same = |scope: &str| {
            format!("---\ntype: doc\nscope: {scope}\nupdated: 2026-10-01\n---\n\nDone yesterday.\n")
        };
        let rule = |scope: &str| {
            format!("---\ntype: feedback\nscope: {scope}\n---\n\nUse trash and never rm.\n")
        };
        let entries =
            |scope: &str| format!("---\ntype: learning-entry\nscope: {scope}\n---\n\nOne entry.\n");
        put(&tree, "global/open.md", &same("global"));
        put(&tree, "personal/plum-day.md", &same("personal"));
        put(&tree, "personal/plum-one.md", &rule("personal"));
        put(&tree, "personal/plum-two.md", &rule("Personal"));
        put(&tree, "global/use-trash.md", &rule("global"));
        put(&tree, "global/plum-late.md", &rule("global"));
        for topic in ["open", "plum-topic", "plum-readme"] {
            let rel = format!("global/learnings/{topic}/entries.md");
            put(&tree, &rel, &entries("global"));
        }
        // A shared note that is compiled from one the owner makes private below
        let compiled = "global/learnings/plum-topic/README.md";
        put(
            &tree,
            compiled,
            "---\ntype: learning\nscope: global\n---\n\nOld.\n",
        );
        ingest(&tree.config, &tree.writer).unwrap();
        // The owner made these private, or wrote one that is not text, and the index has not seen it
        put(&tree, "global/plum-late.md", &rule("personal"));
        let topic = "global/learnings/plum-topic/entries.md";
        put(&tree, topic, &entries("personal"));
        let readme = tree.vault.join("global/learnings/plum-readme/README.md");
        fs::write(&readme, b"\xff").unwrap();

        for run_as in [Run::DryRun, Run::Apply] {
            let report = run(&tree.writer, &tree.config, options(run_as)).unwrap();
            // The owner's own answer still names every note
            for name in [
                "plum-day",
                "plum-one",
                "plum-late",
                "plum-topic",
                "plum-readme",
            ] {
                let named = |c: &Change| c.line().contains(name);
                assert!(report.changes.iter().any(named), "{name}: {report:?}");
            }
            let text = fs::read_to_string(report.path.unwrap()).unwrap();
            assert!(text.contains("`vault/global/open.md`"), "{text}");
            assert!(text.contains("learnings/open/README.md"), "{text}");
            assert!(!text.contains("plum"), "{text}");
            let hidden = report.changes.len() - 2;
            assert!(text.contains(&format!("- {hidden} about notes")), "{text}");
        }
        assert_eq!(read(&tree, "global/plum-late.md"), rule("personal"));
        assert_eq!(fs::read(&readme).unwrap(), b"\xff");
    }

    #[test]
    fn a_rule_in_two_projects_ends_as_one_global_rule() {
        let tree = tree();
        put(
            &tree,
            "projects/shop/memory/use-trash.md",
            &rule(
                "use-trash",
                "shop",
                "2026-09-01",
                "Use trash and never rm to delete files.",
            ),
        );
        put(
            &tree,
            "projects/webapp/memory/no-rm.md",
            &rule(
                "no-rm",
                "webapp",
                "2026-10-01",
                "Use trash and never rm to delete files",
            ),
        );
        ingest(&tree.config, &tree.writer).unwrap();

        let report = run(&tree.writer, &tree.config, options(Run::Apply)).unwrap();

        let global = read(&tree, "global/no-rm.md");
        assert!(global.contains("scope: global"), "{global}");
        assert!(global.contains("status: active"), "{global}");
        assert!(global.contains("Use trash and never rm"), "{global}");
        assert!(
            global.contains(r#"supersedes: ["shop/use-trash", "webapp/no-rm"]"#),
            "{global}"
        );
        for rel in [
            "projects/shop/memory/use-trash.md",
            "projects/webapp/memory/no-rm.md",
        ] {
            let old = read(&tree, rel);
            assert!(old.contains("status: superseded"), "{old}");
            assert!(old.contains("status_at: 2026-10-29"), "{old}");
        }
        let kinds: Vec<&str> = report.changes.iter().map(|c| c.kind.as_str()).collect();
        assert_eq!(
            kinds.iter().filter(|k| **k == "promote").count(),
            1,
            "{kinds:?}"
        );
        assert_eq!(
            kinds.iter().filter(|k| **k == "supersede").count(),
            2,
            "{kinds:?}"
        );

        let conn = sqlite::open_reader(&tree.config.data_dir.join("index.db")).unwrap();
        let active: i64 = conn
            .query_row(
                "SELECT count(*) FROM docs WHERE type = 'feedback' AND status = 'active'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(active, 1);
        let scope: String = conn
            .query_row(
                "SELECT scope FROM docs WHERE type = 'feedback' AND status = 'active'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(scope, "global");

        let again = run(&tree.writer, &tree.config, options(Run::Apply)).unwrap();
        assert!(
            again.changes.iter().all(|c| c.kind != "promote"),
            "{:?}",
            again.changes
        );
    }

    #[test]
    fn a_stop_between_batches_leaves_every_rule_one_active_copy() {
        let active = |config: &Config, name: &str| -> i64 {
            let conn = sqlite::open_reader(&config.data_dir.join("index.db")).unwrap();
            conn.query_row(
                "SELECT count(*) FROM docs WHERE type = 'feedback' AND status = 'active' AND name = ?1",
                [name],
                |row| row.get(0),
            )
            .unwrap()
        };
        for stop_after in 1..=3 {
            let mut tree = tree();
            for (rule_name, body) in [
                ("use-trash", "Use trash and never rm to delete files."),
                (
                    "pin-deps",
                    "Pin every dependency version in the lockfile always.",
                ),
            ] {
                for (project, updated) in [("shop", "2026-09-01"), ("webapp", "2026-10-01")] {
                    put(
                        &tree,
                        &format!("projects/{project}/memory/{rule_name}.md"),
                        &rule(rule_name, project, updated, body),
                    );
                }
            }
            ingest(&tree.config, &tree.writer).unwrap();

            let writer = tree.writer.clone();
            let done = Cell::new(0);
            let _ = run_batched(&tree.writer, &tree.config, options(Run::Apply), 1, &|| {
                done.set(done.get() + 1);
                if done.get() == stop_after {
                    writer.close();
                }
            });
            drop(writer);
            for name in ["use-trash", "pin-deps"] {
                assert!(
                    active(&tree.config, name) >= 1,
                    "{name} lost every active copy after {stop_after} batches"
                );
            }

            drop(mem::replace(&mut tree.writer, Writer::reader_only()));
            tree.writer = Writer::spawn_configured(&tree.config, None, None, None).unwrap();
            run(&tree.writer, &tree.config, options(Run::Apply)).unwrap();
            for name in ["use-trash", "pin-deps"] {
                assert_eq!(
                    active(&tree.config, name),
                    1,
                    "{name} after {stop_after} batches"
                );
            }
            let again = run(&tree.writer, &tree.config, options(Run::Apply)).unwrap();
            assert!(again.changes.is_empty(), "{:?}", again.changes);
        }
    }

    #[test]
    fn a_stop_ends_the_plan_before_it_compares_every_pair() {
        let tree = tree();
        for project in ["shop", "webapp"] {
            put(
                &tree,
                &format!("projects/{project}/memory/use-trash.md"),
                &rule(
                    "use-trash",
                    project,
                    "2026-09-01",
                    "Use trash and never rm to delete files.",
                ),
            );
        }
        ingest(&tree.config, &tree.writer).unwrap();

        let readers = Readers::open(&tree.config).unwrap();
        let err = plan(
            &readers.cx(&tree.config),
            "2026-10-29",
            &AtomicBool::new(true),
        )
        .unwrap_err();

        assert!(err.downcast_ref::<Stopped>().is_some(), "{err:#}");
    }

    #[test]
    fn dry_run_reports_and_changes_nothing() {
        let tree = tree();
        let a = rule(
            "a",
            "shop",
            "2026-09-01",
            "Never hard wrap markdown files at all",
        );
        put(&tree, "projects/shop/memory/a.md", &a);
        put(
            &tree,
            "projects/webapp/memory/a.md",
            &rule(
                "a",
                "webapp",
                "2026-09-01",
                "Never hard wrap markdown files at all",
            ),
        );
        ingest(&tree.config, &tree.writer).unwrap();
        let report = run(&tree.writer, &tree.config, options(Run::DryRun)).unwrap();
        assert!(report.changes.iter().any(|c| c.kind == "promote"));
        assert_eq!(read(&tree, "projects/shop/memory/a.md"), a);
        assert!(!tree.vault.join("global/a.md").exists());
        assert!(read(&tree, "inbox/consolidate-2026-10-29.md").contains("Dry run"));
    }

    #[test]
    fn an_always_rule_is_proposed_and_never_superseded() {
        let tree = tree();
        let kept = "---\nname: a\ntype: feedback\nscope: project\nproject: shop\nstatus: active\nalways: true\n---\n\nRun the linter before every commit please\n";
        put(&tree, "projects/shop/memory/a.md", kept);
        put(
            &tree,
            "projects/webapp/memory/a.md",
            &rule(
                "a",
                "webapp",
                "2026-09-01",
                "Run the linter before every commit please",
            ),
        );
        ingest(&tree.config, &tree.writer).unwrap();
        let report = run(&tree.writer, &tree.config, options(Run::Apply)).unwrap();
        assert!(report.changes.iter().any(|c| c.kind == "propose"));
        assert_eq!(read(&tree, "projects/shop/memory/a.md"), kept);
        assert!(!tree.vault.join("global/a.md").exists());
    }

    #[test]
    fn same_name_in_one_project_keeps_the_newest() {
        let tree = tree();
        put(
            &tree,
            "projects/shop/memory/port.md",
            &rule(
                "port",
                "shop",
                "2026-09-01",
                "The server listens on port 8080",
            ),
        );
        put(
            &tree,
            "projects/shop/memory/sub/port.md",
            &rule(
                "port",
                "shop",
                "2026-10-01",
                "The server listens on port 9090 since the move",
            ),
        );
        ingest(&tree.config, &tree.writer).unwrap();
        let report = run(&tree.writer, &tree.config, options(Run::Apply)).unwrap();
        let old = read(&tree, "projects/shop/memory/port.md");
        assert!(old.contains("status: superseded"), "{old}");
        let new = read(&tree, "projects/shop/memory/sub/port.md");
        assert!(new.contains("status: active"), "{new}");
        assert!(new.contains("supersedes: [port]"), "{new}");
        assert!(
            report
                .changes
                .iter()
                .any(|c| c.detail.starts_with("contradicted by")),
            "{:?}",
            report.changes
        );
    }

    #[test]
    fn relative_dates_become_absolute() {
        let anchor = parse_day("2026-10-29").unwrap();
        let text = "Fixed it yesterday.\nToday the API is down until tomorrow.\nShipped 3 days ago, retry in 2 days.\nToday's plan stays.\n`today` in code\n```\ntoday\n```\n";
        let out = absolute_dates(text, anchor);
        assert_eq!(
            out,
            "Fixed it on 2026-10-28.\nOn 2026-10-29 the API is down until 2026-10-30.\nShipped on 2026-10-26, retry on 2026-10-31.\nToday's plan stays.\n`today` in code\n```\ntoday\n```\n"
        );
    }

    #[test]
    fn relative_dates_are_fixed_in_vault_notes() {
        let tree = tree();
        put(
            &tree,
            "projects/shop/memory/outage.md",
            &rule(
                "outage",
                "shop",
                "2026-10-20",
                "The relay went down yesterday",
            ),
        );
        ingest(&tree.config, &tree.writer).unwrap();
        run(&tree.writer, &tree.config, options(Run::Apply)).unwrap();
        let note = read(&tree, "projects/shop/memory/outage.md");
        assert!(note.contains("The relay went down on 2026-10-19"), "{note}");
    }

    #[test]
    fn an_index_over_the_cap_moves_its_tail_to_an_overflow_note() {
        let tree = tree();
        let mut body = String::new();
        for n in 0..250 {
            let _ = writeln!(body, "- [Note {n}](note-{n}.md)");
        }
        put(
            &tree,
            "projects/shop/memory/MEMORY.md",
            &format!(
                "---\nname: MEMORY\ntype: project\nscope: project\nproject: shop\nstatus: active\n---\n\n{body}"
            ),
        );
        ingest(&tree.config, &tree.writer).unwrap();
        run(&tree.writer, &tree.config, options(Run::Apply)).unwrap();
        let index = read(&tree, "projects/shop/memory/MEMORY.md");
        let lines = body_of(&index).lines().count();
        assert!(lines <= INDEX_LINE_CAP, "{lines}");
        assert!(index.contains("More in [[MEMORY-overflow]]"), "{index}");
        let overflow = read(&tree, "projects/shop/memory/MEMORY-overflow.md");
        assert!(overflow.contains("- [Note 249](note-249.md)"), "{overflow}");
        let kept = body_of(&index)
            .lines()
            .filter(|l| l.starts_with("- [Note"))
            .count();
        let moved = body_of(&overflow)
            .lines()
            .filter(|l| l.starts_with("- [Note"))
            .count();
        assert_eq!(kept + moved, 250);
    }

    #[test]
    fn a_changed_topic_compiles_with_every_entry() {
        let tree = tree();
        let entries = "---\nname: webapp-gotchas-entries\ntitle: gotchas entries\ntype: learning-entry\nscope: project\nproject: webapp\nstatus: active\n---\n\n# gotchas entries\n\n## 2026-10-01 aaaa1111\n\nSQLite needs WAL for the watcher\n\nSources: [[sess-a]]\n\n## 2026-10-20 bbbb2222\n\nOllama needs keep_alive set\n\nSources: [[sess-b]]\n\n## 2026-10-21 cccc3333\n\nSame as aaaa1111.\n\nSources: [[sess-c]]\n";
        put(
            &tree,
            "projects/webapp/learnings/gotchas/entries.md",
            entries,
        );
        ingest(&tree.config, &tree.writer).unwrap();
        run(&tree.writer, &tree.config, options(Run::Apply)).unwrap();
        let compiled = read(&tree, "projects/webapp/learnings/gotchas/README.md");
        assert!(compiled.contains("type: learning"), "{compiled}");
        assert!(compiled.contains("name: webapp-gotchas"), "{compiled}");
        assert!(
            compiled.contains("- 2026-10-01: SQLite needs WAL for the watcher [[webapp-gotchas-entries|aaaa1111]] Sources: [[sess-a]], [[sess-c]]"),
            "{compiled}"
        );
        assert!(
            compiled.contains("Ollama needs keep_alive set"),
            "{compiled}"
        );
        assert!(compiled.find("Ollama").unwrap() < compiled.find("SQLite").unwrap());
        assert_eq!(
            read(&tree, "projects/webapp/learnings/gotchas/entries.md"),
            entries
        );

        let again = run(&tree.writer, &tree.config, options(Run::Apply)).unwrap();
        assert!(
            again.changes.iter().all(|c| c.kind != "compile"),
            "{:?}",
            again.changes
        );
    }

    #[test]
    fn a_run_with_no_changes_writes_no_report_and_keeps_an_earlier_one() {
        let tree = tree();
        let report_file = tree.vault.join("inbox/consolidate-2026-10-29.md");

        for run_as in [Run::DryRun, Run::Apply] {
            let report = run(&tree.writer, &tree.config, options(run_as)).unwrap();
            assert!(report.changes.is_empty(), "{report:?}");
            assert_eq!(report.path, None);
            assert!(!report_file.exists(), "{run_as:?} wrote an empty report");
        }
        let (jobs, _) = tree.writer.jobs().snapshot(0);
        assert!(
            jobs["consolidate"].last_ok.is_some(),
            "the run left no record"
        );
        let events: i64 = sqlite::open_reader(&tree.config.index_db())
            .unwrap()
            .query_row(
                "SELECT count(*) FROM events WHERE kind = 'consolidate'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(events, 1, "an applied run logs its event");

        let earlier = "# Consolidate 2026-10-29\n\nApplied.\n\n- merge `a`: into b\n";
        put(&tree, "inbox/consolidate-2026-10-29.md", earlier);
        run(&tree.writer, &tree.config, options(Run::Apply)).unwrap();
        assert_eq!(read(&tree, "inbox/consolidate-2026-10-29.md"), earlier);
    }

    #[test]
    fn a_note_with_an_unindexed_hand_edit_waits_for_the_next_run() {
        let tree = tree();
        let body = "Use trash and never rm to delete files.";
        for project in ["shop", "webapp"] {
            let rel = format!("projects/{project}/memory/use-trash.md");
            put(&tree, &rel, &rule("use-trash", project, "2026-09-01", body));
        }
        ingest(&tree.config, &tree.writer).unwrap();
        let edited = rule("use-trash", "shop", "2026-09-01", body)
            .replace("scope: project", "scope: personal");
        put(&tree, "projects/shop/memory/use-trash.md", &edited);

        let report = run(&tree.writer, &tree.config, options(Run::Apply)).unwrap();
        let skipped = report.changes.iter().filter(|c| c.kind == "skip").count();
        assert_eq!(skipped, 3, "{report:?}");
        assert_eq!(read(&tree, "projects/shop/memory/use-trash.md"), edited);
        assert!(!tree.vault.join("global/use-trash.md").exists());
    }

    #[test]
    fn a_run_with_no_changes_leaves_the_dry_run_report_of_the_day() {
        let tree = tree();
        let dry_run =
            "# Consolidate 2026-10-29\n\nDry run. No note was changed.\n\n- merge `a`: into b\n";
        put(&tree, "inbox/consolidate-2026-10-29.md", dry_run);

        let report = run(&tree.writer, &tree.config, options(Run::Apply)).unwrap();

        assert_eq!(report.path, None);
        assert_eq!(read(&tree, "inbox/consolidate-2026-10-29.md"), dry_run);
    }
}
