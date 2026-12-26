//! Lint pass: contradictions, stale claims, orphan notes and the always-rules size caps

use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::clock::{format_day, parse_day};
use crate::config::{Config, SESSIONS, Source};
use crate::store::db::{Apply, ApplyCx, ApplyOut, Readers, Writer, Written};
use crate::store::index::{db_for, row_scope, wrong_scope};
use crate::store::sqlite::Db;
use crate::text::chunk::count_tokens;
use crate::text::entries::similarity;
use crate::text::marks::REVIEW_TYPE;
use crate::text::props::Schema;
use crate::text::{meta, props};
use crate::upkeep::ingest::walk_files;
use crate::upkeep::report::{deserialize_path, serialize_path};
use crate::vault::write::{Planned, body_of, file_of, write_files};

/// Global always-rules stay under this many tokens
pub const GLOBAL_CAP_TOKENS: usize = 3000;
/// Each project's always-rules stay under this many tokens
pub const PROJECT_CAP_TOKENS: usize = 1000;
/// Content words of two notes this alike, with opposite polarity, are a contradiction
const CONTRADICTION_SIMILARITY: f64 = 0.6;
const MIN_WORDS: usize = 3;
const NEGATORS: [&str; 8] = [
    "never", "not", "no", "dont", "don't", "cannot", "avoid", "without",
];
const POLARITY_WORDS: [&str; 3] = ["always", "must", "should"];
const EXEMPT_TYPES: [&str; 5] = ["journal", "handoff", "session", "learnings", REVIEW_TYPE];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    /// Always-rules over their size cap, the only finding that fails the run
    Cap,
    Contradiction,
    Stale,
    Orphan,
    /// A tagged note without a key its tag's schema requires
    Schema,
    /// Frontmatter that names a scope brain does not take as it is
    Scope,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cap => "cap",
            Self::Contradiction => "contradiction",
            Self::Stale => "stale",
            Self::Orphan => "orphan",
            Self::Schema => "schema",
            Self::Scope => "scope",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub kind: Kind,
    pub path: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub date: String,
    /// `None` when the run had nothing to report, so it wrote no file
    #[serde(
        default,
        serialize_with = "serialize_path",
        deserialize_with = "deserialize_path"
    )]
    pub path: Option<String>,
    pub findings: Vec<Finding>,
}

impl Report {
    /// The run fails when an always-rules list is over its cap
    pub fn failed(&self) -> bool {
        self.findings.iter().any(|f| f.kind == Kind::Cap)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Options {
    pub today: i64,
}

struct ReportJob {
    date: String,
    findings: Vec<Finding>,
    /// The paths of the private notes, which the global report must not name
    private: HashSet<String>,
}

struct Note {
    db: Db,
    id: i64,
    path: String,
    title: String,
    doc_type: String,
    scope: String,
    project: Option<String>,
    status: String,
    always: bool,
    /// In the personal database, or private in its file when the index has not seen a change yet
    private: bool,
    raw: String,
}

impl Note {
    fn body(&self) -> String {
        body_of(&self.raw)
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
    writer.record("lint", None, &result);
    result
}

/// Reads on read-only connections, so the writer only writes the report
fn run_job(writer: &Writer, config: &Config, options: Options) -> Result<Report> {
    let date = format_day(options.today);
    let (findings, private) = find(&Readers::open(config)?.cx(config), options)?;
    writer.check_open()?;
    let written = writer.apply(Box::new(ReportJob {
        date: date.clone(),
        findings: findings.clone(),
        private,
    }))?;
    Ok(Report {
        date,
        path: (!findings.is_empty()).then_some(written.path),
        findings,
    })
}

impl Apply for ReportJob {
    fn apply(self: Box<Self>, cx: &ApplyCx<'_>) -> ApplyOut {
        let result = cx
            .config
            .context("writer has no vault")
            .and_then(|config| write_report(config, &self))
            .map(|path| Written {
                id: "lint".into(),
                path,
                rev: 0,
                status: "applied".into(),
                scope: "global".into(),
                project: None,
                superseded: Vec::new(),
            });
        ApplyOut {
            result,
            embeds: Vec::new(),
            changed: false,
        }
    }
}

/// The findings, and the paths of the private notes
fn find(cx: &ApplyCx<'_>, options: Options) -> Result<(Vec<Finding>, HashSet<String>)> {
    let config = cx.config.context("writer has no vault")?;
    let mut notes = Vec::new();
    load_db(cx.index, Db::Index, config, &mut notes)?;
    load_db(cx.personal, Db::Personal, config, &mut notes)?;

    let mut findings = Vec::new();
    caps(&notes, &mut findings);
    contradictions(&notes, &mut findings);
    stale(cx, &notes, options.today, &mut findings)?;
    orphans(cx, &notes, &mut findings)?;
    schemas(&notes, &mut findings);
    for note in notes.iter().filter(|n| live(n)) {
        if let Some((name, rel)) = note.path.split_once('/')
            && let Some(source) = config.source(name)
        {
            findings.extend(scope_of(source, rel, &note.raw));
        }
    }
    let private = notes
        .into_iter()
        .filter_map(|note| note.private.then_some(note.path))
        .collect();
    Ok((findings, private))
}

fn scope_of(source: &Source, rel: &str, raw: &str) -> Option<Finding> {
    let detail = wrong_scope(source, &source.path.join(rel), raw)?;
    Some(Finding {
        kind: Kind::Scope,
        path: format!("{}/{rel}", source.name),
        detail,
    })
}

/// The scope findings of every source, from the files alone. It opens no index and asks no server,
/// so a new release can list them beside the one that still runs. What it cannot read goes to stderr
pub fn scopes(config: &Config) -> Vec<Finding> {
    let mut findings = Vec::new();
    for source in config.sources.iter().filter(|s| s.name != SESSIONS) {
        let files = walk_files(source, &config.vault).unwrap_or_else(|err| {
            eprintln!("lint: source {} is not checked: {err:#}", source.name);
            Vec::new()
        });
        for file in files {
            match fs::read_to_string(&file) {
                Ok(raw) => findings.extend(scope_of(source, &source.rel(&file), &raw)),
                Err(err) => eprintln!("lint: {} is not checked: {err}", file.display()),
            }
        }
    }
    findings
}

fn load_db(conn: &Connection, db: Db, config: &Config, notes: &mut Vec<Note>) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT id, path, title, type, scope, project, status, always FROM docs ORDER BY path",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, Option<String>>(5)?,
            row.get::<_, String>(6)?,
            row.get::<_, i64>(7)? != 0,
        ))
    })?;
    for row in rows {
        let (id, path, title, doc_type, scope, project, status, always) = row?;
        let Ok(file) = file_of(config, &path) else {
            continue;
        };
        let Ok(raw) = fs::read_to_string(file) else {
            continue;
        };
        let parsed = crate::parse(Path::new(&path), &raw);
        let named = parsed.scope.as_deref();
        let on_disk = path.split_once('/').and_then(|(name, rel)| {
            let source = config.source_named(name)?;
            Some(row_scope(&source, &source.path.join(rel), named))
        });
        notes.push(Note {
            private: db == Db::Personal
                || on_disk.is_none_or(|scope| db_for(scope) == Db::Personal),
            db,
            id,
            path,
            title,
            doc_type: parsed.doc_type.unwrap_or(doc_type),
            scope,
            project: parsed.project.or(project),
            status,
            always: always || parsed.always.unwrap_or(false),
            raw,
        });
    }
    Ok(())
}

fn live(note: &Note) -> bool {
    matches!(note.status.as_str(), "active" | "stale")
}

/// Tokens as `brain context` prints them: a heading and the body of each rule
fn rule_tokens(note: &Note) -> usize {
    count_tokens(&format!("## {}\n{}", note.title, note.body()))
}

fn caps(notes: &[Note], findings: &mut Vec<Finding>) {
    let mut owners: Vec<(String, usize, usize)> = Vec::new();
    for note in notes.iter().filter(|n| n.always && live(n)) {
        let owner = note.owner();
        let tokens = rule_tokens(note);
        match owners.iter_mut().find(|(name, _, _)| *name == owner) {
            Some((_, total, count)) => {
                *total += tokens;
                *count += 1;
            }
            None => owners.push((owner, tokens, 1)),
        }
    }
    owners.sort();
    for (owner, total, count) in owners {
        let cap = if owner.starts_with("project:") {
            PROJECT_CAP_TOKENS
        } else {
            GLOBAL_CAP_TOKENS
        };
        if total > cap {
            findings.push(Finding {
                kind: Kind::Cap,
                path: owner,
                detail: format!(
                    "{count} always-rules use {total} tokens, over the cap of {cap}. Merge or drop rules"
                ),
            });
        }
    }
}

fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '\'')
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// An odd count of negators reads as a prohibition
fn negative(words: &[String]) -> bool {
    words
        .iter()
        .filter(|word| NEGATORS.contains(&word.as_str()))
        .count()
        % 2
        == 1
}

fn content(words: &[String]) -> String {
    words
        .iter()
        .filter(|w| !NEGATORS.contains(&w.as_str()) && !POLARITY_WORDS.contains(&w.as_str()))
        .cloned()
        .collect::<Vec<_>>()
        .join(" ")
}

fn contradictions(notes: &[Note], findings: &mut Vec<Finding>) {
    let pool: Vec<(&Note, Vec<String>)> = notes
        .iter()
        .filter(|n| n.status == "active" && !EXEMPT_TYPES.contains(&n.doc_type.as_str()))
        .filter(|n| !n.path.contains("/inbox/") && !n.path.starts_with("inbox/"))
        .map(|n| (n, words(&n.body())))
        .filter(|(_, w)| w.len() >= MIN_WORDS)
        .collect();
    for (i, (left, left_words)) in pool.iter().enumerate() {
        for (right, right_words) in &pool[i + 1..] {
            if left.db != right.db
                || left.owner() != right.owner()
                || negative(left_words) == negative(right_words)
            {
                continue;
            }

            let (left_content, right_content) = (content(left_words), content(right_words));
            if similarity(&left_content, &right_content) >= CONTRADICTION_SIMILARITY {
                findings.push(Finding {
                    kind: Kind::Contradiction,
                    path: left.path.clone(),
                    detail: format!(
                        "opposes `{}`, same subject with the opposite polarity",
                        right.path
                    ),
                });
            }
        }
    }
}

/// Active notes that point at a missing target or carry an `expires` date already past
fn stale(cx: &ApplyCx<'_>, notes: &[Note], today: i64, findings: &mut Vec<Finding>) -> Result<()> {
    for note in notes.iter().filter(|n| n.status == "active") {
        let conn = conn_of(cx, note.db);
        let mut stmt = conn
            .prepare("SELECT dst FROM links WHERE src = ?1 AND dst LIKE 'broken:%' ORDER BY dst")?;
        let broken: Vec<String> = stmt
            .query_map([note.id], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<_>>()?;
        // A review links its session, which brain gets later or, from an agent it does not collect, never
        if !broken.is_empty() && note.doc_type != REVIEW_TYPE {
            let targets: Vec<&str> = broken
                .iter()
                .map(|dst| dst.trim_start_matches("broken:"))
                .collect();
            findings.push(Finding {
                kind: Kind::Stale,
                path: note.path.clone(),
                detail: format!("broken link to {}", targets.join(", ")),
            });
        }
        let parsed = crate::parse(Path::new(&note.path), &note.raw);
        if let Some(day) = parsed.expires.as_deref().and_then(parse_day)
            && day < today
        {
            findings.push(Finding {
                kind: Kind::Stale,
                path: note.path.clone(),
                detail: format!("expired on {}", format_day(day)),
            });
        }
    }
    Ok(())
}

/// Active notes no other note links to
fn orphans(cx: &ApplyCx<'_>, notes: &[Note], findings: &mut Vec<Finding>) -> Result<()> {
    let mut linked: HashSet<String> = HashSet::new();
    for conn in [cx.index, cx.personal] {
        let mut stmt = conn.prepare(
            "SELECT DISTINCT l.dst FROM links l JOIN docs d ON d.id = l.src WHERE l.dst NOT LIKE 'broken:%'",
        )?;
        for dst in stmt.query_map([], |row| row.get::<_, String>(0))? {
            linked.insert(dst?);
        }
    }
    for note in notes {
        let skip = note.status != "active"
            || note.always
            || EXEMPT_TYPES.contains(&note.doc_type.as_str())
            || note.path.contains("/inbox/")
            || note.path.starts_with("inbox/")
            || parsed_pinned(note);
        if skip || linked.contains(&format!("{}:{}", note.db.as_str(), note.id)) {
            continue;
        }

        findings.push(Finding {
            kind: Kind::Orphan,
            path: note.path.clone(),
            detail: "no note links to it".into(),
        });
    }
    Ok(())
}

/// Live notes that carry a tag whose `schemas/<tag>.md` requires a key the note lacks
fn schemas(notes: &[Note], findings: &mut Vec<Finding>) {
    let mut schemas: Vec<(String, Schema)> = Vec::new();
    for note in notes.iter().filter(|n| live(n)) {
        if let Some(tag) = props::schema_tag(&note.path)
            && !schemas.iter().any(|(seen, _)| *seen == tag)
        {
            let parsed = crate::parse(Path::new(&note.path), &note.raw);
            schemas.push((tag, Schema::of(&parsed.frontmatter)));
        }
    }
    if schemas.is_empty() {
        return;
    }

    for note in notes.iter().filter(|n| live(n)) {
        if props::schema_tag(&note.path).is_some() {
            continue;
        }

        let parsed = crate::parse(Path::new(&note.path), &note.raw);
        let tags = meta::meta_of(&parsed).tags;
        for (tag, schema) in &schemas {
            if !tags.contains(tag) {
                continue;
            }

            let missing = schema.missing(&parsed.frontmatter);
            if !missing.is_empty() {
                findings.push(Finding {
                    kind: Kind::Schema,
                    path: note.path.clone(),
                    detail: format!("#{tag} requires {}", missing.join(", ")),
                });
            }
        }
    }
}

fn parsed_pinned(note: &Note) -> bool {
    crate::parse(Path::new(&note.path), &note.raw)
        .pinned
        .unwrap_or(false)
}

fn conn_of<'a>(cx: &'a ApplyCx<'_>, db: Db) -> &'a Connection {
    match db {
        Db::Index => cx.index,
        Db::Personal => cx.personal,
    }
}

/// Whether a finding names a private note, as itself or as the other side of a contradiction
fn names_private(finding: &Finding, private: &HashSet<String>) -> bool {
    let other = finding.detail.split('`').nth(1);
    private.contains(&finding.path)
        || (finding.kind == Kind::Contradiction && other.is_some_and(|path| private.contains(path)))
}

/// Returns the report's path, empty when there is nothing to report. The report is a global note, so
/// it only counts the findings about private ones, which the run itself answers to the owner
fn write_report(config: &Config, job: &ReportJob) -> Result<String> {
    let (date, findings) = (&job.date, &job.findings);
    let path = config.vault.join("inbox").join(format!("lint-{date}.md"));
    if findings.is_empty() {
        return Ok(String::new());
    }

    let mut body = format!("# Lint {date}\n\n");
    for kind in [
        Kind::Cap,
        Kind::Contradiction,
        Kind::Stale,
        Kind::Orphan,
        Kind::Schema,
        Kind::Scope,
    ] {
        let group: Vec<&Finding> = findings.iter().filter(|f| f.kind == kind).collect();
        if group.is_empty() {
            continue;
        }

        let _ = write!(body, "## {} ({})\n\n", kind.as_str(), group.len());
        // The report is global and these notes may be private, so it says only how many there are
        if kind == Kind::Scope {
            body.push_str("The owner lists them with `brain lint --scopes`.\n\n");
            continue;
        }

        let (hidden, shown): (Vec<&Finding>, Vec<&Finding>) = group
            .into_iter()
            .partition(|finding| names_private(finding, &job.private));
        for finding in shown {
            let _ = writeln!(body, "- `{}`: {}", finding.path, finding.detail);
        }
        if !hidden.is_empty() {
            let _ = writeln!(
                body,
                "- {} about private notes, which `brain lint` prints for the owner",
                hidden.len()
            );
        }
        body.push('\n');
    }
    let text = format!(
        "---\nname: lint-{date}\ntitle: Lint {date}\ntype: doc\nscope: global\nstatus: active\n---\n\n{body}"
    );
    write_files(&[Planned {
        path: path.clone(),
        bytes: Some(text.into_bytes()),
    }])?;
    Ok(path.display().to_string())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::config;
    use crate::upkeep::ingest::ingest;

    fn tree() -> (Writer, Config, PathBuf, tempfile::TempDir) {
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
        (writer, config, vault, dir)
    }

    fn put(vault: &Path, rel: &str, text: &str) {
        let path = vault.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn options() -> Options {
        Options {
            today: parse_day("2026-10-29").unwrap(),
        }
    }

    #[test]
    fn a_note_missing_a_required_schema_key_is_reported() {
        let (writer, config, vault, _dir) = tree();
        put(
            &vault,
            "schemas/book.md",
            "---\nname: book\nscope: global\nproperties:\n  author: text\n  rating: number\nrequired: [author]\n---\n\nBooks.\n",
        );
        put(
            &vault,
            "books/dune.md",
            "---\nname: dune\nscope: global\ntags: [book]\nauthor: Frank Herbert\n---\n\nSand.\n",
        );
        put(
            &vault,
            "books/nameless.md",
            "---\nname: nameless\nscope: global\nrating: 3\n---\n\nA #book with no author.\n",
        );
        ingest(&config, &writer).unwrap();

        let report = run(&writer, &config, options()).unwrap();

        let schema: Vec<&Finding> = report
            .findings
            .iter()
            .filter(|f| f.kind == Kind::Schema)
            .collect();
        assert_eq!(schema.len(), 1, "{:?}", report.findings);
        assert!(schema[0].path.ends_with("books/nameless.md"));
        assert_eq!(schema[0].detail, "#book requires author");
        assert!(!report.failed());
    }

    #[test]
    fn the_report_counts_a_private_note_and_names_only_the_others() {
        let (writer, config, vault, _dir) = tree();
        let rule = |scope: &str, verb: &str, expires: &str| {
            format!(
                "---\nscope: {scope}\nexpires: {expires}\n---\n\n{verb} deploy the webapp on Fridays\n"
            )
        };
        put(
            &vault,
            "notes/open-one.md",
            &rule("global", "Always", "2026-01-01"),
        );
        put(
            &vault,
            "notes/open-two.md",
            &rule("global", "Never", "2027-01-01"),
        );
        put(
            &vault,
            "personal/plum-one.md",
            &rule("personal", "Always", "2026-01-01"),
        );
        put(
            &vault,
            "personal/plum-two.md",
            &rule("personal", "Never", "2027-01-01"),
        );
        put(
            &vault,
            "personal/plum-money.md",
            "---\nscope: finance\n---\n\nTaxes [[plum-gone]]\n",
        );
        put(
            &vault,
            "notes/zplum-late.md",
            &rule("global", "Never", "2026-01-01"),
        );
        put(
            &vault,
            "personal/plum-back.md",
            "---\nscope: personal\n---\n\nShort\n",
        );
        ingest(&config, &writer).unwrap();
        // The owner opened this one and made the next one private, and the index has not seen it
        put(
            &vault,
            "personal/plum-back.md",
            "---\nscope: global\n---\n\nShort\n",
        );
        put(
            &vault,
            "notes/zplum-late.md",
            &rule("personal", "Never", "2026-01-01"),
        );

        let report = run(&writer, &config, options()).unwrap();
        // The owner's own answer still names every note
        let named = |kind: Kind, path: &str| {
            report
                .findings
                .iter()
                .any(|f| f.kind == kind && f.path == path)
        };
        assert!(named(Kind::Contradiction, "vault/personal/plum-one.md"));
        assert!(named(Kind::Contradiction, "vault/notes/open-one.md"));
        assert!(named(Kind::Stale, "vault/personal/plum-money.md"));

        let text = fs::read_to_string(report.path.unwrap()).unwrap();
        assert!(!text.contains("plum"), "{text}");
        assert!(text.contains("opposes `vault/notes/open-two.md`"), "{text}");
        assert!(
            text.contains("- `vault/notes/open-one.md`: expired on 2026-01-01"),
            "{text}"
        );
        // open-one against the late note, and the pair of private notes
        assert!(text.contains("## contradiction (3)"), "{text}");
        assert_eq!(text.matches("- 2 about private notes").count(), 1, "{text}");
        assert_eq!(text.matches("- 3 about private notes").count(), 1, "{text}");
        assert_eq!(text.matches("- 5 about private notes").count(), 1, "{text}");
    }

    #[test]
    fn a_wrong_scope_is_listed_from_the_index_and_from_the_files_alone() {
        let (writer, config, vault, _dir) = tree();
        for (name, front) in [
            ("typo", "scope: Privat"),
            ("case", "scope: Global"),
            ("broken", "scope: personal\ntags: ["),
            ("rule", "always: true\ntags: ["),
            ("fine", "scope: personal"),
            ("none", "title: none"),
        ] {
            let text = format!("---\n{front}\n---\n\nplumword\n");
            put(&vault, &format!("notes/{name}.md"), &text);
        }
        let wanted = [
            ("broken", "the frontmatter is broken, so the note is personal and not global as its folder"),
            ("case", "the scope is not spelled as brain takes it, so the note has the scope of its folder, global"),
            ("rule", "the frontmatter is broken, and the note is still an always-rule"),
            ("typo", "the scope is not spelled as brain takes it, so the note is personal and not global as its folder"),
        ]
        .map(|(name, detail)| Finding {
            kind: Kind::Scope,
            path: format!("vault/notes/{name}.md"),
            detail: detail.into(),
        });
        // Before any pass, as beside an older release
        assert_eq!(scopes(&config), wanted);
        let mut unmounted = config.clone();
        let mut away = config.sources[0].clone();
        away.path = vault.join("away");
        unmounted.sources.insert(0, away);
        assert_eq!(scopes(&unmounted), wanted);

        ingest(&config, &writer).unwrap();
        let report = run(&writer, &config, options()).unwrap();
        let mut found: Vec<Finding> = report.findings.clone();
        found.retain(|f| f.kind == Kind::Scope);
        found.sort_by(|a, b| a.path.cmp(&b.path));
        assert_eq!(found, wanted);
        let text = fs::read_to_string(report.path.unwrap()).unwrap();
        assert!(
            text.contains("## scope (4)\n\nThe owner lists them"),
            "{text}"
        );
        // The report is global, and it names no note for its scope nor quotes one
        for hidden in ["Privat", "the scope is", "frontmatter is broken"] {
            assert!(!text.contains(hidden), "{text}");
        }
    }

    #[test]
    fn a_fixture_vault_lists_a_contradiction_an_orphan_and_a_cap() {
        let (writer, config, vault, _dir) = tree();
        put(
            &vault,
            "global/use-yarn.md",
            "---\nname: use-yarn\ntype: feedback\nscope: global\n---\n\nAlways use yarn to install packages in this repo.\n\nSee [[lone-note]].\n",
        );
        put(
            &vault,
            "global/no-yarn.md",
            "---\nname: no-yarn\ntype: feedback\nscope: global\n---\n\nNever use yarn to install packages in this repo.\n\nSee [[lone-note]].\n",
        );
        put(
            &vault,
            "global/lone-note.md",
            "---\nname: lone-note\ntype: doc\nscope: global\n---\n\nSomething nobody links to elsewhere.\n",
        );
        let rules = "Keep every deploy small and reversible. ".repeat(800);
        put(
            &vault,
            "global/big-rules.md",
            &format!(
                "---\nname: big-rules\ntitle: big-rules\nscope: global\nalways: true\n---\n\n{rules}\n"
            ),
        );
        ingest(&config, &writer).unwrap();

        let report = run(&writer, &config, options()).unwrap();

        assert!(report.failed(), "{:?}", report.findings);
        let has = |kind: Kind, path: &str| {
            report
                .findings
                .iter()
                .any(|f| f.kind == kind && f.path.contains(path))
        };
        assert!(has(Kind::Cap, "global"), "{:?}", report.findings);
        assert!(has(Kind::Contradiction, "yarn"), "{:?}", report.findings);
        assert!(has(Kind::Orphan, "use-yarn"), "{:?}", report.findings);
        let text = fs::read_to_string(vault.join("inbox/lint-2026-10-29.md")).unwrap();
        assert!(text.contains("## cap"), "{text}");
        assert!(text.contains("## contradiction"), "{text}");
        assert!(text.contains("## orphan"), "{text}");
    }

    #[test]
    fn a_clean_vault_passes() {
        let (writer, config, vault, _dir) = tree();
        put(
            &vault,
            "global/small-rule.md",
            "---\nname: small-rule\ntitle: small-rule\nscope: global\nalways: true\n---\n\nUse trash.\n",
        );
        ingest(&config, &writer).unwrap();

        let report = run(&writer, &config, options()).unwrap();

        assert!(!report.failed(), "{:?}", report.findings);
    }

    #[test]
    fn a_run_with_no_findings_writes_no_report_and_keeps_an_earlier_one() {
        let (writer, config, vault, _dir) = tree();
        let report_file = vault.join("inbox/lint-2026-10-29.md");

        let report = run(&writer, &config, options()).unwrap();
        assert!(report.findings.is_empty(), "{:?}", report.findings);
        assert_eq!(report.path, None);
        assert!(!report_file.exists(), "wrote an empty report");
        let (jobs, _) = writer.jobs().snapshot(0);
        assert!(jobs["lint"].last_ok.is_some(), "the run left no record");

        // Not UTF-8, so a run that reads the old report fails
        let earlier = b"# Lint 2026-10-29\n\n- `a.md`: caf\xe9\n";
        fs::create_dir_all(vault.join("inbox")).unwrap();
        fs::write(&report_file, earlier).unwrap();
        let report = run(&writer, &config, options()).unwrap();
        assert_eq!(report.path, None);
        assert_eq!(fs::read(&report_file).unwrap(), earlier);
    }
}
