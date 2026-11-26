//! `--copy-of` through the binary: the copy folder is gone after a run that passes, one that
//! fails and one that gets SIGTERM, and a folder that SIGKILL left is removed by the next run

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use brain::eval::copy::{PID_FILE, PREFIX};
use brain::{config, upkeep::ingest};

/// How long one run may take before the test kills it and fails
const RUN_WAIT: Duration = Duration::from_secs(120);
/// How long a run may take to exit after a signal
const SIGNAL_WAIT: Duration = Duration::from_secs(30);

struct Tree {
    _dir: tempfile::TempDir,
    root: PathBuf,
    data: PathBuf,
    copies: PathBuf,
    config: PathBuf,
    set: PathBuf,
}

impl Tree {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let vault = root.join("vault");
        let data = root.join("data");
        let copies = root.join("copies");
        for each in [&vault.join("notes"), &data, &copies, &root.join("home")] {
            fs::create_dir_all(each).unwrap();
        }
        fs::write(
            vault.join("notes/cafe.md"),
            "---\nname: cafe\nscope: global\n---\n\nTomei café com pão de queijo.\n",
        )
        .unwrap();
        let config = root.join("brain.toml");
        fs::write(
            &config,
            format!(
                "vault = {vault:?}\ndata_dir = {data:?}\n[[sources]]\nname = \"vault\"\npath = {vault:?}\nglob = \"**/*.md\"\nscope = \"global\"\nread_only = false\n",
                vault = vault.display().to_string(),
                data = data.display().to_string(),
            ),
        )
        .unwrap();
        ingest::run(&config::load(&config).unwrap()).unwrap();
        let set = root.join("set.jsonl");
        fs::write(
            &set,
            "{\"question\": \"pão de queijo\", \"path\": \"vault/notes/cafe.md\", \"title\": \"cafe\"}\n",
        )
        .unwrap();
        Self {
            _dir: dir,
            root,
            data,
            copies,
            config,
            set,
        }
    }

    /// `brain eval sessions` on a copy of the data folder, writing its report to `out`
    fn start(&self, out: &Path, flags: &[&str]) -> Running {
        let mut child = Command::new(env!("CARGO_BIN_EXE_brain"))
            .arg("--config")
            .arg(&self.config)
            .args(["eval", "sessions"])
            .arg(&self.set)
            .args(["--older-than", "2026-10"])
            .arg("--copy-of")
            .arg(&self.data)
            .arg("--copy-dir")
            .arg(&self.copies)
            .arg("--out")
            .arg(out)
            .args(["--live-wait", "--max-load=1000000"])
            .args(flags)
            .current_dir(&self.root)
            .env_remove("BRAIN_URL")
            .env_remove("BRAIN_TOKEN")
            .env("HOME", self.root.join("home"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            // A model fetch meets a closed proxy port and gives up at once, so the search is keyword only
            .env("HTTPS_PROXY", "http://127.0.0.1:9")
            .env("https_proxy", "http://127.0.0.1:9")
            .env("ALL_PROXY", "http://127.0.0.1:9")
            .env("NO_PROXY", "127.0.0.1,localhost")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = read_all(child.stdout.take().unwrap());
        let stderr = read_all(child.stderr.take().unwrap());
        Running {
            child,
            stdout,
            stderr,
        }
    }

    fn leftovers(&self) -> Vec<PathBuf> {
        fs::read_dir(&self.copies)
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(PREFIX))
            .map(|entry| entry.path())
            .collect()
    }

    /// Waits for the copy folder of a run to hold its pid file, which is written before the copy
    fn wait_for_copy(&self, run: &mut Running) -> PathBuf {
        let deadline = Instant::now() + RUN_WAIT;
        loop {
            if let Some(folder) = self
                .leftovers()
                .into_iter()
                .find(|folder| folder.join(PID_FILE).is_file())
            {
                return folder;
            }

            if let Some(status) = run.child.try_wait().unwrap() {
                panic!("the run ended with {status} before it made a copy");
            }

            assert!(
                Instant::now() < deadline,
                "no copy folder after {RUN_WAIT:?}"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// A FIFO nobody reads, so a run that writes its report there blocks before it removes the copy
    fn fifo(&self) -> PathBuf {
        let fifo = self.root.join("report.fifo");
        let made = Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(made.success(), "mkfifo failed");
        fifo
    }
}

/// A started run. A test that panics kills it on drop, so nothing outlives the test
struct Running {
    child: Child,
    stdout: mpsc::Receiver<Vec<u8>>,
    stderr: mpsc::Receiver<Vec<u8>>,
}

impl Running {
    /// The exit status, stdout and stderr, or a panic once `wait` passes
    fn finish(mut self, wait: Duration) -> (ExitStatus, String, String) {
        let deadline = Instant::now() + wait;
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }

            assert!(Instant::now() < deadline, "the run did not end in {wait:?}");
            thread::sleep(Duration::from_millis(20));
        };
        let text = |rx: &mpsc::Receiver<Vec<u8>>| {
            String::from_utf8_lossy(&rx.recv_timeout(SIGNAL_WAIT).unwrap_or_default()).into_owned()
        };
        (status, text(&self.stdout), text(&self.stderr))
    }

    fn signal(&self, name: &str) {
        let sent = Command::new("kill")
            .arg(format!("-{name}"))
            .arg(self.child.id().to_string())
            .status()
            .unwrap();
        assert!(sent.success(), "kill -{name} failed");
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Reads a pipe to its end on a thread, so a full pipe never stalls the child
fn read_all(mut pipe: impl Read + Send + 'static) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = pipe.read_to_end(&mut bytes);
        let _ = tx.send(bytes);
    });
    rx
}

#[test]
fn a_run_on_a_copy_leaves_no_folder_when_it_passes_and_when_it_fails() {
    let tree = Tree::new();
    let out = tree.root.join("report.json");
    let (status, stdout, stderr) = tree.start(&out, &["--depth", "500"]).finish(RUN_WAIT);
    assert!(status.success(), "{stderr}");
    assert!(stderr.contains("eval copy:"), "{stderr}");
    assert!(stdout.contains("history:"), "{stdout}");
    assert!(out.is_file(), "{stderr}");
    assert_eq!(tree.leftovers(), Vec::<PathBuf>::new(), "{stderr}");

    // The debug log beside the report ranks the question's source in each list, down to `--depth`
    let debug = tree.root.join("report.debug.jsonl");
    assert!(stderr.contains("debug log:"), "{stderr}");
    let lines: Vec<serde_json::Value> = fs::read_to_string(&debug)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let kinds: Vec<&str> = lines
        .iter()
        .filter_map(|line| line["kind"].as_str())
        .collect();
    assert_eq!(kinds, ["header", "question", "footer"], "{lines:?}");
    assert_eq!(lines[0]["set"], "sessions");
    assert_eq!(lines[0]["search"]["trace_rows"], 500);
    let gold = &lines[1]["gold"][0];
    assert_eq!(gold["id"], "source");
    assert_eq!(gold["rank"], 1);
    assert_eq!(gold["lists"]["notes"], 1, "{gold}");

    // The report has no folder to go to, so the run fails after its search. A debug log would make it
    let out = tree.root.join("missing/report.json");
    let (status, _, stderr) = tree.start(&out, &["--no-debug"]).finish(RUN_WAIT);
    assert!(!status.success(), "{stderr}");
    assert!(stderr.contains("missing/report.json"), "{stderr}");
    assert_eq!(tree.leftovers(), Vec::<PathBuf>::new(), "{stderr}");
}

#[test]
fn sigterm_during_a_run_removes_its_copy() {
    let tree = Tree::new();
    let fifo = tree.fifo();
    let mut run = tree.start(&fifo, &[]);
    let folder = tree.wait_for_copy(&mut run);
    run.signal("TERM");
    let (status, _, stderr) = run.finish(SIGNAL_WAIT);
    assert_eq!(status.code(), Some(143), "{stderr}");
    assert!(!folder.exists(), "{stderr}");
    assert_eq!(tree.leftovers(), Vec::<PathBuf>::new(), "{stderr}");
}

#[test]
fn the_next_run_removes_the_folder_a_killed_run_left() {
    let tree = Tree::new();
    let fifo = tree.fifo();
    let mut run = tree.start(&fifo, &[]);
    let folder = tree.wait_for_copy(&mut run);
    run.signal("KILL");
    let (status, _, _) = run.finish(SIGNAL_WAIT);
    assert!(!status.success());
    assert!(
        folder.exists(),
        "SIGKILL cannot be caught, so the folder stays"
    );

    let (status, _, stderr) = tree
        .start(&tree.root.join("report.json"), &[])
        .finish(RUN_WAIT);
    assert!(status.success(), "{stderr}");
    assert!(stderr.contains("which is gone"), "{stderr}");
    assert!(!folder.exists(), "{stderr}");
    assert_eq!(tree.leftovers(), Vec::<PathBuf>::new(), "{stderr}");
}
