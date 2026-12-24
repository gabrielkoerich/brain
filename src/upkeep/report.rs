//! The dated reports decay, consolidate and lint leave in `inbox/`

use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Deserializer, Serializer};

use crate::store::jobs::Run;
use crate::text::fsio::atomic_write;

const DRY_RUN: &str = "Dry run. No note was changed.";
const APPLIED: &str = "Applied.";
const CLEARED: &str = "A later run on this date found nothing to report.";

/// The line under a report's heading that says whether the run changed notes
pub(crate) fn mode_line(run: Run) -> &'static str {
    match run {
        Run::DryRun => DRY_RUN,
        Run::Apply => APPLIED,
    }
}

/**
 * For a run with nothing to report. An earlier dry-run or lint report of the same date lists what
 * was open then, so it gets one line that says a later run found nothing. An applied report lists
 * what was done, which stays true, so it is left alone. No report is ever created here
 **/
pub(crate) fn mark_cleared(path: &Path) -> Result<()> {
    let mut text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err).with_context(|| format!("read {}", path.display())),
    };
    if text.lines().any(|line| line == APPLIED || line == CLEARED) {
        return Ok(());
    }

    text.truncate(text.trim_end().len());
    text.push_str("\n\n");
    text.push_str(CLEARED);
    text.push('\n');
    atomic_write(path, text.as_bytes())
}

/// No report goes out as an empty string, since a CLI from an older release requires a string
#[expect(clippy::ref_option, reason = "serde passes a reference to the field")]
pub(crate) fn serialize_path<S: Serializer>(
    path: &Option<String>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(path.as_deref().unwrap_or_default())
}

pub(crate) fn deserialize_path<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    let path = Option::<String>::deserialize(deserializer)?;
    Ok(path.filter(|path| !path.is_empty()))
}

#[cfg(test)]
mod tests {
    use serde::Serialize;
    use serde_json::json;

    use super::*;

    #[derive(Serialize, Deserialize)]
    struct Wire {
        #[serde(
            default,
            serialize_with = "serialize_path",
            deserialize_with = "deserialize_path"
        )]
        path: Option<String>,
    }

    #[test]
    fn a_missing_report_is_an_empty_string_an_older_cli_can_read() {
        let sent = |path| serde_json::to_value(Wire { path }).unwrap();
        assert_eq!(sent(None), json!({ "path": "" }));
        assert_eq!(sent(Some("a.md".into())), json!({ "path": "a.md" }));

        let read = |value| serde_json::from_value::<Wire>(value).unwrap().path;
        assert_eq!(read(json!({ "path": "" })), None);
        assert_eq!(read(json!({ "path": null })), None);
        assert_eq!(read(json!({})), None);
        // An older server always wrote its report
        assert_eq!(read(json!({ "path": "a.md" })), Some("a.md".into()));
    }

    #[test]
    fn only_a_report_of_open_work_is_marked_and_only_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("decay-2026-10-29.md");

        mark_cleared(&path).unwrap();
        assert!(!path.exists(), "a silent run made a report");

        let applied = format!("# Decay\n\n{APPLIED}\n\n- moved a\n");
        fs::write(&path, &applied).unwrap();
        mark_cleared(&path).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), applied);

        let dry_run = format!("# Decay\n\n{DRY_RUN}\n\n- would move a\n");
        fs::write(&path, &dry_run).unwrap();
        mark_cleared(&path).unwrap();
        mark_cleared(&path).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            format!("{dry_run}\n{CLEARED}\n")
        );
    }
}
