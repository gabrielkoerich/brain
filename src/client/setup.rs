use std::ffi::OsStr;
use std::io::{ErrorKind, Write};
use std::mem::MaybeUninit;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{fs, io};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Map, Value, json};

use crate::client::discover::on_path;
use crate::vault::session;

pub const AGENTS: [&str; 6] = ["claude", "codex", "opencode", "pi", "grok", "cursor"];

/// The one request that tells a wrong address from a wrong token, bounded for a person who waits
pub const CHECK_TIMEOUT: Duration = Duration::from_secs(10);

/// The line for the global AGENTS.md
pub const AGENTS_LINE: &str = "Memory lives in brain. Search it with the brain MCP tools before you answer from memory, and save what a later session needs with `remember`.";

/// The skill from the repo root, so an installed `brain` carries the skill that matches it
const SKILL: &str = include_str!("../../SKILL.md");

const HOOK_COMMAND: &str = "brain context --hook";
/// Codex reads the hook's output as JSON with `hookSpecificOutput.additionalContext`
const CODEX_HOOK_COMMAND: &str = "brain context --hook --codex";

/// The line for a global instructions file, next to the code map the session starts with
pub const CODE_LINE: &str = "A map of the repo's files and symbols comes with the session start. Try the brain `code_where`, `code_refs` and `code_map` tools before a broad grep, and fall back to grep when the answer is partial or stale, or when you search by text and not by name.";

/// The opencode plugin. `experimental.chat.system.transform` runs for every request, so it pushes
/// the map once per session
const OPENCODE_PLUGIN: &str = include_str!("setup/opencode-plugin.js");
/// The pi extension. It starts the map at `session_start` and returns the cached text from
/// `before_agent_start`, waiting for it a short time
const PI_EXTENSION: &str = include_str!("setup/pi-extension.ts");
/// Starts a detached save and exits 0 with no output, so it never holds up a stop or a compaction
const SAVE_COMMAND: &str = "brain save --hook";
/// The hook that could block a stop. Setup replaces it with `SAVE_COMMAND`
const OLD_CHECK_COMMAND: &str = "brain handoff check --hook";

/// The line for a global instructions file of an agent without a Stop hook
pub const HANDOFF_LINE: &str = "brain keeps your sessions. A handoff is optional: to leave one, call the brain `handoff` tool before you finish with the goal, state, next step and open questions.";
/// The line `HANDOFF_LINE` replaces
const OLD_HANDOFF_LINE: &str = "Before you finish, or before your context is compacted, call the brain `handoff` tool with the goal, state, next step and open questions.";

pub struct Change {
    pub path: PathBuf,
    pub what: &'static str,
    pub added: bool,
}

/// Add brain to one agent's config under `home`. An entry already there is left as it is, so a
/// second run changes nothing. A config that does not parse is an error and stays untouched
pub fn setup(agent: &str, home: &Path) -> Result<Vec<Change>> {
    match agent {
        "claude" => Ok(vec![
            json_entry(
                &home.join(".claude.json"),
                &["mcpServers"],
                "MCP server",
                json!({"type": "stdio", "command": "brain", "args": ["mcp"]}),
            )?,
            claude_hook(
                &home.join(".claude/settings.json"),
                "SessionStart",
                HOOK_COMMAND,
            )?,
            claude_hook(&home.join(".claude/settings.json"), "Stop", SAVE_COMMAND)?,
            claude_hook(
                &home.join(".claude/settings.json"),
                "PreCompact",
                SAVE_COMMAND,
            )?,
            skill(&home.join(".claude/skills/brain/SKILL.md"))?,
        ]),
        "codex" => Ok(vec![
            mcp_toml(&home.join(".codex/config.toml"))?,
            claude_hook(
                &home.join(".codex/hooks.json"),
                "SessionStart",
                CODEX_HOOK_COMMAND,
            )?,
            instruction(&home.join(".codex/AGENTS.md"))?,
            code_instruction(&home.join(".codex/AGENTS.md"))?,
            skill(&home.join(".agents/skills/brain/SKILL.md"))?,
        ]),
        "opencode" => Ok(vec![
            json_entry(
                &home.join(".config/opencode/opencode.json"),
                &["mcp"],
                "MCP server",
                json!({"type": "local", "command": ["brain", "mcp"], "enabled": true}),
            )?,
            file(
                &home.join(".config/opencode/plugins/brain-map.js"),
                "session start plugin",
                OPENCODE_PLUGIN,
            )?,
            instruction(&home.join(".config/opencode/AGENTS.md"))?,
            code_instruction(&home.join(".config/opencode/AGENTS.md"))?,
            skill(&home.join(".config/opencode/skills/brain/SKILL.md"))?,
        ]),
        "pi" => Ok(vec![
            json_entry(
                &home.join(".pi/agent/mcp.json"),
                &["mcpServers"],
                "MCP server",
                json!({"command": "brain", "args": ["mcp"]}),
            )?,
            file(
                &home.join(".pi/agent/extensions/brain-map.ts"),
                "session start extension",
                PI_EXTENSION,
            )?,
            instruction(&home.join(".pi/agent/AGENTS.md"))?,
            code_instruction(&home.join(".pi/agent/AGENTS.md"))?,
            skill(&home.join(".pi/agent/skills/brain/SKILL.md"))?,
        ]),
        // grok adds no hook output to a session, so it gets no repo map and no line about one
        "grok" => Ok(vec![
            mcp_toml(&home.join(".grok/config.toml"))?,
            instruction(&home.join(".grok/rules/brain.md"))?,
            skill(&home.join(".grok/skills/brain/SKILL.md"))?,
        ]),
        // The editor keeps user rules in its settings, so there is no file for the instruction line
        "cursor" => Ok(vec![
            json_entry(
                &home.join(".cursor/mcp.json"),
                &["mcpServers"],
                "MCP server",
                json!({"command": "brain", "args": ["mcp"]}),
            )?,
            skill(&home.join(".cursor/skills/brain/SKILL.md"))?,
        ]),
        other => bail!(
            "unknown agent {other}, expected one of {}",
            AGENTS.join(", ")
        ),
    }
}

/**
 * Whether the agent is installed for the user of `home`: the folder that holds its config exists,
 * or its binary is on `path`, which is the only sign of an agent that was installed and never run.
 * pi counts by its folder alone, since other programs are named `pi`
 **/
pub fn installed(agent: &str, home: &Path, path: Option<&OsStr>) -> bool {
    let (folder, binary) = match agent {
        "claude" => (".claude", Some("claude")),
        "codex" => (".codex", Some("codex")),
        "opencode" => (".config/opencode", Some("opencode")),
        "pi" => (".pi/agent", None),
        "grok" => (".grok", Some("grok")),
        "cursor" => (".cursor", Some("cursor")),
        _ => return false,
    };
    home.join(folder).is_dir() || binary.is_some_and(|name| on_path(name, path).is_some())
}

/// Asks the server which client the token belongs to. The error is one line that says what failed:
/// the connection, TLS, the token or the answer
pub fn check(url: &str, token: &str) -> Result<String> {
    let base = url.trim_end_matches('/');
    match whoami(url, token)? {
        Some(client) => Ok(client),
        None if token.is_empty() => bail!(
            "{base} asks for a token from this machine, and its login has none. Pipe a token to `brain login --url {base}`"
        ),
        None => bail!(
            "{base} refused the token: the server does not know it, or its client has no access"
        ),
    }
}

/**
 * The client the server takes this caller for, or None when it answers 401. An empty `token`
 * sends no `Authorization` header, which is how a machine learns that the server trusts its
 * network and asks it for none
 **/
pub fn whoami(url: &str, token: &str) -> Result<Option<String>> {
    let base = url.trim_end_matches('/');
    let agent = session::no_redirects(CHECK_TIMEOUT, CHECK_TIMEOUT);
    let mut response = session::with_token(agent.get(format!("{base}/api/whoami")), token)
        .call()
        .map_err(|err| anyhow!(call_error(base, &err)))?;
    match response.status().as_u16() {
        200 => {}
        401 => return Ok(None),
        status => bail!("{base} answered {status} to /api/whoami"),
    }

    response
        .body_mut()
        .read_json::<Value>()
        .ok()
        .and_then(|who| who["client"].as_str().map(str::to_string))
        .with_context(|| format!("{base} answered, but not as a brain server"))
        .map(Some)
}

fn call_error(base: &str, err: &ureq::Error) -> String {
    match err {
        ureq::Error::Tls(_) | ureq::Error::Rustls(_) | ureq::Error::Pem(_) => tls_error(base, err),
        // rustls reports a failed handshake, such as a certificate for another name, as invalid data
        ureq::Error::Io(io) if io.kind() == ErrorKind::InvalidData => tls_error(base, err),
        ureq::Error::Timeout(_)
        | ureq::Error::HostNotFound
        | ureq::Error::ConnectionFailed
        | ureq::Error::Io(_) => format!(
            "cannot reach {base} from this machine: the address is wrong, the server is down, or a firewall or a tailnet rule is between them ({err})"
        ),
        ureq::Error::BadUri(_) | ureq::Error::Http(_) => {
            format!("{base} is not an address brain can call, it starts with https:// or http://")
        }
        _ => format!("the request to {base} failed: {err}"),
    }
}

fn tls_error(base: &str, err: &ureq::Error) -> String {
    format!(
        "{base} failed TLS: its certificate is not valid for that name or not trusted by this machine, or the port does not speak HTTPS ({err})"
    )
}

/// Reads one line from the terminal with the echo off, so a token never shows on the screen
pub fn read_hidden(prompt: &str) -> Result<String> {
    let fd = libc::STDIN_FILENO;
    let mut state = MaybeUninit::<libc::termios>::uninit();
    // SAFETY: `state` is a buffer of the struct tcgetattr fills
    if unsafe { libc::tcgetattr(fd, state.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error()).context("read the terminal settings");
    }

    // SAFETY: tcgetattr returned 0, so it filled the whole struct
    let shown = unsafe { state.assume_init() };
    let mut hidden = shown;
    hidden.c_lflag &= !libc::ECHO;
    // The newline still shows, so the next line starts on its own
    hidden.c_lflag |= libc::ECHONL;
    eprint!("{prompt}");
    // SAFETY: `hidden` is a whole termios, copied from the one tcgetattr filled
    if unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, &raw const hidden) } != 0 {
        return Err(io::Error::last_os_error()).context("turn the terminal echo off");
    }

    let mut line = String::new();
    let read = io::stdin().read_line(&mut line);
    // SAFETY: `shown` is the termios tcgetattr filled
    unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, &raw const shown) };
    read.context("read the terminal")?;
    Ok(line.trim().to_string())
}

fn json_entry(path: &Path, parents: &[&str], what: &'static str, entry: Value) -> Result<Change> {
    let mut root = read_json(path)?;
    let mut table = root
        .as_object_mut()
        .with_context(|| format!("{} is not a JSON object", path.display()))?;
    for key in parents {
        table = table
            .entry(*key)
            .or_insert_with(|| Value::Object(Map::new()))
            .as_object_mut()
            .with_context(|| format!("{key} in {} is not an object", path.display()))?;
    }

    if table.contains_key("brain") {
        return Ok(Change {
            path: path.to_path_buf(),
            what,
            added: false,
        });
    }

    table.insert("brain".into(), entry);
    write_atomic(path, &format!("{}\n", serde_json::to_string_pretty(&root)?))?;
    Ok(Change {
        path: path.to_path_buf(),
        what,
        added: true,
    })
}

fn claude_hook(path: &Path, event: &'static str, command: &str) -> Result<Change> {
    let what = match event {
        "SessionStart" => "SessionStart hook",
        "Stop" => "Stop hook",
        _ => "PreCompact hook",
    };
    let mut root = read_json(path)?;
    let hooks = root
        .as_object_mut()
        .with_context(|| format!("{} is not a JSON object", path.display()))?
        .entry("hooks")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .with_context(|| format!("hooks in {} is not an object", path.display()))?;
    let start = hooks
        .entry(event)
        .or_insert_with(|| Value::Array(Vec::new()))
        .as_array_mut()
        .with_context(|| format!("{event} in {} is not an array", path.display()))?;

    let before = start.len();
    for group in start.iter_mut() {
        if let Some(list) = group.get_mut("hooks").and_then(Value::as_array_mut) {
            list.retain(|hook| hook["command"] != OLD_CHECK_COMMAND);
        }
    }
    start.retain(|group| {
        group["hooks"]
            .as_array()
            .is_none_or(|list| !list.is_empty())
    });
    let replaced = start.len() != before;
    let present = start.iter().any(|group| {
        group["hooks"]
            .as_array()
            .is_some_and(|list| list.iter().any(|hook| hook["command"] == command))
    });
    if present && !replaced {
        return Ok(Change {
            path: path.to_path_buf(),
            what,
            added: false,
        });
    }

    if !present {
        start.push(json!({"hooks": [{"type": "command", "command": command}]}));
    }
    write_atomic(path, &format!("{}\n", serde_json::to_string_pretty(&root)?))?;
    Ok(Change {
        path: path.to_path_buf(),
        what,
        added: true,
    })
}

fn instruction(path: &Path) -> Result<Change> {
    add_line(
        path,
        "handoff instruction",
        HANDOFF_LINE,
        Some(OLD_HANDOFF_LINE),
    )
}

fn code_instruction(path: &Path) -> Result<Change> {
    add_line(path, "code map instruction", CODE_LINE, None)
}

/// Appends `line` to a text file unless it has the line already, or swaps `old` for it
fn add_line(path: &Path, what: &'static str, line: &str, old: Option<&str>) -> Result<Change> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == ErrorKind::NotFound => String::new(),
        Err(err) => return Err(err).with_context(|| format!("read {}", path.display())),
    };
    if text.lines().any(|have| have.trim() == line) {
        return Ok(Change {
            path: path.to_path_buf(),
            what,
            added: false,
        });
    }

    if let Some(old) = old
        && text.lines().any(|have| have.trim() == old)
    {
        write_atomic(path, &text.replacen(old, line, 1))?;
        return Ok(Change {
            path: path.to_path_buf(),
            what,
            added: true,
        });
    }

    let mut next = text;
    if !next.is_empty() && !next.ends_with('\n') {
        next.push('\n');
    }
    if !next.is_empty() {
        next.push('\n');
    }
    next.push_str(line);
    next.push('\n');
    write_atomic(path, &next)?;
    Ok(Change {
        path: path.to_path_buf(),
        what,
        added: true,
    })
}

fn skill(path: &Path) -> Result<Change> {
    file(path, "brain skill", SKILL)
}

/// Writes `text` to `path` unless the file holds it already
fn file(path: &Path, what: &'static str, text: &str) -> Result<Change> {
    if fs::read_to_string(path).is_ok_and(|have| have == text) {
        return Ok(Change {
            path: path.to_path_buf(),
            what,
            added: false,
        });
    }

    write_atomic(path, text)?;
    Ok(Change {
        path: path.to_path_buf(),
        what,
        added: true,
    })
}

/// Codex and grok keep MCP servers in the same TOML table
fn mcp_toml(path: &Path) -> Result<Change> {
    let what = "MCP server";
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == ErrorKind::NotFound => String::new(),
        Err(err) => return Err(err).with_context(|| format!("read {}", path.display())),
    };
    let doc: toml::Table = toml::from_str(&text)
        .with_context(|| format!("{} is not valid TOML, nothing changed", path.display()))?;
    if doc
        .get("mcp_servers")
        .and_then(|servers| servers.get("brain"))
        .is_some()
    {
        return Ok(Change {
            path: path.to_path_buf(),
            what,
            added: false,
        });
    }

    // Appending keeps the user's comments and order. The re-parse catches an inline `mcp_servers`
    let mut next = text;
    if !next.is_empty() && !next.ends_with('\n') {
        next.push('\n');
    }
    if !next.is_empty() {
        next.push('\n');
    }
    next.push_str("[mcp_servers.brain]\ncommand = \"brain\"\nargs = [\"mcp\"]\n");
    toml::from_str::<toml::Table>(&next)
        .with_context(|| format!("cannot add [mcp_servers.brain] to {}", path.display()))?;
    write_atomic(path, &next)?;
    Ok(Change {
        path: path.to_path_buf(),
        what,
        added: true,
    })
}

fn read_json(path: &Path) -> Result<Value> {
    match fs::read_to_string(path) {
        Ok(text) if text.trim().is_empty() => Ok(Value::Object(Map::new())),
        Ok(text) => serde_json::from_str(&text)
            .with_context(|| format!("{} is not valid JSON, nothing changed", path.display())),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(Value::Object(Map::new())),
        Err(err) => Err(err).with_context(|| format!("read {}", path.display())),
    }
}

fn write_atomic(path: &Path, text: &str) -> Result<()> {
    let parent = path.parent().context("config path has no parent")?;
    fs::create_dir_all(parent)?;
    let tmp = path.with_extension("brain-tmp");
    // The rename swaps the inode, so the file keeps its old mode (~/.claude.json is 0600), a new one gets 0600
    let mode = fs::metadata(path).map_or(0o600, |meta| meta.permissions().mode() & 0o777);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
    fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::net::TcpListener;
    use std::thread;
    use std::time::Instant;

    use super::*;

    fn json_at(path: &Path) -> Value {
        serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
    }

    /// Answers the next connection with `response` and returns the port, or stops after 20 s
    fn answer_once(response: &'static str) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(20);
            while Instant::now() < deadline {
                if let Ok((mut stream, _)) = listener.accept() {
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    let mut buf = [0u8; 2048];
                    let _ = stream.read(&mut buf);
                    let _ = stream.write_all(response.as_bytes());
                    return;
                }
                thread::sleep(Duration::from_millis(10));
            }
        });
        port
    }

    #[test]
    fn an_agent_is_installed_by_its_folder_or_its_binary_and_pi_by_its_folder_alone() {
        let home = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        let path = Some(bin.path().as_os_str());
        for agent in AGENTS {
            assert!(!installed(agent, home.path(), path), "{agent}");
            assert!(!installed(agent, home.path(), None), "{agent}");
        }

        for agent in AGENTS {
            fs::write(bin.path().join(agent), "").unwrap();
        }
        assert!(installed("claude", home.path(), path));
        assert!(installed("codex", home.path(), path));
        assert!(installed("opencode", home.path(), path));
        assert!(installed("grok", home.path(), path));
        assert!(installed("cursor", home.path(), path));
        assert!(
            !installed("pi", home.path(), path),
            "a program named pi is not the agent"
        );
        assert!(!installed("claude", home.path(), None));

        for folder in [
            ".claude",
            ".codex",
            ".config/opencode",
            ".pi/agent",
            ".grok",
            ".cursor",
        ] {
            fs::create_dir_all(home.path().join(folder)).unwrap();
        }
        for agent in AGENTS {
            assert!(installed(agent, home.path(), None), "{agent}");
        }
        assert!(!installed("other", home.path(), path));
    }

    #[test]
    fn the_check_names_tls_an_odd_status_and_an_answer_that_is_not_brains() {
        let port =
            answer_once("HTTP/1.1 503 Busy\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        let err = check(&format!("http://127.0.0.1:{port}"), "secret-token").unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("http://127.0.0.1:{port} answered 503 to /api/whoami")
        );

        let port = answer_once(
            "HTTP/1.1 200 OK\r\nContent-Length: 13\r\nConnection: close\r\n\r\n<html></html>",
        );
        let err = check(&format!("http://127.0.0.1:{port}/"), "secret-token").unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("http://127.0.0.1:{port} answered, but not as a brain server")
        );

        // A port that speaks plain HTTP fails the handshake, as a wrong certificate does
        let port = answer_once("HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n");
        let err = check(&format!("https://127.0.0.1:{port}"), "secret-token")
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with(&format!("https://127.0.0.1:{port} failed TLS")),
            "{err}"
        );
        assert!(!err.contains("secret-token"), "{err}");

        let err = check("brain.example.com", "secret-token")
            .unwrap_err()
            .to_string();
        assert!(err.contains("is not an address brain can call"), "{err}");
    }

    #[test]
    fn claude_twice_leaves_one_server_and_one_hook_and_keeps_other_keys() {
        let home = tempfile::tempdir().unwrap();
        let claude = home.path().join(".claude.json");
        let settings = home.path().join(".claude/settings.json");
        fs::create_dir_all(settings.parent().unwrap()).unwrap();
        fs::write(
            &claude,
            r#"{"zeta":1,"mcpServers":{"other":{"command":"x"}}}"#,
        )
        .unwrap();
        fs::write(
            &settings,
            r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"echo hi"}]}]}}"#,
        )
        .unwrap();

        let first = setup("claude", home.path()).unwrap();
        assert!(first.iter().all(|change| change.added));
        let again = setup("claude", home.path()).unwrap();
        assert!(again.iter().all(|change| !change.added));

        let servers = &json_at(&claude)["mcpServers"];
        assert_eq!(servers.as_object().unwrap().len(), 2);
        assert_eq!(servers["brain"]["args"][0], "mcp");
        assert_eq!(servers["other"]["command"], "x");
        assert_eq!(json_at(&claude)["zeta"], 1);
        let start = json_at(&settings)["hooks"]["SessionStart"].clone();
        assert_eq!(start.as_array().unwrap().len(), 2);
        assert_eq!(start[1]["hooks"][0]["command"], "brain context --hook");
        for event in ["Stop", "PreCompact"] {
            let list = json_at(&settings)["hooks"][event].clone();
            assert_eq!(list.as_array().unwrap().len(), 1);
            assert_eq!(list[0]["hooks"][0]["command"], "brain save --hook");
        }
    }

    #[test]
    fn setup_replaces_the_blocking_hook_and_the_old_line() {
        let home = tempfile::tempdir().unwrap();
        let settings = home.path().join(".claude/settings.json");
        fs::create_dir_all(settings.parent().unwrap()).unwrap();
        fs::write(
            &settings,
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"brain handoff check --hook"},{"type":"command","command":"echo bye"}]}],"PreCompact":[{"hooks":[{"type":"command","command":"brain handoff check --hook"}]}]}}"#,
        )
        .unwrap();
        setup("claude", home.path()).unwrap();
        let hooks = json_at(&settings)["hooks"].clone();
        let commands: Vec<String> = hooks
            .as_object()
            .unwrap()
            .values()
            .flat_map(|groups| groups.as_array().unwrap().clone())
            .flat_map(|group| group["hooks"].as_array().unwrap().clone())
            .map(|hook| hook["command"].as_str().unwrap().to_string())
            .collect();
        assert!(
            !commands.iter().any(|c| c.contains("handoff check")),
            "{commands:?}"
        );
        assert_eq!(hooks["Stop"][0]["hooks"][0]["command"], "echo bye");
        assert_eq!(hooks["Stop"][1]["hooks"][0]["command"], "brain save --hook");
        assert_eq!(hooks["PreCompact"].as_array().unwrap().len(), 1);
        assert_eq!(
            hooks["PreCompact"][0]["hooks"][0]["command"],
            "brain save --hook"
        );
        // Every hook either loads the context or starts a detached save, neither can block a stop
        for command in &commands {
            assert!(
                ["brain context --hook", "brain save --hook", "echo bye"]
                    .contains(&command.as_str()),
                "{command}"
            );
        }

        let agents = home.path().join(".codex/AGENTS.md");
        fs::create_dir_all(agents.parent().unwrap()).unwrap();
        fs::write(&agents, format!("# mine\n\n{OLD_HANDOFF_LINE}\n")).unwrap();
        assert!(instruction(&agents).unwrap().added);
        assert_eq!(
            fs::read_to_string(&agents).unwrap(),
            format!("# mine\n\n{HANDOFF_LINE}\n")
        );
        assert!(!instruction(&agents).unwrap().added);
    }

    #[test]
    fn the_skill_is_installed_then_left_alone_until_it_differs() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join(".claude/skills/brain/SKILL.md");
        setup("claude", home.path()).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), SKILL);
        let again = setup("claude", home.path()).unwrap();
        assert!(again.iter().all(|change| !change.added));

        fs::write(&path, "old").unwrap();
        let fixed = setup("claude", home.path()).unwrap();
        assert!(
            fixed
                .iter()
                .any(|change| change.what == "brain skill" && change.added)
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), SKILL);
        for (agent, file) in [
            ("codex", ".agents/skills/brain/SKILL.md"),
            ("opencode", ".config/opencode/skills/brain/SKILL.md"),
            ("pi", ".pi/agent/skills/brain/SKILL.md"),
            ("grok", ".grok/skills/brain/SKILL.md"),
            ("cursor", ".cursor/skills/brain/SKILL.md"),
        ] {
            setup(agent, home.path()).unwrap();
            assert_eq!(fs::read_to_string(home.path().join(file)).unwrap(), SKILL);
        }
    }

    #[test]
    fn the_instruction_line_lands_once_and_keeps_the_file() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join(".codex/AGENTS.md");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "# mine").unwrap();
        setup("codex", home.path()).unwrap();
        let again = setup("codex", home.path()).unwrap();
        assert!(again.iter().all(|change| !change.added));
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text, format!("# mine\n\n{HANDOFF_LINE}\n\n{CODE_LINE}\n"));
        for (agent, file) in [
            ("opencode", ".config/opencode/AGENTS.md"),
            ("pi", ".pi/agent/AGENTS.md"),
        ] {
            setup(agent, home.path()).unwrap();
            let text = fs::read_to_string(home.path().join(file)).unwrap();
            assert_eq!(text.matches(HANDOFF_LINE).count(), 1);
        }
    }

    #[test]
    fn codex_twice_keeps_comments_and_one_table() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join(".codex/config.toml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "# mine\nmodel = \"gpt\"").unwrap();

        setup("codex", home.path()).unwrap();
        let again = setup("codex", home.path()).unwrap();
        assert!(!again[0].added);

        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# mine\nmodel = \"gpt\"\n"));
        assert_eq!(text.matches("[mcp_servers.brain]").count(), 1);
        let doc: toml::Table = toml::from_str(&text).unwrap();
        assert_eq!(
            doc["mcp_servers"]["brain"]["command"].as_str(),
            Some("brain")
        );
    }

    #[test]
    fn opencode_and_pi_write_their_own_shapes() {
        let home = tempfile::tempdir().unwrap();
        setup("opencode", home.path()).unwrap();
        setup("pi", home.path()).unwrap();
        let opencode = json_at(&home.path().join(".config/opencode/opencode.json"));
        assert_eq!(opencode["mcp"]["brain"]["type"], "local");
        assert_eq!(opencode["mcp"]["brain"]["command"][1], "mcp");
        let pi = json_at(&home.path().join(".pi/agent/mcp.json"));
        assert_eq!(pi["mcpServers"]["brain"]["command"], "brain");
    }

    #[test]
    fn grok_and_cursor_get_the_server_in_their_own_files() {
        let home = tempfile::tempdir().unwrap();
        let config = home.path().join(".grok/config.toml");
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        fs::write(&config, "[ui]\nyolo = false\n").unwrap();
        setup("grok", home.path()).unwrap();
        setup("cursor", home.path()).unwrap();

        let text = fs::read_to_string(&config).unwrap();
        assert!(text.starts_with("[ui]\nyolo = false\n"), "{text}");
        let doc: toml::Table = toml::from_str(&text).unwrap();
        assert_eq!(doc["mcp_servers"]["brain"]["args"][0].as_str(), Some("mcp"));
        let rules = fs::read_to_string(home.path().join(".grok/rules/brain.md")).unwrap();
        assert_eq!(rules, format!("{HANDOFF_LINE}\n"));
        assert!(!rules.contains(CODE_LINE));

        let cursor = json_at(&home.path().join(".cursor/mcp.json"));
        assert_eq!(cursor["mcpServers"]["brain"]["command"], "brain");
        assert_eq!(cursor["mcpServers"]["brain"]["args"][0], "mcp");
    }

    #[test]
    fn every_agent_gets_its_start_hook_once_and_a_second_run_changes_nothing() {
        let home = tempfile::tempdir().unwrap();
        for agent in AGENTS {
            let first = setup(agent, home.path()).unwrap();
            assert!(first.iter().all(|change| change.added), "{agent}");
            let again = setup(agent, home.path()).unwrap();
            assert!(again.iter().all(|change| !change.added), "{agent}");
        }

        let hooks = json_at(&home.path().join(".codex/hooks.json"));
        let start = hooks["hooks"]["SessionStart"].as_array().unwrap();
        assert_eq!(start.len(), 1);
        assert_eq!(
            start[0]["hooks"][0]["command"],
            "brain context --hook --codex"
        );
        let claude = json_at(&home.path().join(".claude/settings.json"));
        assert_eq!(
            claude["hooks"]["SessionStart"][0]["hooks"][0]["command"],
            "brain context --hook"
        );
        let plugin =
            fs::read_to_string(home.path().join(".config/opencode/plugins/brain-map.js")).unwrap();
        assert!(plugin.contains("experimental.chat.system.transform"));
        assert!(plugin.contains("sessionID") && plugin.contains("\"--session\", session"));
        let extension =
            fs::read_to_string(home.path().join(".pi/agent/extensions/brain-map.ts")).unwrap();
        assert!(extension.contains("session_start") && extension.contains("before_agent_start"));
        for file in [
            ".codex/AGENTS.md",
            ".config/opencode/AGENTS.md",
            ".pi/agent/AGENTS.md",
        ] {
            let text = fs::read_to_string(home.path().join(file)).unwrap();
            assert_eq!(text.matches(CODE_LINE).count(), 1, "{file}");
        }
    }

    #[test]
    fn a_rewrite_keeps_the_file_mode() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join(".claude.json");
        fs::write(&path, "{}").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        setup("claude", home.path()).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn a_config_that_does_not_parse_stays_untouched() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join(".pi/agent/mcp.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "{ // comment").unwrap();
        assert!(setup("pi", home.path()).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "{ // comment");

        let toml_path = home.path().join(".codex/config.toml");
        fs::create_dir_all(toml_path.parent().unwrap()).unwrap();
        fs::write(&toml_path, "mcp_servers = { a = 1 }\n").unwrap();
        assert!(setup("codex", home.path()).is_err());
        assert_eq!(
            fs::read_to_string(&toml_path).unwrap(),
            "mcp_servers = { a = 1 }\n"
        );
    }
}
