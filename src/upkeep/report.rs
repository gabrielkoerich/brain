//! The dated reports decay, consolidate and lint leave in `inbox/`

use serde::{Deserialize, Deserializer, Serializer};

use crate::store::jobs::Run;

/// The line under a report's heading that says whether the run changed notes
pub(crate) fn mode_line(run: Run) -> &'static str {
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
