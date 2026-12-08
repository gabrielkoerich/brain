//! What an Obsidian vault tells brain about itself: the link that opens a note in the app, and the
//! daily notes the owner set up in `.obsidian/daily-notes.json`

use std::fs;
use std::path::Path;

use serde_json::Value;

/// What `brain source add` takes from a folder that holds `.obsidian`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vault {
    /// `obsidian://open` with the vault's name, which is its folder's name
    pub url_template: String,
    pub daily: DailyNotes,
}

/// The daily notes of a vault, as far as `[daily]` can hold them
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DailyNotes {
    /// The vault has no daily notes settings
    Unset,
    /// `[daily]` cannot hold them, with the reason
    Unsupported(String),
    /// `folder` and `template` are paths inside the vault
    Found {
        folder: String,
        format: String,
        template: Option<String>,
    },
}

/// None when the folder is not an Obsidian vault
pub fn detect(path: &Path) -> Option<Vault> {
    let settings = path.join(".obsidian");
    if !settings.is_dir() {
        return None;
    }

    let name = path.file_name()?.to_string_lossy();
    Some(Vault {
        url_template: format!(
            "obsidian://open?vault={}&file={{url_value}}",
            percent_encode_value(&name)
        ),
        daily: daily(path, &settings.join("daily-notes.json")),
    })
}

fn daily(vault: &Path, file: &Path) -> DailyNotes {
    let Some(json) = fs::read_to_string(file)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .filter(Value::is_object)
    else {
        return DailyNotes::Unset;
    };
    let text = |key: &str| {
        json.get(key)
            .and_then(Value::as_str)
            .map(|value| value.trim().trim_matches('/'))
            .filter(|value| !value.is_empty())
    };
    let Some(folder) = text("folder") else {
        return DailyNotes::Unsupported(
            "its daily notes are in the top folder, and [daily] needs a folder".to_string(),
        );
    };
    if folder
        .split('/')
        .any(|part| part.is_empty() || part.starts_with('.'))
    {
        return DailyNotes::Unsupported(format!(
            "its daily notes folder {folder} is outside what brain indexes"
        ));
    }
    let format = text("format").unwrap_or("YYYY-MM-DD");
    let mut rest = format.to_string();
    for part in ["YYYY", "MM", "DD"] {
        if !rest.contains(part) {
            return DailyNotes::Unsupported(format!("its date format {format} has no {part}"));
        }

        rest = rest.replacen(part, "", 1);
    }
    if !rest.chars().all(|c| "-_. ".contains(c)) {
        return DailyNotes::Unsupported(format!(
            "its date format {format} has more than YYYY, MM and DD"
        ));
    }

    let template = text("template")
        .map(|template| {
            if Path::new(template)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
            {
                template.to_string()
            } else {
                format!("{template}.md")
            }
        })
        .filter(|template| vault.join(template).is_file());
    DailyNotes::Found {
        folder: folder.to_string(),
        format: format!("{format}.md"),
        template,
    }
}

/// Every byte outside the unreserved set and `/` as `%XX`, so a path keeps its folders
pub fn percent_encode(text: &str) -> String {
    encode(text, b"-._~/")
}

/// The same with `/` encoded too, as Obsidian asks for a path in a query value
pub fn percent_encode_value(text: &str) -> String {
    encode(text, b"-._~")
}

fn encode(text: &str, kept: &[u8]) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || kept.contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(char::from(HEX[usize::from(byte >> 4)]));
            out.push(char::from(HEX[usize::from(byte & 15)]));
        }
    }
    out
}

const HEX: &[u8; 16] = b"0123456789ABCDEF";

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use tempfile::{TempDir, tempdir};

    use super::*;

    fn vault(settings: Option<&str>) -> (TempDir, PathBuf) {
        let dir = tempdir().unwrap();
        let path = dir.path().join("My Vault");
        fs::create_dir_all(path.join(".obsidian")).unwrap();
        fs::create_dir_all(path.join("Templates")).unwrap();
        fs::write(path.join("Templates/Daily.md"), "# {{date}}\n").unwrap();
        if let Some(settings) = settings {
            fs::write(path.join(".obsidian/daily-notes.json"), settings).unwrap();
        }
        (dir, path)
    }

    #[test]
    fn a_plain_folder_is_not_a_vault() {
        let dir = tempdir().unwrap();
        assert_eq!(detect(dir.path()), None);
    }

    #[test]
    fn a_vault_gives_its_link_and_its_daily_notes() {
        let (_dir, path) = vault(Some(
            r#"{"folder": "/Journal/", "format": "YYYY-MM-DD", "template": "Templates/Daily", "autorun": true}"#,
        ));
        let found = detect(&path).unwrap();
        assert_eq!(
            found.url_template,
            "obsidian://open?vault=My%20Vault&file={url_value}"
        );
        assert_eq!(
            found.daily,
            DailyNotes::Found {
                folder: "Journal".into(),
                format: "YYYY-MM-DD.md".into(),
                template: Some("Templates/Daily.md".into()),
            }
        );
    }

    #[test]
    fn the_format_defaults_and_a_missing_template_is_left_out() {
        let (_dir, path) = vault(Some(
            r#"{"folder": "Journal", "template": "Templates/Gone"}"#,
        ));
        assert_eq!(
            detect(&path).unwrap().daily,
            DailyNotes::Found {
                folder: "Journal".into(),
                format: "YYYY-MM-DD.md".into(),
                template: None,
            }
        );
    }

    #[test]
    fn settings_that_daily_cannot_hold_say_why() {
        let (_dir, path) = vault(None);
        assert_eq!(detect(&path).unwrap().daily, DailyNotes::Unset);

        for (settings, reason) in [
            (r#"{"format": "YYYY-MM-DD"}"#, "top folder"),
            (r#"{"folder": "J", "format": "YYYY-MM"}"#, "has no DD"),
            (
                r#"{"folder": "J", "format": "dddd YYYY-MM-DD"}"#,
                "more than",
            ),
            (r#"{"folder": "J", "format": "YYYY/MM/DD"}"#, "more than"),
            (r#"{"folder": "../Out"}"#, "outside"),
            (r#"{"folder": ".hidden/J"}"#, "outside"),
        ] {
            let (_dir, path) = vault(Some(settings));
            let DailyNotes::Unsupported(why) = detect(&path).unwrap().daily else {
                panic!("{settings} was taken");
            };
            assert!(why.contains(reason), "{settings}: {why}");
        }

        for settings in ["not json", "[1]"] {
            let (_dir, path) = vault(Some(settings));
            assert_eq!(detect(&path).unwrap().daily, DailyNotes::Unset);
        }
    }

    #[test]
    fn percent_encode_keeps_folders_and_encodes_the_rest() {
        assert_eq!(
            percent_encode("Diário/My note & more.md"),
            "Di%C3%A1rio/My%20note%20%26%20more.md"
        );
        assert_eq!(
            percent_encode_value("Diário/My note.md"),
            "Di%C3%A1rio%2FMy%20note.md"
        );
    }
}
