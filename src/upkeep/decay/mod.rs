mod apply;
mod refs;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use self::apply::{apply_moves, restore_in};
use self::refs::{broken_refs, reap};
use crate::clock::{format_day, parse_day};
use crate::config::Config;
use crate::parse;
use crate::store::acl::Access;
use crate::store::db::{Apply, ApplyCx, ApplyOut, Readers, Writer, Written};
use crate::store::jobs::{Findings, Run};
use crate::store::sqlite::Db;
use crate::text::marks::REVIEW_TYPE;
use crate::upkeep::report::{Line, deserialize_path, is_private, serialize_path, write_report};
use crate::vault::write::{caught_up_doc, finish};

const STALE_SCORE: f64 = 0.3;
const STALE_DAYS: i64 = 90;
const PRUNE_DAYS: i64 = 90;
const USE_WINDOW_DAYS: i64 = 14;
const TYPE_WEIGHT: f64 = 1.0;
const USE_BOOST: f64 = 0.15;
// Holds a linked note above the stale line for as long as the link exists
const LINK_BOOST: f64 = 0.35;
/// Moves per writer command, so a write queued behind decay waits for one batch only
const BATCH: usize = 50;
/// How long decay may search the project repos before it judges without their text
const SCAN_BUDGET: Duration = Duration::from_mins(10);

#[derive(Debug, Clone)]
pub struct Options {
    pub dry_run: bool,
    pub today: i64,
    pub repos: Option<PathBuf>,
    /// The program that searches the repos and how long it may run, `rg` for `SCAN_BUDGET` unless set
    pub scan: Option<(OsString, Duration)>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Move {
    pub id: String,
    pub path: String,
    pub from: String,
    pub to: String,
    pub reason: String,
}

impl Move {
    fn line(&self) -> String {
        format!(
            "`{}` `{}` {} -> {}: {}",
            self.id, self.path, self.from, self.to, self.reason
        )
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
    pub moves: Vec<Move>,
    /// Repos whose references were left unjudged, as `project: cause`
    #[serde(default)]
    pub unjudged: Vec<String>,
}

/// Planned moves the writer commits, each only if its note is unchanged since the plan
struct MoveBatch {
    moves: Vec<(Fact, Move)>,
    day: String,
    report: String,
    applied: Arc<Mutex<Vec<Move>>>,
}

struct ReportJob {
    date: String,
    run: Run,
    lines: Vec<Line>,
}

struct RestoreJob {
    id: String,
}

struct Fact {
    id: String,
    db: Db,
    doc_id: i64,
    path: String,
    rev: i64,
    doc_type: String,
    project: Option<String>,
    status: String,
    created: Option<i64>,
    updated: Option<i64>,
    always: bool,
    pinned: bool,
    expires: Option<i64>,
    stale_since: Option<i64>,
    status_at: Option<i64>,
    file: Option<PathBuf>,
    raw: String,
    text: String,
    private: bool,
}

#[derive(Clone)]
struct Signals {
    today: i64,
    last_used: i64,
    recent_use: bool,
    linked: bool,
    broken: Vec<String>,
}

pub fn run(writer: &Writer, config: &Config, options: &Options) -> Result<Report> {
    let result = run_job(writer, config, options);
    writer.record("decay", None, &result);
    result
}

/**
 * Plans on read-only connections and searches the repos off the writer, so the writer only commits
 * moves, a batch at a time, and a write that arrives meanwhile waits for one batch at most
 **/
fn run_job(writer: &Writer, config: &Config, options: &Options) -> Result<Report> {
    let date = format_day(options.today);
    let (program, budget) = options
        .scan
        .clone()
        .unwrap_or_else(|| ("rg".into(), SCAN_BUDGET));
    let scan = Scan {
        program,
        deadline: Instant::now() + budget,
        stop: writer.closing_flag(),
        stat: |path| fs::metadata(path),
        reap,
        list: |path| fs::read_dir(path),
        unjudged: Mutex::new(Vec::new()),
    };
    let planned = plan(&Readers::open(config)?.cx(config), options, &scan)?;
    let unjudged = scan.take_unjudged();
    writer.record_findings(
        "decay",
        &Findings {
            unjudged: Some(&unjudged),
            ..Findings::default()
        },
    );
    writer.check_open()?;
    let report = report_path(config, &date);
    let open: HashSet<String> = planned
        .iter()
        .filter(|(fact, _)| !fact.private)
        .map(|(fact, _)| fact.path.clone())
        .collect();
    let mut moves = Vec::new();
    if options.dry_run {
        moves = planned.into_iter().map(|(_, next)| next).collect();
    } else {
        let mut rest = planned.into_iter().peekable();
        while rest.peek().is_some() {
            writer.check_open()?;
            let applied = Arc::new(Mutex::new(Vec::new()));
            writer.apply(Box::new(MoveBatch {
                moves: rest.by_ref().take(BATCH).collect(),
                day: date.clone(),
                report: report.clone(),
                applied: Arc::clone(&applied),
            }))?;
            moves.append(&mut applied.lock().unwrap_or_else(PoisonError::into_inner));
        }
    }
    let written = writer.apply(Box::new(ReportJob {
        date: date.clone(),
        run: if options.dry_run {
            Run::DryRun
        } else {
            Run::Apply
        },
        lines: moves
            .iter()
            .map(|next| open.contains(&next.path).then(|| next.line()))
            .collect(),
    }))?;
    Ok(Report {
        date,
        dry_run: options.dry_run,
        path: (!moves.is_empty()).then_some(written.path),
        moves,
        unjudged,
    })
}

fn report_path(config: &Config, date: &str) -> String {
    config
        .vault
        .join("inbox")
        .join(format!("decay-{date}.md"))
        .display()
        .to_string()
}

fn job_written(path: String, run: Run) -> Written {
    Written {
        id: "decay".into(),
        path,
        rev: 0,
        status: run.status().into(),
        scope: "global".into(),
        project: None,
        superseded: Vec::new(),
    }
}

pub fn restore(writer: &Writer, id: &str) -> Result<Written> {
    writer.apply(Box::new(RestoreJob { id: id.to_string() }))
}

impl Apply for MoveBatch {
    fn apply(self: Box<Self>, cx: &ApplyCx<'_>) -> ApplyOut {
        match apply_moves(cx, &self.moves, &self.day) {
            Ok(applied) => {
                let changed = !applied.is_empty();
                *self.applied.lock().unwrap_or_else(PoisonError::into_inner) = applied;
                ApplyOut {
                    result: Ok(job_written(self.report, Run::Apply)),
                    embeds: Vec::new(),
                    changed,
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
        let result = cx
            .config
            .context("writer has no vault")
            .and_then(|config| write_report(config, ("Decay", &self.date), self.run, &self.lines))
            .map(|path| job_written(path, self.run));
        ApplyOut {
            result,
            embeds: Vec::new(),
            changed: false,
        }
    }
}

impl Apply for RestoreJob {
    fn apply(self: Box<Self>, cx: &ApplyCx<'_>) -> ApplyOut {
        // A restore rewrites the status and the hash only, so an edit the index missed would stay unindexed
        finish(caught_up_doc(cx, (&self.id, &Access::all()), || {
            let (written, embeds) = restore_in(cx, &self.id)?;
            Ok(ApplyOut {
                result: Ok(written),
                embeds,
                changed: true,
            })
        }))
    }
}

/// Each move with the note it was decided on, read from `cx`, which is a reader
fn plan(cx: &ApplyCx<'_>, options: &Options, scan: &Scan) -> Result<Vec<(Fact, Move)>> {
    let config = cx.config.context("writer has no vault")?;
    let repos = options.repos.clone().or_else(|| config.repos.clone());
    let facts = load_facts(cx, config)?;
    let warmth = warmth(cx);
    let uses = use_days(cx.index)?;
    let broken = broken_refs(&facts, repos.as_deref(), scan, &config.decay.exempt_folders);
    let mut planned = Vec::new();
    for fact in facts {
        let signals = signals_for(&fact, options.today, &warmth, &uses, &broken);
        if let Some(next) = decide(&fact, &signals, &config.decay.exempt_folders) {
            planned.push((fact, next));
        }
    }
    planned.sort_by(|(_, a), (_, b)| a.path.cmp(&b.path).then_with(|| a.id.cmp(&b.id)));
    Ok(planned)
}

/// The repo search: its program, when it must end, the flag that ends it early, and its file calls
struct Scan {
    program: OsString,
    deadline: Instant,
    stop: Arc<AtomicBool>,
    stat: fn(&Path) -> io::Result<fs::Metadata>,
    reap: fn(Child),
    list: fn(&Path) -> io::Result<fs::ReadDir>,
    /// Each repo left unjudged and why, filled by `broken_refs`
    unjudged: Mutex<Vec<String>>,
}

fn signals_for(
    fact: &Fact,
    today: i64,
    warmth: &Warmth,
    uses: &HashMap<String, i64>,
    broken: &HashMap<String, Vec<String>>,
) -> Signals {
    let cited = warmth.cited.get(&fact.id).copied();
    let opened = uses.get(&fact.path).copied();
    let last_used = [fact.updated, fact.created, cited, opened]
        .into_iter()
        .flatten()
        .max()
        .unwrap_or(today);
    let recent_use = opened.is_some_and(|day| today - day <= USE_WINDOW_DAYS)
        || cited.is_some_and(|day| today - day <= USE_WINDOW_DAYS);
    Signals {
        today,
        last_used,
        recent_use,
        linked: warmth.linked.contains(&fact.id),
        broken: broken.get(&fact.id).cloned().unwrap_or_default(),
    }
}

fn decide(fact: &Fact, signals: &Signals, exempt: &[String]) -> Option<Move> {
    if fact.file.is_none() || fact.path.contains("/inbox/decay-") {
        return None;
    }
    if fact.pinned || fact.always {
        return None;
    }
    if matches!(fact.status.as_str(), "archived" | "superseded") {
        let since = fact
            .status_at
            .or(fact.updated)
            .or(fact.created)
            .unwrap_or(signals.today);
        let age = signals.today - since;
        if age >= PRUNE_DAYS {
            return Some(movement(
                fact,
                "pruned",
                format!("{} for {age} days", fact.status),
            ));
        }
        return None;
    }
    if let Some(expires) = fact.expires
        && expires <= signals.today
        && matches!(fact.status.as_str(), "active" | "stale")
    {
        return Some(movement(
            fact,
            "archived",
            format!("expired on {}", format_day(expires)),
        ));
    }
    if score_exempt(fact, exempt) {
        return None;
    }
    let broken = !signals.broken.is_empty();
    let score = note_score(half_life(&fact.doc_type), age_days(signals), signals);
    if fact.status == "stale" {
        if !broken && score >= STALE_SCORE {
            return Some(movement(
                fact,
                "active",
                format!("score {score:.2} recovered"),
            ));
        }
        let since = fact
            .stale_since
            .or(fact.updated)
            .or(fact.created)
            .unwrap_or(signals.today);
        let stale_days = signals.today - since;
        let used_since = signals.last_used > since;
        if stale_days >= STALE_DAYS && !used_since {
            return Some(movement(
                fact,
                "archived",
                format!("stale for {stale_days} days with no use"),
            ));
        }
        return None;
    }
    if fact.status == "active" {
        if broken {
            return Some(movement(
                fact,
                "stale",
                format!("broken reference: {}", signals.broken.join(", ")),
            ));
        }
        if score < STALE_SCORE {
            return Some(movement(
                fact,
                "stale",
                format!("score {score:.2} is below 0.3"),
            ));
        }
    }
    None
}

fn movement(fact: &Fact, to: &str, reason: String) -> Move {
    Move {
        id: fact.id.clone(),
        path: fact.path.clone(),
        from: fact.status.clone(),
        to: to.to_string(),
        reason,
    }
}

fn score_exempt(fact: &Fact, exempt: &[String]) -> bool {
    matches!(
        fact.doc_type.as_str(),
        "user" | "feedback" | "journal" | "research" | "learning-entry" | REVIEW_TYPE
    ) || exempt
        .iter()
        .any(|folder| fact.path.contains(&format!("/{folder}/")))
}

fn half_life(doc_type: &str) -> i64 {
    match doc_type {
        "learning" | "project" => 182,
        "session" => 60,
        "handoff" => 14,
        _ => 365,
    }
}

fn age_days(signals: &Signals) -> i64 {
    (signals.today - signals.last_used).max(0)
}

#[expect(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    reason = "a day count is far below 2^52, so it converts to f64 exactly"
)]
fn note_score(half_life_days: i64, age: i64, signals: &Signals) -> f64 {
    let half = half_life_days.max(1) as f64;
    let decay = TYPE_WEIGHT * 0.5_f64.powf(age as f64 / half);
    let use_boost = if signals.recent_use { USE_BOOST } else { 0.0 };
    let link_boost = if signals.linked { LINK_BOOST } else { 0.0 };
    decay + use_boost + link_boost
}

struct Warmth {
    linked: HashSet<String>,
    cited: HashMap<String, i64>,
}

fn warmth(cx: &ApplyCx<'_>) -> Warmth {
    let mut warmth = Warmth {
        linked: HashSet::new(),
        cited: HashMap::new(),
    };
    let _ = collect_warmth(cx.index, Db::Index, &mut warmth);
    let _ = collect_warmth(cx.personal, Db::Personal, &mut warmth);
    warmth
}

fn collect_warmth(conn: &Connection, db: Db, warmth: &mut Warmth) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT l.dst, l.src, d.status, d.updated
         FROM links l JOIN docs d ON d.id = l.src",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?,
        ))
    })?;
    for row in rows {
        let (dst, src, status, updated) = row?;
        if dst == format!("{}:{src}", db.as_str()) {
            continue;
        }
        if status == "active" {
            warmth.linked.insert(dst.clone());
        }
        if matches!(status.as_str(), "active" | "stale")
            && let Some(day) = updated.as_deref().and_then(parse_day)
        {
            let slot = warmth.cited.entry(dst).or_insert(day);
            if day > *slot {
                *slot = day;
            }
        }
    }
    Ok(())
}

fn use_days(conn: &Connection) -> Result<HashMap<String, i64>> {
    let mut stmt = conn.prepare("SELECT path, MAX(ts) FROM uses GROUP BY path")?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut out = HashMap::new();
    for row in rows {
        let (path, ts) = row?;
        if let Some(day) = parse_day(&ts) {
            out.insert(path, day);
        }
    }
    Ok(out)
}

fn load_facts(cx: &ApplyCx<'_>, config: &Config) -> Result<Vec<Fact>> {
    let mut facts = Vec::new();
    load_db(cx.index, Db::Index, config, &mut facts)?;
    load_db(cx.personal, Db::Personal, config, &mut facts)?;
    Ok(facts)
}

fn load_db(conn: &Connection, db: Db, config: &Config, facts: &mut Vec<Fact>) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT id, path, rev, type, project, status, created, updated, always
         FROM docs ORDER BY path",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(Row {
            id: row.get(0)?,
            path: row.get(1)?,
            rev: row.get(2)?,
            doc_type: row.get(3)?,
            project: row.get(4)?,
            status: row.get(5)?,
            created: row.get(6)?,
            updated: row.get(7)?,
            always: row.get::<_, i64>(8)? != 0,
        })
    })?;
    for row in rows {
        facts.push(fact_from(db, row?, config));
    }
    Ok(())
}

struct Row {
    id: i64,
    path: String,
    rev: i64,
    doc_type: String,
    project: Option<String>,
    status: String,
    created: Option<String>,
    updated: Option<String>,
    always: bool,
}

fn fact_from(db: Db, row: Row, config: &Config) -> Fact {
    let file = vault_file(config, &row.path);
    let raw = file
        .as_ref()
        .and_then(|path| fs::read_to_string(path).ok())
        .unwrap_or_default();
    let parsed = parse(Path::new(&row.path), &raw);
    let status = parsed
        .status
        .clone()
        .filter(|status| {
            matches!(
                status.as_str(),
                "active" | "stale" | "archived" | "superseded"
            )
        })
        .unwrap_or(row.status);
    Fact {
        private: is_private(config, db, &row.path, parsed.scope.as_deref()),
        id: format!("{}:{}", db.as_str(), row.id),
        db,
        doc_id: row.id,
        path: row.path,
        rev: row.rev,
        doc_type: parsed.doc_type.unwrap_or(row.doc_type),
        project: parsed.project.or(row.project),
        status,
        created: row.created.as_deref().and_then(parse_day),
        updated: parsed
            .updated
            .as_deref()
            .or(row.updated.as_deref())
            .and_then(parse_day),
        always: parsed.always.unwrap_or(false) || row.always,
        pinned: parsed.pinned.unwrap_or(false),
        expires: parsed.expires.as_deref().and_then(parse_day),
        stale_since: parsed.stale_since.as_deref().and_then(parse_day),
        status_at: parsed.status_at.as_deref().and_then(parse_day),
        file: if raw.is_empty() { None } else { file },
        text: parsed.body,
        raw,
    }
}

fn vault_file(config: &Config, doc_path: &str) -> Option<PathBuf> {
    let (name, rel) = doc_path.split_once('/')?;
    if rel.split('/').any(|part| part.is_empty() || part == "..") {
        return None;
    }
    let source = config.source(name)?;
    if source.read_only {
        return None;
    }
    let file = source.path.join(rel);
    if !file.starts_with(&config.vault) {
        return None;
    }
    Some(file)
}
