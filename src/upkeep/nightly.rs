//! Decay and consolidate once a day, run by the server through its writer

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::config::{Config, NightlyMode};
use crate::store::db::{Stopped, Writer};
use crate::upkeep::decay::Options;
use crate::{
    clock,
    upkeep::{consolidate, decay},
};

const POLL: Duration = Duration::from_secs(60);

/// The last day each job ran, so a restart after the hour does not run it twice
#[derive(Debug, Default, Serialize, Deserialize)]
struct Last {
    decay: Option<i64>,
    consolidate: Option<i64>,
    optimize: Option<i64>,
}

fn last_path(config: &Config) -> PathBuf {
    config.data_dir.join("nightly.json")
}

fn load(config: &Config) -> Last {
    fs::read(last_path(config))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn save(config: &Config, last: &Last) -> Result<()> {
    let path = last_path(config);
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_vec(last)?)
        .with_context(|| format!("write {}", tmp.display()))?;
    fs::rename(&tmp, &path).with_context(|| format!("replace {}", path.display()))
}

/// The day a job is due on: `hour` UTC has passed today and the job has not run today
fn due(last: Option<i64>, now_secs: u64, hour: u32) -> Option<i64> {
    let day = i64::try_from(now_secs / 86_400).unwrap_or(0);
    let past = now_secs % 86_400 >= u64::from(hour) * 3600;
    (past && last.is_none_or(|last| last < day)).then_some(day)
}

/**
 * Runs each job that is due at `now_secs`. A failed run counts as the day's run and logs its error,
 * since retrying every minute would only repeat it. A run the shutdown stopped does not count
 **/
pub fn run_due(config: &Config, writer: &Writer, now_secs: u64) -> Result<()> {
    let nightly = &config.nightly;
    let mut last = load(config);
    writer.check_open()?;
    if nightly.decay != NightlyMode::Off
        && let Some(day) = due(last.decay, now_secs, nightly.hour)
    {
        let options = Options {
            dry_run: nightly.decay == NightlyMode::DryRun,
            today: day,
            repos: None,
            scan: None,
        };
        match decay::run(writer, config, &options) {
            Ok(report) => eprintln!("nightly decay: {} moves", report.moves.len()),
            Err(err) if err.is::<Stopped>() => return Err(err),
            Err(err) => eprintln!("nightly decay: {err:#}"),
        }
        last.decay = Some(day);
        save(config, &last)?;
    }

    writer.check_open()?;
    if nightly.consolidate != NightlyMode::Off
        && let Some(day) = due(last.consolidate, now_secs, nightly.hour)
    {
        let options = consolidate::Options {
            dry_run: nightly.consolidate == NightlyMode::DryRun,
            today: day,
        };
        match consolidate::run(writer, config, options) {
            Ok(report) => eprintln!("nightly consolidate: {} changes", report.changes.len()),
            Err(err) if err.is::<Stopped>() => return Err(err),
            Err(err) => eprintln!("nightly consolidate: {err:#}"),
        }
        last.consolidate = Some(day);
        save(config, &last)?;
    }

    writer.check_open()?;
    if let Some(day) = due(last.optimize, now_secs, nightly.hour) {
        // The writer merges in short steps between commands, so a failure here is only a closed writer
        writer.optimize()?;
        last.optimize = Some(day);
        save(config, &last)?;
    }
    Ok(())
}

/**
 * Checks every minute until `stop` sends or its sender drops. Nothing runs while `indexing`, since
 * consolidate on a half-built index would read most notes as missing
 **/
pub fn spawn(
    config: Config,
    writer: Writer,
    indexing: Arc<AtomicBool>,
    stop: mpsc::Receiver<()>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        loop {
            if !indexing.load(Ordering::SeqCst)
                && let Err(err) = run_due(&config, &writer, clock::now_secs())
            {
                eprintln!("nightly: {err:#}");
            }
            match stop.recv_timeout(POLL) {
                Err(RecvTimeoutError::Timeout) => {}
                Ok(()) | Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;
    use crate::testing::NO_WAIT;
    use crate::{clock, config, upkeep::ingest};

    const DAY: u64 = 86_400;

    #[test]
    fn a_job_is_due_once_a_day_after_its_hour() {
        let day = 20_000;
        let at = |hour: u64| day * DAY + hour * 3600;
        assert_eq!(due(None, at(2), 3), None);
        assert_eq!(due(None, at(3), 3), Some(20_000));
        assert_eq!(due(Some(19_999), at(23), 3), Some(20_000));
        assert_eq!(due(Some(20_000), at(23), 3), None);
    }

    #[test]
    fn nothing_runs_on_a_half_built_index_or_after_shutdown_began() {
        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("vault");
        let data = dir.path().join("data");
        fs::create_dir_all(&vault).unwrap();
        let config = config::parse(&format!(
            "vault = \"{vault}\"\ndata_dir = \"{data}\"\n\n[[sources]]\nname = \"vault\"\npath = \"{vault}\"\nglob = \"**/*.md\"\nscope = \"global\"\nread_only = false\n\n[nightly]\nhour = 0\ndecay = \"dry-run\"\nconsolidate = \"dry-run\"\n",
            vault = vault.display(),
            data = data.display(),
        ))
        .unwrap();
        let writer = Writer::open(&config).unwrap();

        // The first ingest still runs, so the job due since midnight waits for it
        let indexing = Arc::new(AtomicBool::new(true));
        let (stop_tx, stop_rx) = mpsc::channel();
        let nightly = spawn(config.clone(), writer.clone(), indexing, stop_rx);
        thread::sleep(Duration::from_millis(500));
        drop(stop_tx);
        nightly.join().unwrap();
        assert!(
            !vault.join("inbox").exists(),
            "a job ran during the first ingest"
        );

        // A job the shutdown stops is due again after the restart
        writer.close();
        let err = run_due(&config, &writer, clock::now_secs()).unwrap_err();
        assert!(err.is::<Stopped>(), "{err:#}");
        let last = load(&config);
        assert_eq!((last.decay, last.consolidate), (None, None));
    }

    #[test]
    fn the_server_runs_decay_and_consolidate_once_per_day() {
        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("vault");
        let data = dir.path().join("data");
        fs::create_dir_all(vault.join("notes")).unwrap();
        fs::write(
            vault.join("notes/a.md"),
            "---\ntitle: A\nexpires: 2024-01-01\n---\n\nnightly note\n",
        )
        .unwrap();
        let config_path = dir.path().join("brain.toml");
        fs::write(
            &config_path,
            format!(
                "vault = \"{}\"\ndata_dir = \"{}\"\n\n[[sources]]\nname = \"vault\"\npath = \"{}\"\nglob = \"**/*.md\"\nscope = \"global\"\nread_only = false\n\n[nightly]\nhour = 3\ndecay = \"dry-run\"\nconsolidate = \"dry-run\"\n",
                vault.display(),
                data.display(),
                vault.display()
            ),
        )
        .unwrap();
        let config = config::load(&config_path).unwrap();
        let writer = Writer::open(&config).unwrap();
        ingest::ingest(&config, &writer).unwrap();
        let day = 20_000;
        let date = clock::format_day(day);
        let decay_report = vault.join("inbox").join(format!("decay-{date}.md"));

        run_due(&config, &writer, u64::try_from(day).unwrap() * DAY + 3600).unwrap();
        assert!(!decay_report.exists(), "ran before its hour");

        run_due(
            &config,
            &writer,
            u64::try_from(day).unwrap() * DAY + 4 * 3600,
        )
        .unwrap();
        assert!(decay_report.exists());
        // Consolidate found nothing, so only the job registry says it ran
        assert!(
            !vault
                .join("inbox")
                .join(format!("consolidate-{date}.md"))
                .exists(),
            "an empty report"
        );
        let (jobs, _) = writer.jobs().snapshot(0);
        assert!(jobs["consolidate"].last_ok.is_some(), "no record");
        let last = load(&config);
        assert_eq!((last.decay, last.consolidate), (Some(day), Some(day)));

        // The same day again runs nothing, so the report a second run would write stays away
        fs::remove_file(&decay_report).unwrap();
        run_due(
            &config,
            &writer,
            u64::try_from(day).unwrap() * DAY + 5 * 3600,
        )
        .unwrap();
        assert!(!decay_report.exists(), "ran twice in one day");
    }

    #[test]
    fn the_nightly_job_merges_every_table_into_one_segment() {
        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("vault");
        let data = dir.path().join("data");
        fs::create_dir_all(vault.join("notes")).unwrap();
        let config = config::parse(&format!(
            "vault = \"{vault}\"\ndata_dir = \"{data}\"\n\n[[sources]]\nname = \"vault\"\npath = \"{vault}\"\nglob = \"**/*.md\"\nscope = \"global\"\nread_only = false\n\n[nightly]\nhour = 3\ndecay = \"off\"\nconsolidate = \"off\"\n",
            vault = vault.display(),
            data = data.display(),
        ))
        .unwrap();
        let writer = Writer::open(&config).unwrap();
        for name in ["a", "b", "c"] {
            fs::write(
                vault.join(format!("notes/{name}.md")),
                format!("---\ntitle: {name}\n---\n\nnightly note {name}\n"),
            )
            .unwrap();
            ingest::ingest(&config, &writer).unwrap();
        }
        let conn = rusqlite::Connection::open(data.join("index.db")).unwrap();
        let segments = || -> i64 {
            conn.query_row(
                "SELECT count(DISTINCT segid) FROM chunks_fts_idx",
                [],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert!(segments() > 1, "the notes never made a second segment");

        let day = 20_000;
        run_due(
            &config,
            &writer,
            u64::try_from(day).unwrap() * DAY + 4 * 3600,
        )
        .unwrap();
        assert_eq!(load(&config).optimize, Some(day));
        let deadline = Instant::now() + NO_WAIT;
        while segments() > 1 {
            assert!(Instant::now() < deadline, "the nightly merge never ran");
            thread::sleep(Duration::from_millis(20));
        }
    }
}
