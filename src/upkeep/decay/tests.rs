use std::os::unix::fs::PermissionsExt;
use std::sync::mpsc;
use std::{fs, io, thread};

use rusqlite::OptionalExtension;

use super::apply::rewrite_note;
use super::refs::{Search, Stop, present_text, reap, rg_present, walk_present};
use super::*;
use crate::clock::today;
use crate::config::{Scope, ScopeRule};
use crate::read::search::{get_with, search_with};
use crate::store::acl::Access;
use crate::store::filters::Filters;
use crate::testing::{BLOCKED, NO_WAIT};
use crate::text::redact::github_token;
use crate::upkeep::ingest::ingest;
use crate::vault::write::Remember;
use crate::{clock, config, store::sqlite, vault::write};

fn blank_signals(today: i64, last_used: i64) -> Signals {
    Signals {
        today,
        last_used,
        recent_use: false,
        linked: false,
        broken: Vec::new(),
    }
}

fn sample(doc_type: &str, status: &str, updated_age: i64) -> Fact {
    let today = 20_000;
    Fact {
        id: "index:1".into(),
        db: Db::Index,
        doc_id: 1,
        path: "vault/global/note.md".into(),
        rev: 1,
        doc_type: doc_type.into(),
        project: None,
        status: status.into(),
        created: Some(today - updated_age),
        updated: Some(today - updated_age),
        always: false,
        pinned: false,
        expires: None,
        stale_since: None,
        status_at: None,
        file: Some(PathBuf::from("note.md")),
        raw: String::new(),
        text: String::new(),
        private: false,
    }
}

#[test]
fn score_follows_the_half_life_and_the_boosts() {
    let today = 20_000;
    let fresh = blank_signals(today, today);
    let score = note_score(14, 0, &fresh);
    assert!((score - 1.0).abs() < 1e-9, "{score}");

    let mut used = fresh.clone();
    used.recent_use = true;
    let score = note_score(14, 0, &used);
    assert!((score - (1.0 + USE_BOOST)).abs() < 1e-9, "{score}");

    let mut linked = fresh.clone();
    linked.linked = true;
    let score = note_score(14, 40, &linked);
    assert!(score >= STALE_SCORE, "{score}");

    let cold = note_score(14, 40, &fresh);
    assert!(cold < STALE_SCORE, "{cold}");

    let mut fact = sample("handoff", "active", 40);
    let signals = blank_signals(20_000, 20_000 - 40);
    let next = decide(&fact, &signals, &[]).unwrap();
    assert_eq!(next.to, "stale");
    assert!(next.reason.contains("below 0.3"), "{}", next.reason);

    fact.pinned = true;
    assert!(decide(&fact, &signals, &[]).is_none());
    fact.pinned = false;
    fact.always = true;
    assert!(decide(&fact, &signals, &[]).is_none());

    let feedback = sample("feedback", "active", 4000);
    assert!(decide(&feedback, &blank_signals(20_000, 20_000 - 4000), &[]).is_none());

    // A folder is exempt only when `[decay] exempt_folders` lists it
    let exempt = ["journal".to_string(), "learnings".to_string()];
    let mut journal = sample("doc", "active", 4000);
    journal.path = "vault/personal/journal/day.md".into();
    assert!(decide(&journal, &blank_signals(20_000, 20_000 - 4000), &exempt).is_none());
    assert!(decide(&journal, &blank_signals(20_000, 20_000 - 4000), &[]).is_some());

    let mut learning = sample("learning", "active", 4000);
    learning.path = "vault/global/learnings/tools/README.md".into();
    assert!(decide(&learning, &blank_signals(20_000, 20_000 - 4000), &exempt).is_none());

    let mut expired = sample("reference", "active", 0);
    expired.expires = Some(20_000 - 1);
    let next = decide(&expired, &blank_signals(20_000, 20_000), &[]).unwrap();
    assert_eq!(next.to, "archived");
    assert!(next.reason.contains("expired on"), "{}", next.reason);
    expired.pinned = true;
    assert!(decide(&expired, &blank_signals(20_000, 20_000), &[]).is_none());

    let mut stale = sample("handoff", "stale", 200);
    stale.stale_since = Some(20_000 - 90);
    let next = decide(&stale, &blank_signals(20_000, 20_000 - 200), &[]).unwrap();
    assert_eq!(next.to, "archived");
    assert!(next.reason.contains("with no use"), "{}", next.reason);

    stale.stale_since = Some(20_000 - 89);
    assert!(decide(&stale, &blank_signals(20_000, 20_000 - 200), &[]).is_none());

    stale.stale_since = Some(20_000 - 100);
    let used = blank_signals(20_000, 20_000 - 95);
    assert!(
        decide(&stale, &used, &[]).is_none(),
        "a use after stale_since holds the note"
    );

    let mut warm = sample("doc", "stale", 200);
    warm.stale_since = Some(20_000 - 90);
    let next = decide(&warm, &blank_signals(20_000, 20_000 - 200), &[]).unwrap();
    assert_eq!(next.to, "active");
    assert!(next.reason.contains("recovered"), "{}", next.reason);

    let mut archived = sample("doc", "archived", 90);
    let next = decide(&archived, &blank_signals(20_000, 20_000), &[]).unwrap();
    assert_eq!(next.to, "pruned");
    archived.status_at = Some(20_000);
    assert!(decide(&archived, &blank_signals(20_000, 20_000), &[]).is_none());

    let mut broken = sample("doc", "active", 0);
    let mut signals = blank_signals(20_000, 20_000);
    signals.broken = vec!["src/missing.rs".into()];
    let next = decide(&broken, &signals, &[]).unwrap();
    assert_eq!(next.to, "stale");
    assert!(next.reason.contains("src/missing.rs"), "{}", next.reason);
    broken.file = None;
    assert!(decide(&broken, &signals, &[]).is_none());
}

#[test]
fn rewrite_keeps_the_body_and_the_content_date() {
    let raw = "---\nname: n\nstatus: active\nupdated: 2020-01-01\n---\n\nBody stays.\n";
    let stale = rewrite_note(raw, "stale", "2026-10-29");
    assert!(stale.contains("status: stale"), "{stale}");
    assert!(stale.contains("stale_since: 2026-10-29"), "{stale}");
    assert!(stale.contains("updated: 2020-01-01"), "{stale}");
    assert!(stale.contains("Body stays."), "{stale}");
    let archived = rewrite_note(&stale, "archived", "2026-10-29");
    assert!(archived.contains("status: archived"), "{archived}");
    assert!(archived.contains("status_at: 2026-10-29"), "{archived}");
    assert!(!archived.contains("stale_since"), "{archived}");
    assert!(archived.contains("updated: 2020-01-01"), "{archived}");
    let back = rewrite_note(&archived, "active", "2026-10-30");
    assert!(back.contains("status: active"), "{back}");
    assert!(!back.contains("status_at"), "{back}");
    assert!(!back.contains("stale_since"), "{back}");
    assert!(back.contains("Body stays."), "{back}");
}

struct Tree {
    writer: Writer,
    config: Config,
    vault: PathBuf,
    notes: PathBuf,
    repos: PathBuf,
    _dir: tempfile::TempDir,
}

impl Tree {
    fn new() -> Self {
        Self::with(Vec::new())
    }

    /// With scope rules on the vault source
    fn with(rules: Vec<ScopeRule>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("vault");
        let notes = dir.path().join("webapp").join("md");
        let data = dir.path().join("data");
        let repos = dir.path().join("repos");
        fs::create_dir_all(&vault).unwrap();
        fs::create_dir_all(&notes).unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(repos.join("shop").join("src")).unwrap();
        fs::write(
            repos.join("shop").join("src").join("lib.rs"),
            "fn kept() {\n    // --dry-run\n}\n",
        )
        .unwrap();
        let mut config = config::parse(&format!(
            r#"
                vault = "{vault}"
                data_dir = "{data}"
                repos = "{repos}"
                [[sources]]
                name = "vault"
                path = "{vault}"
                glob = "**/*.md"
                scope = "global"
                read_only = false
                [[sources]]
                name = "notes"
                path = "{notes}"
                glob = "**/*.md"
                scope = "personal"
                read_only = true
                "#,
            vault = vault.display(),
            notes = notes.display(),
            data = data.display(),
            repos = repos.display(),
        ))
        .unwrap();
        config.sources[0].scope_rules = rules;
        let writer = Writer::spawn_configured(&config, None, None, None).unwrap();
        Self {
            writer,
            config,
            vault,
            notes,
            repos,
            _dir: dir,
        }
    }
}

fn write_note(dir: &Path, rel: &str, text: &str) {
    let path = dir.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn note(
    name: &str,
    doc_type: &str,
    status: &str,
    updated: &str,
    extra: &str,
    body: &str,
) -> String {
    format!(
        "---\nname: {name}\ntype: {doc_type}\nscope: global\nstatus: {status}\nupdated: {updated}\n{extra}---\n\n{body}\n"
    )
}

fn run_decay(tree: &Tree, run_as: Run, today: i64) -> Report {
    run_decay_with(tree, run_as, today, None)
}

fn run_decay_with(
    tree: &Tree,
    run_as: Run,
    today: i64,
    scan: Option<(OsString, Duration)>,
) -> Report {
    run(
        &tree.writer,
        &tree.config,
        &Options {
            dry_run: run_as == Run::DryRun,
            today,
            repos: Some(tree.repos.clone()),
            scan,
        },
    )
    .unwrap()
}

fn find<'a>(report: &'a Report, suffix: &str) -> &'a Move {
    report
        .moves
        .iter()
        .find(|next| next.path.ends_with(suffix))
        .unwrap_or_else(|| panic!("no move for {suffix} in {report:?}"))
}

fn absent(report: &Report, suffix: &str) {
    assert!(
        report.moves.iter().all(|next| !next.path.ends_with(suffix)),
        "{suffix} moved in {report:?}"
    );
}

fn doc_status(config: &Config, suffix: &str) -> String {
    for path in [config.index_db(), config.personal_db()] {
        let conn = sqlite::open_reader(&path).unwrap();
        let status: Option<String> = conn
            .query_row(
                "SELECT status FROM docs WHERE path LIKE '%' || ?1",
                [suffix],
                |row| row.get(0),
            )
            .optional()
            .unwrap();
        if let Some(status) = status {
            return status;
        }
    }
    panic!("no doc {suffix}");
}

#[test]
fn dry_run_lists_each_move_and_changes_nothing() {
    let tree = Tree::new();
    let today = today();
    let old = format_day(today - 40);
    let older = format_day(today - 200);
    let stale_since = format_day(today - 100);
    let expired = format_day(today - 1);
    write_note(
        &tree.vault,
        "global/cold.md",
        &note("cold", "handoff", "active", &old, "", "Cold handoff."),
    );
    write_note(
        &tree.vault,
        "global/warm.md",
        &note("warm", "handoff", "active", &old, "", "Warm handoff."),
    );
    write_note(
        &tree.vault,
        "global/keeper.md",
        &note("keeper", "doc", "active", &old, "", "See [[warm]]."),
    );
    write_note(
        &tree.vault,
        "global/opened.md",
        &note("opened", "handoff", "active", &old, "", "Opened handoff."),
    );
    write_note(
        &tree.vault,
        "global/pinned.md",
        &note(
            "pinned",
            "handoff",
            "active",
            &older,
            "pinned: true\n",
            "Pinned.",
        ),
    );
    write_note(
        &tree.vault,
        "global/rule.md",
        &note(
            "rule",
            "handoff",
            "active",
            &older,
            "always: true\n",
            "Always.",
        ),
    );
    write_note(
        &tree.vault,
        "global/feedback.md",
        &note("feedback", "feedback", "active", &older, "", "A rule."),
    );
    write_note(
        &tree.vault,
        "personal/day.md",
        &format!(
            "---\nname: day\ntype: journal\nscope: personal\nstatus: active\nupdated: {older}\n---\n\nA journal day.\n"
        ),
    );
    write_note(
        &tree.vault,
        "global/expired.md",
        &note(
            "expired",
            "reference",
            "active",
            &format_day(today),
            &format!("expires: {expired}\n"),
            "The API is down.",
        ),
    );
    write_note(
        &tree.vault,
        "global/old-stale.md",
        &note(
            "old-stale",
            "handoff",
            "stale",
            &older,
            &format!("stale_since: {stale_since}\n"),
            "Left stale.",
        ),
    );
    write_note(
        &tree.vault,
        "global/old-archive.md",
        &note(
            "old-archive",
            "doc",
            "archived",
            &older,
            "",
            "Already archived.",
        ),
    );
    write_note(
        &tree.vault,
        "global/old-super.md",
        &note(
            "old-super",
            "doc",
            "superseded",
            &older,
            "",
            "Already superseded.",
        ),
    );
    write_note(
        &tree.vault,
        "projects/shop/memory/broken.md",
        &format!(
            "---\nname: broken\ntype: doc\nscope: project\nproject: shop\nstatus: active\nupdated: {}\n---\n\nSee `src/missing.rs` and `src/lib.rs` and `--dry-run`.\n",
            format_day(today)
        ),
    );
    write_note(
        &tree.notes,
        "old.md",
        &note("external", "handoff", "active", &older, "", "External."),
    );
    ingest(&tree.config, &tree.writer).unwrap();
    let opened = doc_id(&tree.config, "global/opened.md");
    get_with(&tree.config, &tree.writer, &opened, &Access::all()).unwrap();

    let before = snapshot(&tree.vault);
    let before_status = statuses(&tree.config);
    let report = run_decay(&tree, Run::DryRun, today);

    assert_eq!(snapshot(&tree.vault), before);
    assert_eq!(statuses(&tree.config), before_status);
    let report_file = fs::read_to_string(report.path.as_ref().unwrap()).unwrap();
    assert!(
        report_file.contains("Dry run. No note was changed."),
        "{report_file}"
    );

    let cold = find(&report, "global/cold.md");
    assert_eq!(cold.from, "active");
    assert_eq!(cold.to, "stale");
    assert!(cold.reason.contains("below 0.3"), "{}", cold.reason);
    assert!(report_file.contains(&cold.reason), "{report_file}");
    assert!(report_file.contains(&cold.id), "{report_file}");

    absent(&report, "global/warm.md");
    absent(&report, "global/keeper.md");
    absent(&report, "global/opened.md");
    absent(&report, "global/pinned.md");
    absent(&report, "global/rule.md");
    absent(&report, "global/feedback.md");
    absent(&report, "personal/day.md");
    absent(&report, "notes/old.md");

    let expired_move = find(&report, "global/expired.md");
    assert_eq!(expired_move.to, "archived");
    assert!(
        expired_move.reason.contains("expired on"),
        "{}",
        expired_move.reason
    );

    let stale = find(&report, "global/old-stale.md");
    assert_eq!(stale.from, "stale");
    assert_eq!(stale.to, "archived");
    assert!(stale.reason.contains("with no use"), "{}", stale.reason);

    let archived = find(&report, "global/old-archive.md");
    assert_eq!(archived.to, "pruned");
    assert!(
        archived.reason.contains("archived for"),
        "{}",
        archived.reason
    );

    let superseded = find(&report, "global/old-super.md");
    assert_eq!(superseded.to, "pruned");
    assert!(
        superseded.reason.contains("superseded for"),
        "{}",
        superseded.reason
    );

    let broken = find(&report, "projects/shop/memory/broken.md");
    assert_eq!(broken.to, "stale");
    assert_eq!(broken.reason, "broken reference: src/missing.rs");
}

/// Production hit this at 03:00: an `rg` on a stalled mount held the writer and every write
#[test]
fn a_stuck_repo_search_never_holds_the_writer_and_ends_at_its_deadline() {
    let tree = Tree::new();
    let today = today();
    write_note(
        &tree.vault,
        "global/cold.md",
        &note(
            "cold",
            "handoff",
            "active",
            &format_day(today - 40),
            "",
            "Cold handoff.",
        ),
    );
    write_note(
        &tree.vault,
        "projects/shop/memory/symbol.md",
        &format!(
            "---\nname: symbol\ntype: doc\nscope: project\nproject: shop\nstatus: active\nupdated: {}\n---\n\nSee `gone_symbol_name`.\n",
            format_day(today)
        ),
    );
    ingest(&tree.config, &tree.writer).unwrap();
    let rg = tree.repos.join("stuck-rg");
    fs::write(&rg, "#!/bin/sh\nexec sleep 60\n").unwrap();
    fs::set_permissions(&rg, fs::Permissions::from_mode(0o755)).unwrap();
    // Past `NO_WAIT`, so a writer held for the whole search fails the bound below
    let budget = NO_WAIT * 2;

    let (done_tx, done_rx) = mpsc::channel();
    let (writer, config, repos) = (tree.writer.clone(), tree.config.clone(), tree.repos.clone());
    let started = Instant::now();
    thread::spawn(move || {
        let options = Options {
            dry_run: false,
            today,
            repos: Some(repos),
            scan: Some((rg.into_os_string(), budget)),
        };
        let _ = done_tx.send((run(&writer, &config, &options), started.elapsed()));
    });
    thread::sleep(Duration::from_millis(500));

    let wrote = Instant::now();
    let req = Remember {
        name: "beside-decay".into(),
        title: None,
        body: "Written while decay searches the repos.".into(),
        doc_type: None,
        scope: "global".into(),
        project: None,
        topic: None,
        agent: "test".into(),
        session: "s".into(),
        idempotency_key: "beside-decay".into(),
        propose_always: false,
        always: false,
    };
    write::remember(&tree.writer, &Access::all(), req).unwrap();
    let waited = wrote.elapsed();
    assert!(waited < NO_WAIT, "the write waited {waited:?}");

    let (report, took) = done_rx
        .recv_timeout(Duration::from_secs(40))
        .expect("decay never ended");
    let report = report.unwrap();
    assert!(took >= budget && took < budget + NO_WAIT, "{took:?}");
    // A search that never finished calls nothing broken, and the other moves still apply
    absent(&report, "symbol.md");
    assert_eq!(find(&report, "global/cold.md").to, "stale");
    assert_eq!(doc_status(&tree.config, "global/cold.md"), "stale");
}

fn eio_on_mount(path: &Path) -> io::Result<fs::Metadata> {
    if path.ends_with("src/on-mount.rs") {
        return Err(io::Error::from_raw_os_error(5));
    }

    fs::metadata(path)
}

fn hung_mount(path: &Path) -> io::Result<fs::Metadata> {
    if path.ends_with("src/on-mount.rs") {
        thread::sleep(BLOCKED);
    }

    fs::metadata(path)
}

fn test_scan(budget: Duration, stat: fn(&Path) -> io::Result<fs::Metadata>) -> Scan {
    Scan {
        program: "rg".into(),
        deadline: Instant::now() + budget,
        stop: Arc::new(AtomicBool::new(false)),
        stat,
        reap,
        list: |path| fs::read_dir(path),
        unjudged: Mutex::new(Vec::new()),
    }
}

/// A soft mount answers EIO and a hard one never answers, and neither is a missing file
#[test]
fn a_path_on_a_failing_mount_never_marks_a_note_stale() {
    let tree = Tree::new();
    let today = today();
    write_note(
        &tree.vault,
        "projects/shop/memory/mounted.md",
        &format!(
            "---\nname: mounted\ntype: doc\nscope: project\nproject: shop\nstatus: active\nupdated: {}\n---\n\nSee `src/on-mount.rs` and `src/missing.rs`.\n",
            format_day(today)
        ),
    );
    ingest(&tree.config, &tree.writer).unwrap();
    let options = Options {
        dry_run: true,
        today,
        repos: Some(tree.repos.clone()),
        scan: None,
    };
    let readers = Readers::open(&tree.config).unwrap();

    let planned = plan(
        &readers.cx(&tree.config),
        &options,
        &test_scan(Duration::from_secs(60), eio_on_mount),
    )
    .unwrap();
    assert!(
        planned
            .iter()
            .all(|(fact, _)| !fact.path.ends_with("mounted.md")),
        "mounted.md moved"
    );

    let budget = Duration::from_secs(1);
    let started = Instant::now();
    let planned = plan(
        &readers.cx(&tree.config),
        &options,
        &test_scan(budget, hung_mount),
    )
    .unwrap();
    let took = started.elapsed();
    assert!(took < budget + NO_WAIT, "{took:?}");
    assert!(
        planned
            .iter()
            .all(|(fact, _)| !fact.path.ends_with("mounted.md")),
        "mounted.md moved"
    );

    let planned = plan(
        &readers.cx(&tree.config),
        &options,
        &test_scan(Duration::from_secs(60), |path| fs::metadata(path)),
    )
    .unwrap();
    let (_, next) = planned
        .iter()
        .find(|(fact, _)| fact.path.ends_with("mounted.md"))
        .expect("a missing file on a healthy mount is a broken reference");
    assert_eq!(next.to, "stale");
}

/// A `rg` in uninterruptible wait on a stalled mount outlives SIGKILL, which this reap stands for
#[test]
fn a_repo_search_that_outlives_its_kill_still_returns() {
    let tree = Tree::new();
    let rg = tree.repos.join("stuck-rg");
    fs::write(&rg, "#!/bin/sh\nexec sleep 60\n").unwrap();
    fs::set_permissions(&rg, fs::Permissions::from_mode(0o755)).unwrap();
    let mut scan = test_scan(Duration::from_millis(500), |path| fs::metadata(path));
    scan.program = rg.into();
    scan.reap = |child| {
        thread::sleep(BLOCKED);
        reap(child);
    };

    let started = Instant::now();
    let search = rg_present(&tree.repos.join("shop"), &["gone_symbol".into()], &scan);
    let took = started.elapsed();
    assert!(matches!(search, Search::Late));
    assert!(took < NO_WAIT, "{took:?}");
}

/// rg exits 2 on an unreadable file, and that never counts as the symbol being gone
#[test]
fn an_rg_that_exits_2_judges_nothing() {
    let tree = Tree::new();
    let rg = tree.repos.join("failing-rg");
    fs::write(&rg, "#!/bin/sh\nexit 2\n").unwrap();
    fs::set_permissions(&rg, fs::Permissions::from_mode(0o755)).unwrap();
    let mut scan = test_scan(Duration::from_secs(60), |path| fs::metadata(path));
    scan.program = rg.into();

    let needles = ["gone_symbol".to_string()];
    let repo = tree.repos.join("shop");
    assert!(matches!(
        rg_present(&repo, &needles, &scan),
        Search::Unreadable
    ));
    assert!(matches!(
        present_text(&repo, &needles, &scan),
        Err(Stop::Unreadable)
    ));
}

/// A directory that blocks on read ends the walk at the deadline, with nothing judged
#[test]
fn a_walk_on_a_blocking_directory_ends_at_its_deadline() {
    let tree = Tree::new();
    let repo = tree.repos.join("shop");
    fs::create_dir_all(&repo).unwrap();
    let mut scan = test_scan(Duration::from_millis(500), |path| fs::metadata(path));
    scan.list = |path| {
        thread::sleep(BLOCKED);
        fs::read_dir(path)
    };

    let started = Instant::now();
    let found = walk_present(&repo, &["gone_symbol".into()], &scan);
    let took = started.elapsed();
    assert!(matches!(found, Err(Stop::Late)), "{found:?}");
    assert!(took < NO_WAIT, "{took:?}");
}

/// Mode 000 only stops a non root user, so the tests below skip when the file stays readable
fn unreadable_file(path: &Path) -> bool {
    fs::write(path, "x").unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read(path).is_ok() {
        fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
        return false;
    }

    true
}

#[test]
fn a_walk_judges_nothing_after_an_unreadable_file() {
    let tree = Tree::new();
    let repo = tree.repos.join("shop");
    fs::create_dir_all(&repo).unwrap();
    fs::write(repo.join("ok.rs"), "fn here_symbol() {}\n").unwrap();
    let bad = repo.join("bad.rs");
    if !unreadable_file(&bad) {
        return;
    }
    let scan = test_scan(Duration::from_secs(60), |path| fs::metadata(path));

    assert!(matches!(
        walk_present(&repo, &["here_symbol".into()], &scan),
        Err(Stop::Unreadable)
    ));
    let mut no_rg = test_scan(Duration::from_secs(60), |path| fs::metadata(path));
    no_rg.program = "no-such-rg-for-this-test".into();
    assert!(matches!(
        present_text(&repo, &["here_symbol".into()], &no_rg),
        Err(Stop::Unreadable)
    ));
    fs::set_permissions(&bad, PermissionsExt::from_mode(0o644)).unwrap();
    let readable = walk_present(&repo, &["here_symbol".into()], &scan).unwrap();
    assert!(readable.contains("here_symbol"));
}

fn unreadable_repo_tree(tree: &Tree, today: i64) -> PathBuf {
    let repo = tree.repos.join("shop");
    fs::create_dir_all(&repo).unwrap();
    write_note(
        &tree.vault,
        "projects/shop/memory/symbol.md",
        &format!(
            "---\nname: symbol\ntype: doc\nscope: project\nproject: shop\nstatus: active\nupdated: {}\n---\n\nSee `gone_symbol_name`.\n",
            format_day(today)
        ),
    );
    ingest(&tree.config, &tree.writer).unwrap();
    repo
}

fn assert_named_everywhere(tree: &Tree, report: &Report) {
    absent(report, "symbol.md");
    assert_eq!(report.unjudged, ["shop: could not read a file"]);
    let (jobs, degraded) = tree.writer.jobs().snapshot(clock::now_secs());
    assert_eq!(
        jobs["decay"].unjudged,
        ["shop: could not read a file"],
        "{jobs:?}"
    );
    assert!(degraded, "/health stays ok while decay judges nothing");
}

/// A real unreadable file makes rg exit 2, the notes stay active, and the cause is named
#[test]
fn a_repo_with_an_unreadable_file_keeps_its_notes_active_and_is_named() {
    let tree = Tree::new();
    let today = today();
    let repo = tree.repos.join("shop");
    fs::create_dir_all(&repo).unwrap();
    if !unreadable_file(&repo.join("bad.rs")) {
        return;
    }
    unreadable_repo_tree(&tree, today);
    // Stands for rg, which exits 2 when it cannot read a file in the repo
    let rg = tree.repos.join("unreadable-rg");
    fs::write(
        &rg,
        "#!/bin/sh\nfor last; do :; done\nfor f in \"$last\"/*; do [ -r \"$f\" ] || exit 2; done\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(&rg, fs::Permissions::from_mode(0o755)).unwrap();
    let scan = Some((rg.into_os_string(), Duration::from_secs(60)));

    let report = run_decay_with(&tree, Run::DryRun, today, scan);
    fs::set_permissions(repo.join("bad.rs"), fs::Permissions::from_mode(0o644)).unwrap();
    assert_named_everywhere(&tree, &report);
}

/// With no rg on the host the walk reads the file, and its failure is not a timeout
#[test]
fn a_repo_with_an_unreadable_file_and_no_rg_is_named_not_late() {
    let tree = Tree::new();
    let today = today();
    let repo = tree.repos.join("shop");
    fs::create_dir_all(&repo).unwrap();
    if !unreadable_file(&repo.join("bad.rs")) {
        return;
    }
    unreadable_repo_tree(&tree, today);
    let scan = Some(("no-such-rg-for-this-test".into(), Duration::from_secs(60)));

    let report = run_decay_with(&tree, Run::DryRun, today, scan);
    fs::set_permissions(repo.join("bad.rs"), fs::Permissions::from_mode(0o644)).unwrap();
    assert_named_everywhere(&tree, &report);
}

/// A pass that judges every repo clears what an earlier pass left in `/health`
#[test]
fn a_readable_repo_clears_the_unjudged_state() {
    let tree = Tree::new();
    let today = today();
    unreadable_repo_tree(&tree, today);
    tree.writer
        .jobs()
        .set_unjudged("decay", &["shop: could not read a file".to_string()]);

    let report = run_decay(&tree, Run::DryRun, today);
    assert!(report.unjudged.is_empty(), "{report:?}");
    let (jobs, _) = tree.writer.jobs().snapshot(clock::now_secs());
    assert!(jobs["decay"].unjudged.is_empty(), "{jobs:?}");
}

#[test]
fn restore_undoes_an_archive() {
    let tree = Tree::new();
    let today = today();
    let older = format_day(today - 200);
    let stale_since = format_day(today - 100);
    write_note(
        &tree.vault,
        "global/old-stale.md",
        &note(
            "old-stale",
            "handoff",
            "stale",
            &older,
            &format!("stale_since: {stale_since}\n"),
            "Bring this sentence back.",
        ),
    );
    ingest(&tree.config, &tree.writer).unwrap();
    let id = doc_id(&tree.config, "global/old-stale.md");
    let report = run_decay(&tree, Run::Apply, today);
    let archived = find(&report, "global/old-stale.md");
    assert_eq!(archived.to, "archived");
    let file = tree.vault.join("global/old-stale.md");
    let text = fs::read_to_string(&file).unwrap();
    assert!(text.contains("status: archived"), "{text}");
    assert!(text.contains("Bring this sentence back."), "{text}");
    assert_eq!(doc_status(&tree.config, "global/old-stale.md"), "archived");

    let again = run_decay(&tree, Run::DryRun, today);
    absent(&again, "global/old-stale.md");

    let written = restore(&tree.writer, &id).unwrap();
    assert_eq!(written.id, id);
    assert_eq!(written.status, "active");
    let text = fs::read_to_string(&file).unwrap();
    assert!(text.contains("status: active"), "{text}");
    assert!(text.contains("Bring this sentence back."), "{text}");
    assert!(!text.contains("status_at"), "{text}");
    assert_eq!(doc_status(&tree.config, "global/old-stale.md"), "active");
}

#[test]
fn restore_reads_a_pruned_file_from_git() {
    let tree = Tree::new();
    let today = today();
    let older = format_day(today - 100);
    write_note(
        &tree.vault,
        "global/pruned.md",
        &note(
            "pruned",
            "doc",
            "archived",
            &older,
            "",
            "The purpleanchor sentence.",
        ),
    );
    ingest(&tree.config, &tree.writer).unwrap();
    let id = doc_id(&tree.config, "global/pruned.md");
    tree.writer.flush_git().unwrap();
    let report = run_decay(&tree, Run::Apply, today);
    assert_eq!(find(&report, "global/pruned.md").to, "pruned");
    assert!(!tree.vault.join("global/pruned.md").exists());
    tree.writer.flush_git().unwrap();

    let written = restore(&tree.writer, &id).unwrap();
    assert_eq!(written.status, "active");
    let text = fs::read_to_string(tree.vault.join("global/pruned.md")).unwrap();
    assert!(text.contains("status: active"), "{text}");
    assert!(text.contains("The purpleanchor sentence."), "{text}");
    let hits = search_with(
        &tree.config,
        &tree.writer,
        "purpleanchor",
        &Filters::default(),
        &Access::all(),
    )
    .unwrap();
    assert!(
        hits.hits
            .iter()
            .any(|hit| hit.path.ends_with("global/pruned.md")),
        "{:?}",
        hits.hits
    );
}

#[test]
fn a_note_git_restores_gets_the_scope_an_ingest_gives_it() {
    let tree = Tree::with(vec![ScopeRule {
        glob: "diary/**".into(),
        scope: Scope::Personal,
    }]);
    let today = today();
    let day = format_day(today - 100);
    let row = |path: &str| -> Vec<(String, Option<String>, bool)> {
        [tree.config.index_db(), tree.config.personal_db()]
            .iter()
            .filter_map(|db| {
                sqlite::open_reader(db)
                    .unwrap()
                    .query_row(
                        "SELECT scope, project, always FROM docs WHERE path LIKE '%' || ?1",
                        [path],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .optional()
                    .unwrap()
            })
            .collect()
    };
    // In the order of their paths, since SQLite gives a freed row id to the next note
    let notes = [
        ("diary/day.md", "", "personal"),
        ("global/case.md", "scope: Finance\n", "finance"),
        ("global/typo.md", "scope: Privat\n", "personal"),
        ("global/none.md", "", "global"),
    ];
    for (rel, front, _) in &notes {
        let text = format!("---\n{front}status: archived\nupdated: {day}\n---\n\nword\n");
        write_note(&tree.vault, rel, &text);
    }
    ingest(&tree.config, &tree.writer).unwrap();
    let before: Vec<_> = notes.iter().map(|(rel, ..)| row(rel)).collect();
    let ids = notes.map(|(rel, ..)| doc_id(&tree.config, rel));
    tree.writer.flush_git().unwrap();
    assert_eq!(run_decay(&tree, Run::Apply, today).moves.len(), 4);
    for (at, (rel, _, scope)) in notes.iter().enumerate() {
        let written = restore(&tree.writer, &ids[at]).unwrap();
        assert_eq!(&written.scope, scope, "{rel}");
        assert_eq!(row(rel), before[at], "{rel}");
    }
}

#[test]
fn the_report_names_only_notes_that_are_not_private() {
    let tree = Tree::new();
    let today = parse_day("2026-10-29").unwrap();
    let old = |scope: &str| {
        note("n", "doc", "archived", "2020-01-01", "", "Old.")
            .replace("scope: global", &format!("scope: {scope}"))
    };
    for (rel, scope) in [
        ("global/open.md", "global"),
        ("global/plum-late.md", "global"),
        ("personal/plum-day.md", "personal"),
        ("personal/plum-money.md", "Finance"),
    ] {
        write_note(&tree.vault, rel, &old(scope));
    }
    ingest(&tree.config, &tree.writer).unwrap();
    // The owner made this one private, and the index has not seen it, so an applied run leaves it
    write_note(&tree.vault, "global/plum-late.md", &old("personal"));

    for (run_as, hidden) in [(Run::DryRun, 3), (Run::Apply, 2)] {
        let report = run_decay(&tree, run_as, today);
        // The owner's own answer still names every note
        assert_eq!(report.moves.len(), hidden + 1, "{report:?}");
        find(&report, "personal/plum-money.md");
        let text = fs::read_to_string(report.path.unwrap()).unwrap();
        assert!(text.contains("vault/global/open.md"), "{text}");
        assert!(!text.contains("plum"), "{text}");
        assert!(text.contains(&format!("- {hidden} about notes")), "{text}");
    }
}

#[test]
fn a_hand_edit_the_index_has_not_seen_is_never_pruned_or_hidden() {
    let tree = Tree::new();
    let today = today();
    let day = format_day(today - 100);
    let archived = |body: &str| note("old", "doc", "archived", &day, "", body);
    let expired = |body: &str| note("rule", "doc", "active", &day, "expires: 2026-01-01\n", body);
    write_note(&tree.vault, "global/old.md", &archived("Old."));
    write_note(&tree.vault, "global/rule.md", &expired("Old."));
    ingest(&tree.config, &tree.writer).unwrap();
    let edits = [
        ("global/old.md", archived("The owner added kiwiword.")),
        ("global/rule.md", expired("The owner added kiwiword.")),
    ];
    for (rel, text) in &edits {
        write_note(&tree.vault, rel, text);
    }

    assert_eq!(run_decay(&tree, Run::Apply, today).moves, []);
    for (rel, text) in &edits {
        assert_eq!(&fs::read_to_string(tree.vault.join(rel)).unwrap(), text);
    }

    ingest(&tree.config, &tree.writer).unwrap();
    assert_eq!(run_decay(&tree, Run::Apply, today).moves.len(), 2);
}

#[test]
fn restore_indexes_a_hand_edit_and_never_replaces_another_note() {
    let tree = Tree::new();
    let today = today();
    let day = format_day(today - 100);
    let old = |body: &str| note("old", "doc", "archived", &day, "", body);
    write_note(&tree.vault, "global/old.md", &old("Old."));
    ingest(&tree.config, &tree.writer).unwrap();
    let id = doc_id(&tree.config, "global/old.md");
    write_note(
        &tree.vault,
        "global/old.md",
        &old("The owner added kiwiword."),
    );
    restore(&tree.writer, &id).unwrap();
    let found: i64 = sqlite::open_reader(&tree.config.index_db())
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM chunks WHERE instr(text, 'kiwiword') > 0",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(found, 1);

    write_note(&tree.vault, "global/old.md", &old("Old."));
    ingest(&tree.config, &tree.writer).unwrap();
    tree.writer.flush_git().unwrap();
    assert_eq!(run_decay(&tree, Run::Apply, today).moves.len(), 1);
    let fresh = "# A new note at the pruned path\n";
    write_note(&tree.vault, "global/old.md", fresh);
    let err = restore(&tree.writer, &id).unwrap_err();
    assert!(err.to_string().contains("another note"), "{err:#}");
    assert_eq!(
        fs::read_to_string(tree.vault.join("global/old.md")).unwrap(),
        fresh
    );
}

#[test]
fn a_secret_in_a_pruned_file_stays_out_of_the_index_when_git_restores_it() {
    let tree = Tree::new();
    let today = today();
    let day = format_day(today - 100);
    let secret = github_token();
    let body = format!("The purpleanchor key is {secret}.");
    write_note(
        &tree.vault,
        "global/pruned.md",
        &note("pruned", "doc", "archived", &day, "", &body),
    );
    ingest(&tree.config, &tree.writer).unwrap();
    let id = doc_id(&tree.config, "global/pruned.md");
    tree.writer.flush_git().unwrap();
    assert_eq!(run_decay(&tree, Run::Apply, today).moves.len(), 1);
    restore(&tree.writer, &id).unwrap();
    let (kept, leaked): (i64, i64) = sqlite::open_reader(&tree.config.index_db())
        .unwrap()
        .query_row(
            "SELECT SUM(instr(text, 'purpleanchor') > 0), SUM(instr(text, ?1) > 0) FROM chunks",
            [&secret],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((kept, leaked), (1, 0));
}

#[test]
fn restore_reads_git_for_a_deleted_note_the_index_still_holds() {
    let tree = Tree::new();
    let day = format_day(today());
    for scope in ["global", "personal"] {
        let rel = format!("global/{scope}.md");
        let text = note(scope, "doc", "active", &day, "", "Kept words.")
            .replace("scope: global", &format!("scope: {scope}"));
        write_note(&tree.vault, &rel, &text);
        ingest(&tree.config, &tree.writer).unwrap();
        let id = doc_id(&tree.config, &rel);
        assert_eq!(id.starts_with("personal:"), scope == "personal", "{id}");
        tree.writer.flush_git().unwrap();
        fs::remove_file(tree.vault.join(&rel)).unwrap();
        let written = restore(&tree.writer, &id).unwrap();
        assert_eq!((written.id, written.status.as_str()), (id, "active"));
        let back = fs::read_to_string(tree.vault.join(&rel)).unwrap();
        assert!(back.contains("Kept words."), "{back}");
    }
}

fn doc_id(config: &Config, suffix: &str) -> String {
    for (db, path) in [
        (Db::Index, config.index_db()),
        (Db::Personal, config.personal_db()),
    ] {
        let conn = sqlite::open_reader(&path).unwrap();
        let id: Option<i64> = conn
            .query_row(
                "SELECT id FROM docs WHERE path LIKE '%' || ?1",
                [suffix],
                |row| row.get(0),
            )
            .optional()
            .unwrap();
        if let Some(id) = id {
            return format!("{}:{id}", db.as_str());
        }
    }
    panic!("no doc {suffix}");
}

fn snapshot(vault: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![vault.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                if entry.file_name() != ".git" {
                    stack.push(path);
                }
                continue;
            }
            let rel = path
                .strip_prefix(vault)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if rel.starts_with("inbox/decay-") {
                continue;
            }
            out.push((rel, fs::read(&path).unwrap()));
        }
    }
    out.sort();
    out
}

fn statuses(config: &Config) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for path in [config.index_db(), config.personal_db()] {
        let conn = sqlite::open_reader(&path).unwrap();
        let mut stmt = conn
            .prepare("SELECT path, status FROM docs ORDER BY path")
            .unwrap();
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .unwrap();
        out.extend(rows.map(|row| row.unwrap()));
    }
    out.sort();
    out
}

#[test]
fn a_run_with_no_moves_writes_no_report_and_keeps_an_earlier_one() {
    let tree = Tree::new();
    let today = parse_day("2026-10-29").unwrap();
    let report_file = tree.vault.join("inbox/decay-2026-10-29.md");
    let expired = note(
        "expired",
        "doc",
        "active",
        "2026-10-28",
        "expires: 2026-10-01\n",
        "Old.",
    );

    for run_as in [Run::DryRun, Run::Apply] {
        let report = run_decay(&tree, run_as, today);
        assert!(report.moves.is_empty(), "{report:?}");
        assert_eq!(report.path, None);
        assert!(!report_file.exists(), "{run_as:?} wrote an empty report");
    }
    let (jobs, _) = tree.writer.jobs().snapshot(0);
    assert!(jobs["decay"].last_ok.is_some(), "the run left no record");

    write_note(&tree.vault, "global/expired.md", &expired);
    ingest(&tree.config, &tree.writer).unwrap();
    let report = run_decay(&tree, Run::Apply, today);
    assert_eq!(report.moves.len(), 1, "{report:?}");
    let written = fs::read_to_string(report.path.unwrap()).unwrap();

    let report = run_decay(&tree, Run::Apply, today);
    assert_eq!((report.moves.len(), report.path), (0, None));
    assert_eq!(fs::read_to_string(&report_file).unwrap(), written);
}

#[test]
fn a_run_with_no_moves_leaves_the_dry_run_report_of_the_day() {
    let tree = Tree::new();
    let today = parse_day("2026-10-29").unwrap();
    let open = |extra: &str| note("rule", "doc", "active", "2026-10-28", extra, "Old.");
    write_note(
        &tree.vault,
        "global/rule.md",
        &open("expires: 2026-10-01\n"),
    );
    ingest(&tree.config, &tree.writer).unwrap();
    let report = run_decay(&tree, Run::DryRun, today);
    let path = report.path.unwrap();
    let written = fs::read_to_string(&path).unwrap();

    write_note(&tree.vault, "global/rule.md", &open(""));
    ingest(&tree.config, &tree.writer).unwrap();
    let report = run_decay(&tree, Run::Apply, today);

    assert_eq!((report.moves.len(), report.path), (0, None));
    assert_eq!(fs::read_to_string(&path).unwrap(), written);
}
