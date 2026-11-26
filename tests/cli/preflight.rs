use std::path::Path;
use std::process::{Command, Output};

fn locomo(dir: &Path, extra: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_brain"))
        .args(["eval", "locomo"])
        .arg(dir.join("no-dataset.json"))
        .arg("--out")
        .arg(dir.join("report.json"))
        // Any load is above a negative bound, so the machine counts as busy
        .arg("--max-load=-1")
        .args(extra)
        .env("HOME", dir)
        .env("XDG_STATE_HOME", dir.join("state"))
        .output()
        .unwrap()
}

#[test]
fn a_busy_machine_stops_the_run_before_it_writes_and_force_lets_it_through() {
    let dir = tempfile::tempdir().unwrap();
    let debug = dir.path().join("report.debug.jsonl");

    let stopped = locomo(dir.path(), &[]);
    let stderr = String::from_utf8_lossy(&stopped.stderr);
    assert!(!stopped.status.success(), "a busy machine ran the eval");
    assert!(stderr.contains("the machine is busy"), "{stderr}");
    assert!(stderr.contains("--force"), "{stderr}");
    assert!(
        !debug.exists() && !dir.path().join("report.json").exists(),
        "the run wrote a file before the preflight stopped it"
    );

    let forced = locomo(dir.path(), &["--force"]);
    let stderr = String::from_utf8_lossy(&forced.stderr);
    assert!(
        stderr.contains("running anyway as a loaded run"),
        "{stderr}"
    );
    // Past the preflight the run opens its log, then fails on the dataset this test does not have
    assert!(debug.exists(), "{stderr}");
    assert!(stderr.contains("no-dataset.json"), "{stderr}");
}
