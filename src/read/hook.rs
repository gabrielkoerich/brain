use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{IsTerminal, Read};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;
use std::{env, io, thread};

use serde_json::Value;

/// How long the `SessionStart` hook waits for its JSON. Claude Code and Codex write it at once, a
/// plugin that runs the hook may leave stdin open and write nothing
pub const HOOK_INPUT_WAIT: Duration = Duration::from_millis(200);

/// What a `SessionStart` hook's JSON names: the session that is starting, and whether this start
/// follows a compaction
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HookStart {
    pub session: Option<String>,
    pub compact: bool,
}

/// The `session_id` of a hook's JSON, None for bad input or an empty id
pub fn session_of(input: &str) -> Option<String> {
    start_of(input).session
}

/// The session and `source` of a `SessionStart` hook's JSON
pub fn start_of(input: &str) -> HookStart {
    let Ok(input) = serde_json::from_str::<Value>(input) else {
        return HookStart::default();
    };
    let session = input["session_id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    let compact = input["source"].as_str() == Some("compact");
    HookStart { session, compact }
}

/// The line a compact `SessionStart` adds, so the agent can search the turns it just lost
pub fn compact_line(session: &str) -> String {
    format!(
        "This session's full transcript is in brain as {session}. Search it with source: \"sessions\"."
    )
}

/// The session a `SessionStart` hook starts, read from its JSON on stdin within `wait`
pub fn starting_session(wait: Duration) -> Option<String> {
    starting_hook(wait).session
}

/// The `SessionStart` hook's JSON on stdin within `wait`
pub fn starting_hook(wait: Duration) -> HookStart {
    if io::stdin().is_terminal() {
        return HookStart::default();
    }

    let (send, receive) = mpsc::channel();
    // A stdin that stays open keeps this thread blocked until the hook exits, which waits for no thread
    thread::spawn(move || {
        let mut input = String::new();
        if Read::read_to_string(&mut io::stdin(), &mut input).is_ok() {
            let _ = send.send(input);
        }
    });
    start_of(&receive.recv_timeout(wait).ok().unwrap_or_default())
}

/// Where the spool, the tool list and the logs live. None when no home is known
pub fn state_dir() -> Option<PathBuf> {
    if let Some(dir) = env::var_os("BRAIN_STATE_DIR").filter(|dir| !dir.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    if let Some(dir) = env::var_os("XDG_STATE_HOME").filter(|dir| !dir.is_empty()) {
        return Some(PathBuf::from(dir).join("brain"));
    }
    let home = env::var_os("HOME").filter(|dir| !dir.is_empty())?;
    Some(PathBuf::from(home).join(".local/state/brain"))
}

/// The brain binary that background work runs: `BRAIN_EXE`, else the running one
pub fn brain_exe() -> Option<PathBuf> {
    env::var_os("BRAIN_EXE")
        .filter(|exe| !exe.is_empty())
        .map(PathBuf::from)
        .or_else(|| env::current_exe().ok())
}

/// Starts a detached `brain save`, which sends the spooled writes and sessions
pub fn send_later() {
    if let Some(exe) = brain_exe() {
        spawn_detached(&exe, &["save".to_string()], state_dir().as_deref());
    }
}

/// The `brain save` arguments for one `Stop` or `PreCompact` hook call, or None for bad input
pub fn save_args(input: &str) -> Option<Vec<String>> {
    let session = session_of(input)?;
    let input: Value = serde_json::from_str(input).ok()?;
    let mut args = vec!["save".to_string(), "--session".into(), session];
    if let Some(transcript) = input["transcript_path"]
        .as_str()
        .filter(|path| !path.is_empty())
    {
        args.push("--transcript".into());
        args.push(transcript.into());
    }
    Some(args)
}

/**
 * Starts `program` with `args` in its own process group, stdin closed and its output appended to
 * `save.log` in the state folder, and returns its pid without waiting. The hook exits right after,
 * so the child is reparented and nothing waits on it
 **/
pub fn spawn_detached(program: &Path, args: &[String], state: Option<&Path>) -> Option<u32> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    if let Some(log) = state.and_then(open_log) {
        if let Ok(copy) = log.try_clone() {
            command.stdout(copy);
        }

        command.stderr(log);
    }

    match command.spawn() {
        Ok(child) => Some(child.id()),
        Err(err) => {
            eprintln!("brain: cannot start {}: {err}", program.display());
            None
        }
    }
}

fn open_log(state: &Path) -> Option<File> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(state)
        .ok()?;
    OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(state.join("save.log"))
        .ok()
}

#[cfg(test)]
mod tests {
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};
    use std::{fs, thread};

    use super::*;
    use crate::testing::NO_WAIT;

    /// Kills the fake save when the test ends, also on a panic
    struct Reap(Option<u32>);

    impl Drop for Reap {
        fn drop(&mut self) {
            if let Some(pid) = self.0 {
                let _ = Command::new("kill").arg(pid.to_string()).status();
            }
        }
    }

    #[test]
    fn the_stop_hook_returns_at_once_while_the_save_runs() {
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("brain");
        fs::write(&fake, "#!/bin/sh\necho \"$@\"\nsleep 30\n").unwrap();
        fs::set_permissions(&fake, Permissions::from_mode(0o755)).unwrap();
        let state = dir.path().join("state");
        let input = serde_json::json!({
            "session_id": "s1",
            "transcript_path": "/tmp/s1.jsonl",
            "cwd": dir.path(),
            "hook_event_name": "Stop",
        })
        .to_string();

        let started = Instant::now();
        let args = save_args(&input).unwrap();
        let reap = Reap(spawn_detached(&fake, &args, Some(&state)));
        assert!(started.elapsed() < NO_WAIT);
        assert!(reap.0.is_some());

        let log = state.join("save.log");
        let deadline = Instant::now() + Duration::from_secs(60);
        while !fs::read_to_string(&log).is_ok_and(|text| text.contains("s1")) {
            assert!(Instant::now() < deadline, "the save never started");
            thread::sleep(Duration::from_millis(20));
        }
        let text = fs::read_to_string(&log).unwrap();
        assert_eq!(text, "save --session s1 --transcript /tmp/s1.jsonl\n");
    }

    #[test]
    fn the_session_start_input_names_the_session_that_starts() {
        let input = serde_json::json!({
            "session_id": "s3",
            "transcript_path": "/tmp/s3.jsonl",
            "hook_event_name": "SessionStart",
            "source": "startup",
        })
        .to_string();
        assert_eq!(
            start_of(&input),
            HookStart {
                session: Some("s3".into()),
                compact: false,
            }
        );
        assert_eq!(session_of(&input).as_deref(), Some("s3"));
        assert_eq!(session_of("{\"session_id\": \"\"}"), None);
        assert_eq!(session_of(""), None);
        assert_eq!(start_of(""), HookStart::default());
    }

    #[test]
    fn a_compact_start_names_the_session_to_search() {
        let input = serde_json::json!({
            "session_id": "abc-123",
            "hook_event_name": "SessionStart",
            "source": "compact",
        })
        .to_string();
        let start = start_of(&input);
        assert_eq!(start.session.as_deref(), Some("abc-123"));
        assert!(start.compact, "{start:?}");
        let line = compact_line("abc-123");
        assert!(line.contains("abc-123"), "{line}");
        assert!(line.contains(r#"source: "sessions""#), "{line}");
        assert_eq!(line.lines().count(), 1, "{line}");
    }

    #[test]
    fn bad_input_starts_nothing() {
        assert_eq!(save_args("garbage"), None);
        assert_eq!(save_args("{\"session_id\": \"\"}"), None);
        assert_eq!(
            save_args("{\"session_id\": \"s2\"}").unwrap(),
            vec!["save", "--session", "s2"]
        );
    }
}
