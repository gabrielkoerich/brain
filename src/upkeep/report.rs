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

/// One line of a report, and whether it is about a private note
pub(crate) type Line = (bool, String);

/// Writes the report of a run and returns its path, empty when there is nothing to report. The report
/// is global, so the lines about private notes go to a private one beside it, which the owner reads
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
    let inbox = config.vault.join("inbox");
    let write = |name: &str, scope: &str, body: &str| -> Result<String> {
        let path = inbox.join(format!("{name}.md"));
        let text = format!(
            "---\nname: {name}\ntitle: {title} {date}\ntype: doc\nscope: {scope}\nstatus: active\n---\n\n# {title} {date}\n\n{}\n\n{body}",
            mode_line(run)
        );
        atomic_write(&path, text.as_bytes())?;
        Ok(path.display().to_string())
    };
    let body = |wanted: bool| -> String {
        let lines = lines.iter().filter(|(private, _)| *private == wanted);
        lines.flat_map(|(_, line)| ["- ", line, "\n"]).collect()
    };
    let hidden = lines.iter().filter(|(private, _)| *private).count();
    let mut shown = body(false);
    if hidden > 0 {
        let private = format!("{name}-private");
        write(&private, "personal", &body(true))?;
        let _ = writeln!(shown, "- {hidden} about private notes, in `{private}.md`");
    }
    write(&name, "global", &shown)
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
