use std::fs;
use std::io::Write;
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Stdio};

use brain::{config, upkeep::ingest};

#[test]
fn context_prints_the_session_blocks_for_the_project() {
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("vault");
    let data = dir.path().join("data");
    fs::create_dir_all(&data).unwrap();
    let config_path = dir.path().join("brain.toml");
    fs::write(
        &config_path,
        format!(
            r#"
            vault = "{vault}"
            data_dir = "{data}"
            [[sources]]
            name = "vault"
            path = "{vault}"
            glob = "**/*.md"
            scope = "global"
            read_only = false
            "#,
            vault = vault.display(),
            data = data.display(),
        ),
    )
    .unwrap();
    write(
        &vault.join("global/never-rm.md"),
        "---\nname: never-rm\ntitle: never-rm\nscope: global\nalways: true\n---\n\nUse trash. Never rm.\n",
    );
    write(
        &vault.join("global/profile.md"),
        "---\nname: profile\ntype: user\nscope: global\n---\n\nI live in Springfield.\n",
    );
    write(
        &vault.join("projects/infra/always-scripts.md"),
        "---\nname: scripts\ntitle: infra-scripts\nscope: project\nproject: infra\nalways: true\n---\n\nScripts must be idempotent.\n",
    );
    write(
        &vault.join("projects/infra/memory/index.md"),
        "---\nname: index\ntitle: Infra memory\nscope: project\nproject: infra\n---\n\nServers, backups, certificates.\n",
    );
    write(
        &vault.join("projects/infra/handoff.md"),
        "---\nname: handoff\ntype: handoff\nscope: project\nproject: infra\n---\n\nThe certificate renewal is next.\n",
    );
    write(
        &vault.join("projects/webapp/always-emails.md"),
        "---\nname: emails\ntitle: never-log-emails\nscope: project\nproject: webapp\nalways: true\n---\n\nNever log user emails.\n",
    );

    let config = config::load(&config_path).unwrap();
    ingest::run(&config).unwrap();

    let infra = run(&config_path, &["context", "--project", "infra"]);
    assert!(infra.contains("# Always"), "{infra}");
    assert!(infra.contains("Use trash. Never rm."), "{infra}");
    assert!(infra.contains("Scripts must be idempotent."), "{infra}");
    assert!(infra.contains("# Profile"), "{infra}");
    assert!(infra.contains("I live in Springfield."), "{infra}");
    assert!(infra.contains("# Memory"), "{infra}");
    assert!(infra.contains("Servers, backups, certificates."), "{infra}");
    assert!(infra.contains("# Handoff"), "{infra}");
    assert!(
        infra.contains("The certificate renewal is next."),
        "{infra}"
    );
    assert!(!infra.contains("Never log user emails."), "{infra}");
    let always = infra.find("# Always").unwrap();
    let profile = infra.find("# Profile").unwrap();
    let memory = infra.find("# Memory").unwrap();
    let handoff = infra.find("# Handoff").unwrap();
    assert!(
        always < profile && profile < memory && memory < handoff,
        "{infra}"
    );

    let webapp = run(&config_path, &["context", "--project", "webapp"]);
    assert!(webapp.contains("Never log user emails."), "{webapp}");
    assert!(!webapp.contains("Scripts must be idempotent."), "{webapp}");
}

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn run(config: &Path, args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_brain"))
        .arg("--config")
        .arg(config)
        .args(args)
        .env_remove("BRAIN_URL")
        .env_remove("BRAIN_TOKEN")
        .env("XDG_CONFIG_HOME", config.parent().unwrap().join("config"))
        .env("BRAIN_STATE_DIR", config.parent().unwrap().join("state"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "status {}\nstdout {stdout}\nstderr {stderr}",
        output.status
    );
    stdout
}

#[test]
fn context_exits_0_with_one_line_when_brain_is_down() {
    let dir = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let dead = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    for hook in [false, true] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_brain"));
        cmd.args(["context", "--project", "infra"])
            .current_dir(dir.path())
            .env("BRAIN_URL", &dead)
            .env("BRAIN_TOKEN", "t")
            .env("XDG_CONFIG_HOME", dir.path().join("config"))
            .env("BRAIN_STATE_DIR", dir.path().join("state"));
        if hook {
            cmd.arg("--hook");
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(
            stdout.trim(),
            "brain is unreachable, writes are queued locally"
        );
    }
}

fn hook_start(dir: &Path, input: &str) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_brain"))
        .args(["context", "--hook", "--project", "infra"])
        .current_dir(dir)
        .env("HOME", dir)
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("BRAIN_STATE_DIR", dir.join("state"))
        .env("BRAIN_CODE_MAP", "off")
        .env_remove("BRAIN_URL")
        .env_remove("BRAIN_TOKEN")
        .env_remove("BRAIN_PROJECT")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "status {}\nstdout {stdout}\nstderr {stderr}",
        output.status
    );
    stdout
}

#[test]
fn a_compact_start_names_the_session_to_search() {
    let dir = tempfile::tempdir().unwrap();
    let stdout = hook_start(
        dir.path(),
        r#"{"session_id":"abc-123","hook_event_name":"SessionStart","source":"compact"}"#,
    );
    assert!(stdout.contains("abc-123"), "{stdout}");
    assert!(stdout.contains(r#"source: "sessions""#), "{stdout}");
}

#[test]
fn a_normal_start_does_not_name_the_session_to_search() {
    let dir = tempfile::tempdir().unwrap();
    let stdout = hook_start(
        dir.path(),
        r#"{"session_id":"abc-123","hook_event_name":"SessionStart","source":"startup"}"#,
    );
    assert!(!stdout.contains("abc-123"), "{stdout}");
    assert!(!stdout.contains(r#"source: "sessions""#), "{stdout}");
}
