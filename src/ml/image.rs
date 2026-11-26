use std::fs::{OpenOptions, TryLockError};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::config::Extract;
use crate::text::{frontmatter, redact};

const EXTENSIONS: [&str; 5] = ["png", "jpg", "jpeg", "webp", "gif"];

/// A 4b VL model on a small host takes tens of seconds on a full screen grab, and the caption is a
/// background job, so the request waits instead of failing and leaving the image in inbox
const TIMEOUT: Duration = Duration::from_secs(180);

const PROMPT: &str = "Read this image. Reply with JSON only: \"text\" is every word visible in \
the image, verbatim, in reading order, an empty string when the image has no words; \"caption\" \
is one sentence naming what the image shows.";

/// What one vision request returned, already redacted
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Caption {
    pub caption: String,
    pub text: String,
}

pub(crate) fn is_image(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            EXTENSIONS
                .iter()
                .any(|known| ext.eq_ignore_ascii_case(known))
        })
}

/// OCR and caption an image with one Ollama request. Fails when the model is unreachable or
/// returns neither text nor a caption, so the caller can leave the image in inbox and retry
pub(crate) fn describe(extract: &Extract, bytes: &[u8]) -> Result<Caption> {
    if bytes.is_empty() {
        bail!("empty image");
    }
    let body = serde_json::json!({
        "model": extract.caption_model(),
        "prompt": PROMPT,
        "images": [base64(bytes)],
        "stream": false,
        "format": {
            "type": "object",
            "properties": {
                "caption": { "type": "string" },
                "text": { "type": "string" },
            },
            "required": ["caption", "text"],
        },
        "options": { "temperature": 0 },
    });
    let raw = generate(extract, &body)?;
    parse_caption(&raw)
}

fn generate(extract: &Extract, body: &serde_json::Value) -> Result<String> {
    let url = format!(
        "{}/api/generate",
        extract.ollama_url().trim_end_matches('/')
    );
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(TIMEOUT))
        .build()
        .into();
    // One Ollama request at a time on the host, and a held lock leaves the image for a later pass
    let _host = match &extract.lock {
        Some(path) => {
            let file = OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(path)
                .with_context(|| format!("open {}", path.display()))?;
            match file.try_lock() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => {
                    bail!("another brain process holds {}", path.display())
                }
                Err(TryLockError::Error(err)) => {
                    return Err(err).with_context(|| format!("lock {}", path.display()));
                }
            }
            Some(file)
        }
        None => None,
    };
    let mut response = agent
        .post(&url)
        .header("content-type", "application/json")
        .send(serde_json::to_vec(body)?)
        .with_context(|| format!("ollama request to {url}"))?;
    let status = response.status().as_u16();
    let text = response
        .body_mut()
        .read_to_string()
        .context("read ollama response")?;
    if status != 200 {
        bail!("ollama returned {status}: {}", first_line(&text));
    }
    let generated: Generated =
        serde_json::from_str(&text).with_context(|| format!("parse {}", first_line(&text)))?;
    Ok(generated.response)
}

#[derive(Deserialize)]
struct Generated {
    #[serde(default)]
    response: String,
}

#[derive(Deserialize, Default)]
struct Fields {
    #[serde(default)]
    caption: String,
    #[serde(default)]
    text: String,
}

/// The model is asked for JSON and usually obeys, but it also wraps it in a fence or adds a line
/// of prose, so the object is cut out of the reply instead of parsing the whole reply
fn parse_caption(raw: &str) -> Result<Caption> {
    let object = json_object(raw).unwrap_or(raw);
    let fields: Fields = serde_json::from_str(object)
        .with_context(|| format!("parse caption {}", first_line(raw)))?;
    let caption = redact::redact(fields.caption.trim()).text;
    let text = redact::redact(fields.text.trim()).text;
    if caption.is_empty() && text.is_empty() {
        bail!("no caption and no text");
    }
    Ok(Caption { caption, text })
}

fn json_object(raw: &str) -> Option<&str> {
    let start = raw.find('{')?;
    let end = raw.rfind('}')?;
    if end < start {
        return None;
    }
    Some(&raw[start..=end])
}

fn first_line(text: &str) -> String {
    let line = text.trim().lines().next().unwrap_or_default();
    if line.chars().count() > 200 {
        format!("{}...", line.chars().take(200).collect::<String>())
    } else {
        line.to_string()
    }
}

/// The markdown written to `docs/`. A section is left out when the model found nothing for it
pub(crate) fn markdown(title: &str, attach_rel: &str, found: &Caption) -> String {
    let mut body = String::new();
    if !found.caption.is_empty() {
        body.push_str("## Caption\n\n");
        body.push_str(&found.caption);
        body.push_str("\n\n");
    }
    if !found.text.is_empty() {
        body.push_str("## Text\n\n");
        body.push_str(&found.text);
        body.push('\n');
    }

    let source = format!("drop:{attach_rel}");
    frontmatter::upsert_fields(&body, &[("title", title), ("source", source.as_str())])
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let packed = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        let digit = |shift: u32| {
            let at =
                usize::try_from((packed >> shift) & 63).expect("a 6-bit value fits in a usize");
            char::from(ALPHABET[at])
        };
        out.push(digit(18));
        out.push(digit(12));
        if chunk.len() > 1 {
            out.push(digit(6));
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(digit(0));
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use std::fs;
    use std::fs::OpenOptions;
    use std::io::{ErrorKind, Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread;
    use std::time::Instant;

    use super::*;
    use crate::config::{self, Config};
    use crate::read::search::search;
    use crate::store::db::Writer;
    use crate::store::filters::Filters;
    use crate::testing::NO_WAIT;
    use crate::vault::inbox::Stats;
    use crate::{text::redact, upkeep::ingest, vault::inbox};

    /// One canned Ollama reply, so the ingest path runs its real request without a host. The
    /// listener is non-blocking and the thread stops on the guard's drop, panic or not
    pub(crate) struct Ollama {
        addr: SocketAddr,
        stop: Arc<AtomicBool>,
        seen: Arc<Mutex<Vec<String>>>,
        thread: Option<thread::JoinHandle<()>>,
    }

    impl Ollama {
        pub(crate) fn new(status: u16, body: &str) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            listener.set_nonblocking(true).unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let seen = Arc::new(Mutex::new(Vec::new()));
            let thread = {
                let stop = Arc::clone(&stop);
                let seen = Arc::clone(&seen);
                let body = body.to_string();
                thread::spawn(move || accept_loop(&listener, status, &body, &stop, &seen))
            };
            Self {
                addr,
                stop,
                seen,
                thread: Some(thread),
            }
        }

        pub(crate) fn url(&self) -> String {
            format!("http://{}", self.addr)
        }

        fn requests(&self) -> Vec<String> {
            self.seen.lock().unwrap().clone()
        }
    }

    impl Drop for Ollama {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            let Some(thread) = self.thread.take() else {
                return;
            };
            let deadline = Instant::now() + Duration::from_secs(5);
            while !thread.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            if thread.is_finished() {
                let _ = thread.join();
            } else {
                eprintln!("stub ollama did not stop");
            }
        }
    }

    fn accept_loop(
        listener: &TcpListener,
        status: u16,
        body: &str,
        stop: &AtomicBool,
        seen: &Mutex<Vec<String>>,
    ) {
        while !stop.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut socket, _)) => {
                    socket.set_nonblocking(false).unwrap();
                    let request = read_request(&mut socket);
                    seen.lock().unwrap().push(request);
                    let reason = if status == 200 { "OK" } else { "Error" };
                    let head = format!(
                        "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\n\
                         content-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(head.as_bytes());
                    let _ = socket.write_all(body.as_bytes());
                    let _ = socket.flush();
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => return,
            }
        }
    }

    fn read_request(socket: &mut TcpStream) -> String {
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut raw: Vec<u8> = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            if let Some(head) = head_end(&raw)
                && raw.len() >= head + content_length(&raw[..head])
            {
                break;
            }
            match socket.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(read) => raw.extend_from_slice(&buf[..read]),
            }
        }
        String::from_utf8_lossy(&raw).into_owned()
    }

    fn head_end(raw: &[u8]) -> Option<usize> {
        raw.windows(4)
            .position(|w| w == b"\r\n\r\n")
            .map(|at| at + 4)
    }

    fn content_length(head: &[u8]) -> usize {
        String::from_utf8_lossy(head)
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                if !name.eq_ignore_ascii_case("content-length") {
                    return None;
                }
                value.trim().parse().ok()
            })
            .unwrap_or(0)
    }

    pub(crate) fn reply(caption: &str, text: &str) -> String {
        let inner = serde_json::json!({ "caption": caption, "text": text }).to_string();
        serde_json::json!({ "response": inner, "done": true }).to_string()
    }

    struct Tree {
        _dir: tempfile::TempDir,
        config: Config,
        vault: PathBuf,
    }

    fn tree(ollama_url: &str) -> Tree {
        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("vault");
        let data = dir.path().join("data");
        fs::create_dir_all(vault.join("inbox")).unwrap();
        fs::create_dir_all(&data).unwrap();
        let config = config::parse(&format!(
            r#"
vault = "{vault}"
data_dir = "{data}"
[extract]
ollama_url = "{ollama_url}"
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
        Tree {
            _dir: dir,
            config,
            vault,
        }
    }

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\nnot a real encoder's output";

    #[test]
    fn screenshot_is_found_by_its_visible_text_and_by_a_caption_word() {
        let ollama = Ollama::new(
            200,
            &reply(
                "A terminal showing the zebraplot build log",
                "BUILD FAILED\nocrzebraword at line 42",
            ),
        );
        let tree = tree(&ollama.url());
        fs::write(tree.vault.join("inbox/shot.png"), PNG).unwrap();

        ingest::run(&tree.config).unwrap();

        assert!(!tree.vault.join("inbox/shot.png").exists());
        assert_eq!(
            fs::read(tree.vault.join("attachments/shot.png")).unwrap(),
            PNG
        );
        let note = fs::read_to_string(tree.vault.join("docs/unsorted/shot.png.md")).unwrap();
        assert!(note.contains("## Caption"), "{note}");
        assert!(note.contains("## Text"), "{note}");
        assert!(note.contains("title: shot"), "{note}");
        assert!(note.contains("type: note"), "{note}");
        assert!(
            note.contains("source: \"drop:attachments/shot.png\""),
            "{note}"
        );

        let by_text = search(&tree.config, "ocrzebraword", &Filters::default()).unwrap();
        assert_eq!(by_text.hits.len(), 1, "{by_text:?}");
        assert_eq!(by_text.hits[0].path, "vault/docs/unsorted/shot.png.md");
        let by_caption = search(&tree.config, "zebraplot", &Filters::default()).unwrap();
        assert_eq!(by_caption.hits.len(), 1, "{by_caption:?}");
        assert_eq!(by_caption.hits[0].path, "vault/docs/unsorted/shot.png.md");

        let requests = ollama.requests();
        assert_eq!(requests.len(), 1, "{requests:?}");
        assert!(
            requests[0].starts_with("POST /api/generate "),
            "{}",
            requests[0]
        );
        assert!(
            requests[0].contains("qwen3-vl:4b-instruct"),
            "{}",
            requests[0]
        );
        assert!(requests[0].contains(&base64(PNG)), "{}", requests[0]);
    }

    #[test]
    fn a_failed_caption_leaves_the_image_in_inbox() {
        let ollama = Ollama::new(500, r#"{"error":"model not found"}"#);
        let tree = tree(&ollama.url());
        fs::write(tree.vault.join("inbox/shot.png"), PNG).unwrap();

        let stats = inbox::drain(&tree.config, None).unwrap();

        assert_eq!(
            stats,
            Stats {
                moved: 0,
                extracted: 0,
                kept: 0,
                left: 1,
            }
        );
        assert!(tree.vault.join("inbox/shot.png").is_file());
        assert!(!tree.vault.join("docs/unsorted/shot.png.md").exists());
        assert!(!tree.vault.join("attachments/shot.png").exists());
    }

    #[test]
    fn a_nested_image_keeps_its_path_and_gets_a_caption_only_note() {
        let ollama = Ollama::new(200, &reply("A bar chart of nesteddropchart", ""));
        let tree = tree(&ollama.url());
        fs::create_dir_all(tree.vault.join("inbox/work")).unwrap();
        fs::write(tree.vault.join("inbox/work/q3.jpeg"), PNG).unwrap();

        ingest::run(&tree.config).unwrap();

        assert!(tree.vault.join("attachments/work/q3.jpeg").is_file());
        let note = fs::read_to_string(tree.vault.join("docs/work/q3.jpeg.md")).unwrap();
        assert!(note.contains("## Caption"), "{note}");
        assert!(!note.contains("## Text"), "{note}");
        assert!(note.contains("title: q3"), "{note}");
        let hits = search(&tree.config, "nesteddropchart", &Filters::default()).unwrap();
        assert_eq!(hits.hits.len(), 1, "{hits:?}");
        assert_eq!(hits.hits[0].path, "vault/docs/work/q3.jpeg.md");
    }

    #[test]
    fn a_fenced_reply_parses_and_a_secret_in_the_text_is_redacted() {
        let secret = redact::github_token();
        let inner = serde_json::json!({
            "caption": "A login screen",
            "text": format!("export GITHUB_TOKEN={secret}"),
        });
        let found = parse_caption(&format!("Here you go:\n```json\n{inner}\n```\n")).unwrap();
        assert_eq!(found.caption, "A login screen");
        assert!(!found.text.contains(&secret), "{}", found.text);
        assert!(found.text.contains("[REDACTED:"), "{}", found.text);
    }

    #[test]
    fn a_reply_with_nothing_in_it_is_an_error() {
        assert!(parse_caption(r#"{"caption": "  ", "text": ""}"#).is_err());
        assert!(parse_caption("the model wrote prose").is_err());
        assert!(parse_caption("").is_err());
    }

    #[test]
    fn image_extensions_are_matched_by_case_insensitive_suffix() {
        assert!(is_image(Path::new("a/shot.PNG")));
        assert!(is_image(Path::new("shot.jpeg")));
        assert!(is_image(Path::new("shot.webp")));
        assert!(!is_image(Path::new("note.md")));
        assert!(!is_image(Path::new("scan.pdf")));
        assert!(!is_image(Path::new("png")));
    }

    #[test]
    fn base64_matches_the_rfc_test_vectors() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foob"), "Zm9vYg==");
        assert_eq!(base64(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64(b"\x89PNG\r\n\x1a\n"), "iVBORw0KGgo=");
    }

    #[test]
    fn markdown_omits_a_section_the_model_left_empty() {
        let found = Caption {
            caption: "A chart".into(),
            text: String::new(),
        };
        let note = markdown("shot", "attachments/work/shot.png", &found);
        assert!(note.contains("## Caption\n\nA chart"), "{note}");
        assert!(!note.contains("## Text"), "{note}");
        assert!(
            note.contains("source: \"drop:attachments/work/shot.png\""),
            "{note}"
        );
    }

    #[test]
    fn a_held_ollama_lock_leaves_the_image_and_never_stalls_the_watched_pass() {
        let ollama = Ollama::new(200, &reply("A chart", "words"));
        let tree = tree(&ollama.url());
        let path = tree.config.extract.lock.clone().unwrap();
        let held = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .unwrap();
        held.lock().unwrap();
        ingest::run(&tree.config).unwrap();
        fs::write(tree.vault.join("inbox/shot.png"), PNG).unwrap();
        fs::write(tree.vault.join("other.md"), "# Other\n\nheldlockword\n").unwrap();

        let writer = Writer::open(&tree.config).unwrap();
        let config = tree.config.clone();
        let other = tree.vault.join("other.md");
        let (done_tx, done_rx) = mpsc::channel();
        let started = Instant::now();
        let worker = thread::spawn(move || {
            let result = ingest::ingest_paths(&config, &writer, &[other]).map(|_| ());
            let _ = done_tx.send(result.map_err(|err| format!("{err:#}")));
        });
        let result = done_rx
            .recv_timeout(NO_WAIT)
            .expect("the watched pass waited on the Ollama lock");
        result.unwrap();
        assert!(started.elapsed() < NO_WAIT);
        worker.join().unwrap();

        assert!(tree.vault.join("inbox/shot.png").is_file());
        assert!(!tree.vault.join("docs/unsorted/shot.png.md").exists());
        assert_eq!(ollama.requests(), Vec::<String>::new());
        let hits = search(&tree.config, "heldlockword", &Filters::default()).unwrap();
        assert_eq!(hits.hits.len(), 1, "{hits:?}");
        drop(held);
    }

    #[test]
    fn an_empty_image_never_reaches_the_model() {
        let ollama = Ollama::new(200, &reply("never", "never"));
        let extract = Extract {
            ollama_url: Some(ollama.url()),
            caption_model: None,
            ..Default::default()
        };
        assert!(describe(&extract, b"").is_err());
        assert_eq!(ollama.requests(), Vec::<String>::new());
    }
}
