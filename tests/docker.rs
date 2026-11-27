use std::io::Read;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use std::{env, fs, process, thread};

fn dockerfile() -> &'static str {
    include_str!("../Dockerfile")
}

#[test]
fn image_is_multistage_slim_and_nonroot() {
    let docker = dockerfile();
    let froms: Vec<_> = docker
        .lines()
        .filter(|line| line.starts_with("FROM "))
        .collect();
    assert!(froms.len() >= 2, "{froms:?}");
    assert!(froms.iter().any(|line| line.contains("-slim")), "{froms:?}");
    assert!(docker.contains("USER 1000:1000"), "{docker}");
    assert!(docker.contains("0.0.0.0:8787"), "{docker}");
    assert!(docker.contains("serve"), "{docker}");
    assert!(docker.contains("libstdc++6"), "{docker}");
    assert!(docker.contains("libgomp1"), "{docker}");
}

#[test]
fn the_image_ships_no_acl_so_a_container_starts_with_full_access() {
    let docker = dockerfile();
    let rules: Vec<_> = docker
        .lines()
        .filter(|line| !line.starts_with('#') && line.contains("acl"))
        .collect();
    assert!(rules.is_empty(), "{rules:?}");
    let compose = example("compose.yml");
    let mounted: Vec<_> = compose
        .lines()
        .filter(|line| !line.trim_start().starts_with('#') && line.contains("acl.toml"))
        .collect();
    assert!(mounted.is_empty(), "{mounted:?}");
}

// The first apt-get install of the runtime stage, since the gpu stage installs only download tools
fn runtime_install() -> &'static str {
    dockerfile()
        .split_once("FROM debian:trixie-slim AS runtime")
        .expect("runtime stage")
        .1
        .lines()
        .find(|line| line.contains("apt-get install"))
        .expect("apt-get install")
}

#[test]
fn the_final_stage_names_the_config_so_exec_needs_no_flag() {
    let last = dockerfile()
        .rsplit_once("\nFROM ")
        .expect("a final stage")
        .1;
    assert!(
        last.lines()
            .any(|line| line == "ENV BRAIN_CONFIG=/etc/brain/brain.toml"),
        "{last}"
    );
}

#[test]
fn runtime_apt_installs_onnx_shared_libs() {
    let install = runtime_install();
    assert!(
        install.contains("libstdc++6"),
        "ONNX Runtime dlopens libstdc++.so.6: {install}"
    );
    assert!(
        install.contains("libgomp1"),
        "ONNX Runtime needs OpenMP: {install}"
    );
}

fn example(path: &str) -> String {
    fs::read_to_string(format!(
        "{}/examples/docker/{path}",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}

#[test]
fn docker_example_is_hardened_and_reachable_only_on_the_tailnet() {
    let compose: serde_yaml::Value = serde_yaml::from_str(&example("compose.yml")).unwrap();
    let services = &compose["services"];
    let brain = &services["brain"];
    assert_eq!(brain["network_mode"], "service:tailscale");
    assert_eq!(brain["read_only"], true);
    assert_eq!(brain["cap_drop"][0], "ALL");
    assert_eq!(brain["user"], "1000:1000");
    assert_eq!(brain["security_opt"][0], "no-new-privileges:true");
    for name in ["brain", "tailscale"] {
        assert!(
            services[name].get("ports").is_none(),
            "{name} publishes a port"
        );
    }
    let image = services["tailscale"]["image"].as_str().unwrap();
    assert!(
        image.starts_with("tailscale/tailscale:v1."),
        "{image} is not pinned"
    );
    let volumes = brain["volumes"].as_sequence().unwrap();
    assert!(
        volumes
            .iter()
            .any(|v| v.as_str().unwrap().ends_with(":/notes:ro")),
        "{volumes:?}"
    );

    let serve: serde_json::Value = serde_json::from_str(&example("serve.json")).unwrap();
    assert!(
        serve.to_string().contains("http://127.0.0.1:8787"),
        "{serve}"
    );

    let config: toml::Value = toml::from_str(&example("brain.toml")).unwrap();
    let notes = config["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["path"].as_str() == Some("/notes"))
        .expect("a /notes source");
    assert_eq!(notes["read_only"].as_bool(), Some(true));
}

#[test]
fn runtime_installs_git_for_vault_commits() {
    let install = runtime_install();
    assert!(
        install.split_whitespace().any(|word| word == "git"),
        "the writer commits the vault with git: {install}"
    );
}

#[test]
fn runtime_installs_ripgrep_for_decay() {
    let install = runtime_install();
    assert!(
        install.split_whitespace().any(|word| word == "ripgrep"),
        "decay searches repos with rg, and the walk without it is slow: {install}"
    );
}

// The deploy shape: the previous release and this tree on one volume, then a rollback

const PREVIOUS_ENV: &str = "BRAIN_TEST_DOCKER_PREVIOUS";
/// The deploy test runs only with this set to 1, since two release builds outlast `cargo test`'s budget
const OPT_IN_ENV: &str = "BRAIN_TEST_DOCKER";
/// A release build of brain from a cold cache
const BUILD_WAIT: Duration = Duration::from_mins(30);
/// Any other docker command, the model download included
const DOCKER_WAIT: Duration = Duration::from_mins(5);

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(env!("CARGO_MANIFEST_DIR"))
        .args(args)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/**
 * The commit the deploy replaces: `BRAIN_TEST_DOCKER_PREVIOUS` (the commit production runs), else
 * the newest release tag, else origin/main. After a merge origin/main is this tree, so a previous
 * commit with this tree steps back to its first parent and the test always compares two trees
 **/
fn previous_release() -> String {
    let named = env::var(PREVIOUS_ENV)
        .ok()
        .filter(|rev| !rev.trim().is_empty())
        .or_else(|| git(&["describe", "--tags", "--abbrev=0", "--match", "v*", "HEAD"]))
        .or_else(|| git(&["rev-parse", "--verify", "--quiet", "origin/main"]))
        .unwrap_or_else(|| "HEAD".into());
    let mut commit = git(&["rev-parse", "--verify", &format!("{named}^{{commit}}")])
        .unwrap_or_else(|| panic!("{named} is not a commit"));
    let head_tree = git(&["rev-parse", "HEAD^{tree}"]).expect("HEAD has a tree");
    while git(&["rev-parse", &format!("{commit}^{{tree}}")]).as_deref() == Some(&head_tree) {
        commit = git(&["rev-parse", &format!("{commit}~1")])
            .unwrap_or_else(|| panic!("no commit before {named} has another tree"));
    }
    commit
}

/**
 * Runs `command` to its end, or kills it at `wait` and fails the test naming it. The pipes are
 * read on threads, so a full pipe never stalls the child
 **/
fn run_within(command: &mut Command, wait: Duration) -> Output {
    let name = format!("{command:?}");
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|err| panic!("{name}: {err}"));
    let read = |mut pipe: Box<dyn Read + Send>| {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = pipe.read_to_end(&mut bytes);
            let _ = tx.send(bytes);
        });
        rx
    };
    let stdout = read(Box::new(child.stdout.take().expect("stdout")));
    let stderr = read(Box::new(child.stderr.take().expect("stderr")));
    let deadline = Instant::now() + wait;
    let status = loop {
        if let Some(status) = child.try_wait().expect("wait") {
            break status;
        }

        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{name} ran past {wait:?}");
        }

        thread::sleep(Duration::from_millis(100));
    };
    let left = Duration::from_secs(5);
    Output {
        status,
        stdout: stdout.recv_timeout(left).unwrap_or_default(),
        stderr: stderr.recv_timeout(left).unwrap_or_default(),
    }
}

fn docker(args: &[&str]) -> Output {
    docker_within(args, DOCKER_WAIT)
}

fn docker_within(args: &[&str], wait: Duration) -> Output {
    run_within(Command::new("docker").args(args), wait)
}

fn docker_ok(args: &[&str]) -> String {
    docker_ok_within(args, DOCKER_WAIT)
}

fn docker_ok_within(args: &[&str], wait: Duration) -> String {
    let out = docker_within(args, wait);
    assert!(
        out.status.success(),
        "docker {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Removes the containers and the volume of one run, also when the test panics
struct DeployRun {
    name: String,
}

impl Drop for DeployRun {
    fn drop(&mut self) {
        for kind in ["old", "new", "rollback"] {
            let _ = docker(&["rm", "-f", &format!("{}-{kind}", self.name)]);
        }
        let _ = docker(&["volume", "rm", "-f", &self.name]);
    }
}

impl DeployRun {
    fn data(&self) -> String {
        format!("{}:/srv/data/brain", self.name)
    }

    /// Runs a shell in the image against the volume, the way the deploy script copies the index
    fn shell(&self, image: &str, script: &str) {
        docker_ok(&[
            "run",
            "--rm",
            "--user",
            "0:0",
            "-v",
            &self.data(),
            "--entrypoint",
            "sh",
            image,
            "-c",
            script,
        ]);
    }

    /// Starts `image`, waits for `/health`, adds a token and finds the note. Stops it after
    fn serve(&self, kind: &str, image: &str, etc: &Path, notes: &Path) {
        let name = format!("{}-{kind}", self.name);
        let etc = format!("{}:/etc/brain:ro", etc.display());
        let notes = format!("{}:/notes:ro", notes.display());
        docker_ok(&[
            "run",
            "-d",
            "--name",
            &name,
            "-p",
            "127.0.0.1::8787",
            "-v",
            &self.data(),
            "-v",
            &etc,
            "-v",
            &notes,
            image,
        ]);
        let port = docker_ok(&["port", &name, "8787/tcp"]);
        let base = format!("http://{}", port.lines().next().unwrap_or_default());
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(10)))
            .build()
            .into();
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let status = agent
                .get(format!("{base}/health"))
                .call()
                .map(|r| r.status().as_u16());
            if status.is_ok_and(|status| status == 200) {
                break;
            }
            let logs = docker(&["logs", &name]);
            assert!(
                Instant::now() < deadline,
                "{kind}: no /health: {}",
                String::from_utf8_lossy(&logs.stderr)
            );
            thread::sleep(Duration::from_millis(500));
        }
        let token = docker_ok(&[
            "exec",
            &name,
            "brain",
            "--config",
            "/etc/brain/brain.toml",
            "token",
            "add",
            "check",
        ]);
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let body = agent
                .get(format!("{base}/api/search?q=deployword"))
                .header("authorization", &format!("Bearer {token}"))
                .call()
                .ok()
                .and_then(|mut r| r.body_mut().read_to_string().ok())
                .unwrap_or_default();
            if body.contains("notes/deploy.md") {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "{kind}: search found nothing: {body}"
            );
            thread::sleep(Duration::from_millis(500));
        }
        docker_ok(&["stop", "--time", "30", &name]);
    }
}

#[test]
fn the_deploy_test_compares_another_tree() {
    if git(&["rev-parse", "--is-shallow-repository"]).as_deref() == Some("true") {
        eprintln!("skipped: a shallow clone has no commit before HEAD to compare");
        return;
    }
    let previous = previous_release();
    let tree = |rev: &str| git(&["rev-parse", &format!("{rev}^{{tree}}")]);
    assert_ne!(tree(&previous), tree("HEAD"), "{previous}");
}

/**
 * Builds the image of the previous release and of this tree, runs the old one on a volume, the
 * new one on the same volume, then the old one again on the index saved before the new one ran,
 * the way a deploy script deploys and rolls back. It runs with `BRAIN_TEST_DOCKER=1` where
 * `docker info` works, and every docker command has a deadline. `previous_release` picks the old commit
 **/
#[test]
fn the_deploy_and_its_rollback_serve_from_one_volume() {
    if env::var(OPT_IN_ENV).as_deref() != Ok("1") {
        eprintln!("skipped: set {OPT_IN_ENV}=1 to run the deploy test");
        return;
    }

    let docker_works = docker_within(&["info"], Duration::from_secs(30))
        .status
        .success();
    if !docker_works {
        eprintln!("skipped: docker is not available");
        return;
    }

    let previous = previous_release();
    eprintln!("deploy test: {previous} then this tree");
    let root = env!("CARGO_MANIFEST_DIR");
    let run = DeployRun {
        name: format!("brain-deploy-test-{}", process::id()),
    };
    let old = format!("{}:old", run.name);
    let new = format!("{}:new", run.name);
    let mut archive = Command::new("git")
        .args(["-C", root, "archive", "--format=tar", &previous])
        .stdout(Stdio::piped())
        .spawn()
        .expect("git archive");
    let built = run_within(
        Command::new("docker")
            .args(["build", "-q", "-t", &old, "-"])
            .stdin(archive.stdout.take().expect("archive stdout")),
        BUILD_WAIT,
    );
    assert!(
        archive.wait().expect("git archive").success(),
        "archive {previous}"
    );
    assert!(
        built.status.success(),
        "build {previous}: {}",
        String::from_utf8_lossy(&built.stderr)
    );
    docker_ok_within(&["build", "-q", "-t", &new, root], BUILD_WAIT);

    let dir = tempfile::tempdir().unwrap();
    let etc = dir.path().join("etc");
    let notes = dir.path().join("notes");
    fs::create_dir_all(&etc).unwrap();
    fs::create_dir_all(&notes).unwrap();
    fs::write(
        etc.join("brain.toml"),
        example("brain.toml").replace("scope = \"personal\"", "scope = \"global\""),
    )
    .unwrap();
    fs::write(
        etc.join("acl.toml"),
        "[client.check]\ngrants = [{ scope = \"global\", perm = \"read\" }]\n",
    )
    .unwrap();
    fs::write(
        notes.join("deploy.md"),
        "---\ntitle: Deploy\n---\n\ndeployword survives a rollback\n",
    )
    .unwrap();
    docker_ok(&["volume", "create", &run.name]);
    run.shell(&old, "chown 1000:1000 /srv/data/brain");
    // A deploy fetches the models once. Without them the writer waits on the download, not the notes
    docker_ok(&["run", "--rm", "-v", &run.data(), &old, "models", "fetch"]);

    run.serve("old", &old, &etc, &notes);
    run.shell(
        &old,
        "cd /srv/data/brain && cp index.db index.db.saved && cp personal.db personal.db.saved",
    );
    run.serve("new", &new, &etc, &notes);
    // A WAL left by the new binary would replay onto the old index, so it goes with the restore
    run.shell(
        &old,
        "cd /srv/data/brain && rm -f index.db-wal index.db-shm personal.db-wal personal.db-shm \
         && cp index.db.saved index.db && cp personal.db.saved personal.db \
         && chown 1000:1000 index.db personal.db",
    );
    run.serve("rollback", &old, &etc, &notes);
}
