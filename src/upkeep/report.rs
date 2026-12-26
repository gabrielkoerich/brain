//! The dated reports decay, consolidate and lint leave in `inbox/`

use std::fmt::Write as _;

use anyhow::Result;
use serde::{Deserialize, Deserializer, Serializer};

use crate::config::Config;
use crate::store::index::{db_for, row_scope};
use crate::store::jobs::Run;
use crate::store::sqlite::Db;
use crate::text::fsio::atomic_write;

/// In the personal database, or private in its file when the index has not seen a change yet.
/// `named` is the scope the file names now
pub(crate) fn is_private(config: &Config, db: Db, path: &str, named: Option<&str>) -> bool {
    let on_disk = path.split_once('/').and_then(|(name, rel)| {
        let source = config.source_named(name)?;
        Some(row_scope(&source, &source.path.join(rel), named))
    });
    db == Db::Personal || on_disk.is_none_or(|scope| db_for(scope) == Db::Personal)
}

/// A line of a report, `None` for one that names a note that is private or may be
pub(crate) type Line = Option<String>;

/// Writes the report of a run and returns its path, empty when there is nothing to report. The report
/// is a global note, so it only counts the hidden lines, which the run itself answers to the owner
pub(crate) fn write_report(
    config: &Config,
    (title, date): (&str, &str),
    run: Run,
    lines: &[Line],
) -> Result<String> {
    if lines.is_empty() {
        return Ok(String::new());
    }

    let name = format!("{}-{date}", title.to_lowercase());
    let mut text = format!(
        "---\nname: {name}\ntitle: {title} {date}\ntype: doc\nscope: global\nstatus: active\n---\n\n# {title} {date}\n\n{}\n\n",
        mode_line(run)
    );
    for line in lines.iter().flatten() {
        let _ = writeln!(text, "- {line}");
    }
    let hidden = lines.iter().filter(|line| line.is_none()).count();
    if hidden > 0 {
        let _ = writeln!(
            text,
            "- {hidden} about notes that are or may be private, which the command prints for the owner"
        );
    }
    let path = config.vault.join("inbox").join(format!("{name}.md"));
    atomic_write(&path, text.as_bytes())?;
    Ok(path.display().to_string())
}

/// The line under a report's heading that says whether the run changed notes
fn mode_line(run: Run) -> &'static str {
    match run {
        Run::DryRun => "Dry run. No note was changed.",
        Run::Apply => "Applied.",
    }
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
    use serde::de::DeserializeOwned;
    use serde_json::{Value, json};

    use super::*;
    use crate::upkeep::{consolidate, decay, lint};

    /// `path` as `R` sends it again after it read `sent`, the answer of a server
    fn resent<R: DeserializeOwned + Serialize>(sent: &Value) -> Value {
        let report: R = serde_json::from_value(sent.clone()).unwrap();
        serde_json::to_value(report).unwrap()["path"].clone()
    }

    #[test]
    fn a_missing_report_is_an_empty_string_an_older_cli_can_read() {
        for resend in [
            resent::<decay::Report>,
            resent::<consolidate::Report>,
            resent::<lint::Report>,
        ] {
            let mut sent = json!({
                "date": "2026-10-29",
                "dry_run": true,
                "moves": [],
                "changes": [],
                "findings": [],
            });
            assert_eq!(resend(&sent), "", "no path");
            for (path, want) in [(json!(null), ""), (json!(""), ""), (json!("a.md"), "a.md")] {
                sent["path"] = path;
                assert_eq!(resend(&sent), want, "{sent}");
            }
        }

        let read = |path: Value| deserialize_path(path).unwrap();
        assert_eq!(read(json!("")), None);
        assert_eq!(read(json!("a.md")), Some("a.md".into()));
    }
}
