use std::fmt::Write as _;
use std::path::Path;
use std::sync::{Mutex, PoisonError, mpsc};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::store::acl::Access;
use crate::store::db::{Apply, ApplyCx, ApplyOut, Writer, Written};
use crate::store::errors::BadQuery;
use crate::text::frontmatter::yaml_scalar;
use crate::text::redact::redact;
use crate::vault::write::{Claimed, Key, WriteDeny};
use crate::{
    clock,
    ml::extract,
    text::scan,
    vault::{daily, inbox},
};

/// The most of a web page an inbox capture reads
const PAGE_MAX: u64 = 5 * 1024 * 1024;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Target {
    #[default]
    Daily,
    Inbox,
}

/// What `POST /api/capture` takes. The bookmarklet sends the page's url, title and selection
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Capture {
    #[serde(default)]
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection: Option<String>,
    #[serde(default)]
    pub target: Target,
    /// Retries with the same key return the first result
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Captured {
    pub target: Target,
    /// The daily note's path, or the file's path inside `inbox/`
    pub path: String,
}

pub fn capture(
    config: &Config,
    writer: &Writer,
    access: &Access,
    req: &Capture,
    key: Option<&Key>,
) -> Result<Captured> {
    capture_with(config, writer, access, req, &fetch, key)
}

/// `fetch` reads a page as markdown. A page that fails to load leaves the note without its text
pub fn capture_with(
    config: &Config,
    writer: &Writer,
    access: &Access,
    req: &Capture,
    fetch: &dyn Fn(&str) -> Result<String>,
    key: Option<&Key>,
) -> Result<Captured> {
    if !access.is_owner() {
        return Err(WriteDeny("only the owner captures").into());
    }

    let text = redact(req.text.trim()).text;
    let title = given(req.title.as_ref()).map(|title| one_line(&redact(title).text));
    let selection = given(req.selection.as_ref()).map(|selection| redact(selection).text);
    let url = given(req.url.as_ref());
    if let Some(url) = url
        && !web_url(url)
    {
        return Err(BadQuery("url must be http or https with no spaces".into()).into());
    }

    if text.is_empty() && url.is_none() && selection.is_none() {
        return Err(BadQuery("nothing to capture".into()).into());
    }

    let now = clock::now_utc();
    match req.target {
        Target::Daily => {
            let line = bullet(
                &now[11..16],
                &text,
                url,
                title.as_deref(),
                selection.as_deref(),
            );
            let saved = daily::append(config, writer, access, None, &line, key)?;
            Ok(Captured {
                target: Target::Daily,
                path: saved.path,
            })
        }
        Target::Inbox => {
            let page = url.and_then(|url| match fetch(url) {
                Ok(page) => Some(redact(&page).text),
                Err(err) => {
                    eprintln!("capture {url}: {err:#}");
                    None
                }
            });
            let note = inbox_note(
                &now,
                &text,
                url,
                title.as_deref(),
                selection.as_deref(),
                page.as_deref(),
            );
            let name = format!("{}-{}.md", &now[..10], slug(&note.0));
            let stored = store(writer, name, note.1.into_bytes(), key)?;
            Ok(Captured {
                target: Target::Inbox,
                path: format!("inbox/{stored}"),
            })
        }
    }
}

/// Stores the inbox note on the writer, and with a key only when no earlier capture holds it
fn store(writer: &Writer, name: String, bytes: Vec<u8>, key: Option<&Key>) -> Result<String> {
    let (tx, rx) = mpsc::channel();
    writer.apply(Box::new(InboxJob {
        name,
        bytes,
        key: key.cloned(),
        stored: Mutex::new(tx),
    }))?;
    rx.recv().context("writer stopped")
}

struct InboxJob {
    name: String,
    bytes: Vec<u8>,
    key: Option<Key>,
    stored: Mutex<mpsc::Sender<String>>,
}

impl InboxJob {
    fn run(&self, cx: &ApplyCx<'_>) -> Result<()> {
        let config = cx.config.context("writer has no config")?;
        // The claim commits before the note is written, so a replay that fetched the page too writes nothing
        let claim = |dest: &Path| -> Result<()> {
            let Some(key) = &self.key else {
                return Ok(());
            };
            // The labeler files the note and keeps its bytes as an attachment of the same name
            let filed = config
                .vault
                .join("attachments")
                .join(dest.file_name().unwrap_or_default());
            key.claim(
                cx.index,
                &Claimed::new(dest, None, &self.bytes).or_at(filed),
            )
        };
        match inbox::store_upload_claimed(config, &self.name, &self.bytes, claim) {
            Ok(stored) => {
                let _ = self
                    .stored
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .send(stored);
                Ok(())
            }
            Err(err) => {
                if let Some(key) = &self.key {
                    key.release(cx.index);
                }
                Err(err)
            }
        }
    }
}

impl Apply for InboxJob {
    fn apply(self: Box<Self>, cx: &ApplyCx<'_>) -> ApplyOut {
        ApplyOut {
            result: self.run(cx).map(|()| Written {
                id: String::new(),
                path: String::new(),
                rev: 0,
                status: String::new(),
                scope: String::new(),
                project: None,
                superseded: Vec::new(),
            }),
            embeds: Vec::new(),
            changed: false,
        }
    }
}

fn given(value: Option<&String>) -> Option<&str> {
    value
        .map(String::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn web_url(url: &str) -> bool {
    (url.starts_with("https://") || url.starts_with("http://"))
        && !url
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '<' || c == '>')
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn link(url: &str, title: Option<&str>) -> String {
    let label = title
        .unwrap_or(url)
        .replace('\\', "\\\\")
        .replace('[', "\\[")
        .replace(']', "\\]");
    format!("[{label}](<{url}>)")
}

/// `- HH:MM text [title](url)`, with more lines of the text and the selection indented under it
fn bullet(
    time: &str,
    text: &str,
    url: Option<&str>,
    title: Option<&str>,
    selection: Option<&str>,
) -> String {
    let mut lines = text.lines();
    let mut out = format!("- {time}");
    if let Some(first) = lines.next() {
        out.push(' ');
        out.push_str(first.trim_end());
    }
    if let Some(url) = url {
        out.push(' ');
        out.push_str(&link(url, title));
    }
    for line in lines {
        out.push_str("\n  ");
        out.push_str(line.trim_end());
    }
    for line in selection.into_iter().flat_map(str::lines) {
        out.push_str("\n  > ");
        out.push_str(line.trim_end());
    }
    out
}

/// The note's title and its text
fn inbox_note(
    now: &str,
    text: &str,
    url: Option<&str>,
    title: Option<&str>,
    selection: Option<&str>,
    page: Option<&str>,
) -> (String, String) {
    let page_title = page.and_then(scan::first_heading_text);
    let title = title
        .map(str::to_string)
        .or(page_title)
        .or_else(|| {
            text.lines()
                .next()
                .map(|line| line.chars().take(80).collect())
        })
        .or_else(|| url.map(str::to_string))
        .unwrap_or_else(|| "Capture".to_string());
    let mut out = format!("---\ntitle: {}\n", yaml_scalar(&title));
    if let Some(url) = url {
        let _ = writeln!(out, "url: {}", yaml_scalar(url));
    }
    let _ = write!(out, "captured: {}\n---\n\n# {title}\n\n", yaml_scalar(now));
    if let Some(url) = url {
        let _ = write!(out, "{}\n\n", link(url, None));
    }
    if !text.is_empty() {
        out.push_str(text);
        out.push_str("\n\n");
    }
    if let Some(selection) = selection {
        for line in selection.lines() {
            out.push_str(&format!("> {}\n", line.trim_end()).replace("> \n", ">\n"));
        }
        out.push('\n');
    }
    if let Some(page) = page {
        // The note has its own title, so the page's first heading would repeat it
        let body = match page.trim_start().strip_prefix("# ") {
            Some(rest) => rest.split_once('\n').map_or("", |(_, body)| body),
            None => page,
        };
        let body = body.trim();
        if !body.is_empty() {
            out.push_str("## Page\n\n");
            out.push_str(body);
            out.push('\n');
        }
    }
    (title, format!("{}\n", out.trim_end()))
}

fn slug(title: &str) -> String {
    let mut out = String::new();
    for c in title.chars().flat_map(char::to_lowercase) {
        if c.is_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
        if out.chars().count() >= 60 {
            break;
        }
    }
    let out = out.trim_matches('-');
    if out.is_empty() {
        "capture".to_string()
    } else {
        out.to_string()
    }
}

/// Reads a web page and keeps its readable text
fn fetch(url: &str) -> Result<String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(10)))
        .build()
        .into();
    let mut response = agent.get(url).header("user-agent", "brain").call()?;
    let status = response.status().as_u16();
    if status != 200 {
        bail!("the page returned {status}");
    }

    let html = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("html"));
    if !html {
        bail!("the page is not html");
    }

    let bytes = response
        .body_mut()
        .with_config()
        .limit(PAGE_MAX)
        .read_to_vec()?;
    extract::readable(&bytes)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;
    use std::{fs, thread};

    use super::*;
    use crate::store::acl::Acl;
    use crate::{
        config,
        ml::extract,
        upkeep::ingest,
        vault::{daily, write},
    };

    fn tree(dir: &Path) -> Config {
        let vault = dir.join("vault");
        let notes = dir.join("notes");
        let data = dir.join("data");
        for folder in [vault.join("global"), notes.join("journal"), data.clone()] {
            fs::create_dir_all(folder).unwrap();
        }
        fs::write(notes.join("journal/.template.md"), "# Day {{date}}\n").unwrap();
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
            [[sources]]
            name = "notes"
            path = "{notes}"
            glob = "**/*.md"
            scope = "personal"
            read_only = true
            ui_writable = true
            "#,
            vault = vault.display(),
            notes = notes.display(),
            data = data.display(),
        ))
        .unwrap();
        ingest::run(&config).unwrap();
        config
    }

    fn no_fetch(_: &str) -> Result<String> {
        bail!("offline")
    }

    #[test]
    fn a_daily_capture_creates_today_and_appends_a_timestamped_bullet() {
        let dir = tempfile::tempdir().unwrap();
        let config = tree(dir.path());
        let writer = Writer::open(&config).unwrap();
        let req = Capture {
            text: "call the bank\nabout the card".into(),
            url: Some("https://example.com/a b".into()),
            ..Default::default()
        };
        let all = Access::all();
        assert!(capture_with(&config, &writer, &all, &req, &no_fetch, None).is_err());

        let req = Capture {
            url: Some("https://example.com/a".into()),
            title: Some("A [page]".into()),
            selection: Some("quoted".into()),
            ..req
        };
        let done = capture_with(&config, &writer, &all, &req, &no_fetch, None).unwrap();
        let date = daily::today();
        assert_eq!(done.path, format!("notes/journal/{date}-daily.md"));
        let text =
            fs::read_to_string(dir.path().join(format!("notes/journal/{date}-daily.md"))).unwrap();
        let (head, line) = text.split_once("\n- ").unwrap();
        assert_eq!(head, format!("# Day {date}"));
        assert_eq!(
            &line[5..],
            " call the bank [A \\[page\\]](<https://example.com/a>)\n  about the card\n  > quoted\n"
        );

        let reader = Acl::parse("[client.r]\ngrants = [{ scope = \"*\", perm = \"write\" }]\n")
            .unwrap()
            .access_for("r");
        let denied = capture_with(&config, &writer, &reader, &req, &no_fetch, None).unwrap_err();
        assert!(denied.downcast_ref::<WriteDeny>().is_some(), "{denied}");
        let empty = Capture::default();
        assert!(capture_with(&config, &writer, &all, &empty, &no_fetch, None).is_err());
    }

    #[test]
    fn a_page_sent_to_the_inbox_keeps_its_readable_text() {
        let dir = tempfile::tempdir().unwrap();
        let config = tree(dir.path());
        let writer = Writer::open(&config).unwrap();
        let page = |_: &str| {
            extract::readable(
                b"<html><head><title>Rust 2024</title></head><body><nav>menu</nav>\
<article><h1>Rust 2024</h1><p>Editions ship every three years.</p></article>\
<footer>ads</footer></body></html>",
            )
        };
        let req = Capture {
            url: Some("https://blog.example.com/rust".into()),
            selection: Some("every three years".into()),
            target: Target::Inbox,
            ..Default::default()
        };
        let done = capture_with(&config, &writer, &Access::all(), &req, &page, None).unwrap();
        let date = daily::today();
        assert_eq!(done.path, format!("inbox/{date}-rust-2024.md"));
        let text = fs::read_to_string(dir.path().join("vault").join(&done.path)).unwrap();
        assert!(
            text.starts_with(
                "---\ntitle: \"Rust 2024\"\nurl: \"https://blog.example.com/rust\"\ncaptured: "
            ),
            "{text}"
        );
        assert!(
            text.ends_with("---\n\n# Rust 2024\n\n[https://blog.example.com/rust](<https://blog.example.com/rust>)\n\n> every three years\n\n## Page\n\nEditions ship every three years.\n"),
            "{text}"
        );
        assert!(!text.contains("menu") && !text.contains("ads"), "{text}");
    }

    #[test]
    fn an_inbox_capture_replayed_while_the_first_fetches_makes_one_note() {
        let dir = tempfile::tempdir().unwrap();
        let config = tree(dir.path());
        let writer = Writer::open(&config).unwrap();
        let req = Capture {
            url: Some("https://example.com/slow".into()),
            target: Target::Inbox,
            idempotency_key: Some("inbox-1".into()),
            ..Default::default()
        };
        let (release, gate) = mpsc::channel::<()>();
        let gate = Mutex::new(gate);
        let fetches = AtomicUsize::new(0);
        // The first fetch waits until the replay is done, the replay's fetch answers at once
        let fetch = |_: &str| -> Result<String> {
            let n = fetches.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                let _ = gate.lock().unwrap().recv_timeout(Duration::from_secs(10));
            }
            // Each fetch reads another text, so two stored notes cannot share a file
            Ok(format!("# Slow\n\npage read {n}\n"))
        };
        let send = || {
            write::once(
                &config,
                &writer,
                "owner",
                Some("inbox-1"),
                "capture",
                |key| {
                    let captured =
                        capture_with(&config, &writer, &Access::all(), &req, &fetch, key)?;
                    Ok(serde_json::to_string(&captured)?)
                },
            )
        };
        let (first, replay) = thread::scope(|scope| {
            let first = scope.spawn(send);
            let deadline = Instant::now() + Duration::from_secs(5);
            while fetches.load(Ordering::SeqCst) == 0 {
                assert!(Instant::now() < deadline, "the first capture did not fetch");
                thread::sleep(Duration::from_millis(5));
            }
            let replay = send();
            release.send(()).unwrap();
            (first.join().unwrap(), replay)
        });
        assert_eq!(first.unwrap(), replay.unwrap());
        let notes = fs::read_dir(config.vault.join("inbox")).unwrap().count();
        assert_eq!(notes, 1);
    }
}
