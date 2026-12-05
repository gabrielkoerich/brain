use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc::{self, Sender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use brain::client::discover::{self, PROBE_CAP};
use brain::client::setup::AGENTS_LINE;
use brain::serve::http::{self, Server};
use brain::store::db::Writer;
use brain::testing::{BLOCKED, NO_WAIT, warm_up};
use brain::{config, serve::token, upkeep::ingest};

/// A running server with one client, `agent`, and its `brain.toml` on disk
struct Tree {
    dir: tempfile::TempDir,
    base: String,
    token: String,
    _server: Server,
}

fn tree() -> Tree {
    tree_with(Access::Grants)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Access {
    /// An acl file with the grants of `agent`
    Grants,
    /// No acl file, so every token has full access
    Open,
    /// No acl file, and loopback as a trusted network, so the test's own machine needs no token
    TrustedLoopback,
}

fn tree_with(access: Access) -> Tree {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let vault = root.join("vault");
    fs::create_dir_all(&vault).unwrap();
    fs::write(vault.join("note.md"), "---\ntitle: Alpha\n---\n\nalpha\n").unwrap();
    fs::create_dir_all(root.join("data")).unwrap();
    let text = format!(
        r#"
        vault = "{vault}"
        data_dir = "{data}"
        {server}
        [[sources]]
        name = "vault"
        path = "{vault}"
        glob = "**/*.md"
        scope = "global"
        read_only = false
        "#,
        vault = vault.display(),
        data = root.join("data").display(),
        server = if access == Access::TrustedLoopback {
            "[server]\ntrusted_networks = [\"127.0.0.0/8\"]"
        } else {
            ""
        },
    );
    fs::write(root.join("brain.toml"), &text).unwrap();
    let config = config::parse(&text).unwrap();
    ingest::run(&config).unwrap();
    let token = token::add(&config, "agent").unwrap();
    let acl = root.join("acl.toml");
    if access == Access::Grants {
        fs::write(
            &acl,
            "[client.agent]\ngrants = [{ scope = \"*\", perm = \"admin\" }]\n",
        )
        .unwrap();
    }
    let writer = Writer::open(&config).unwrap();
    let server = http::spawn(config, writer, &acl, "127.0.0.1:0".parse().unwrap()).unwrap();
    Tree {
        base: server.base(),
        dir,
        token,
        _server: server,
    }
}

/// A user's machine: a home, and the only folder on its `PATH`
struct Machine {
    dir: tempfile::TempDir,
}

impl Machine {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("home")).unwrap();
        fs::create_dir_all(dir.path().join("bin")).unwrap();
        Self { dir }
    }

    fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }

    fn credentials(&self) -> PathBuf {
        self.dir.path().join("xdg/brain/credentials")
    }

    /// An executable on the machine's `PATH`
    fn binary(&self, name: &str, script: &str) {
        let path = self.dir.path().join("bin").join(name);
        fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A `tailscale` whose `status --json` prints `status` and whose `dns status --json` prints `dns`
    fn tailscale(&self, status: &str, dns: &str) {
        let status_file = self.dir.path().join("status.json");
        let dns_file = self.dir.path().join("dns.json");
        fs::write(&status_file, status).unwrap();
        fs::write(&dns_file, dns).unwrap();
        self.binary(
            "tailscale",
            &format!(
                "if [ \"$1\" = dns ]; then /bin/cat '{}'; else /bin/cat '{}'; fi",
                dns_file.display(),
                status_file.display()
            ),
        );
    }

    /// Runs brain with no terminal: `stdin` is piped in, or the input is empty
    fn brain(&self, args: &[&str], stdin: Option<&str>) -> Output {
        let mut child = Command::new(env!("CARGO_BIN_EXE_brain"))
            .args(args)
            .current_dir(self.home())
            .env("HOME", self.home())
            .env("PATH", self.dir.path().join("bin"))
            .env("XDG_CONFIG_HOME", self.dir.path().join("xdg"))
            .env("BRAIN_STATE_DIR", self.dir.path().join("state"))
            // The names in this machine's own hosts file are not the test's to probe
            .env("BRAIN_HOSTS", self.dir.path().join("hosts"))
            .env_remove("BRAIN_URL")
            .env_remove("BRAIN_TOKEN")
            .env_remove("BRAIN_CONFIG")
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        if let Some(text) = stdin {
            // A run that never reads its input closes the pipe, which is not the test's failure
            let _ = child.stdin.take().unwrap().write_all(text.as_bytes());
        }
        child.wait_with_output().unwrap()
    }

    /// Every file under the home, so a run that must change nothing is compared byte for byte
    fn files(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut files = BTreeMap::new();
        let mut folders = vec![self.home()];
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(&folder).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    folders.push(path);
                } else {
                    files.insert(path.clone(), fs::read(&path).unwrap());
                }
            }
        }
        files
    }
}

/// A TCP port that accepts and never answers, until the guard drops
struct Silent {
    addr: String,
    _stop: Sender<()>,
}

impl Silent {
    fn bind() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let (stop, stopped) = mpsc::channel();
        thread::spawn(move || {
            let mut held = Vec::new();
            let deadline = Instant::now() + BLOCKED;
            while matches!(stopped.try_recv(), Err(TryRecvError::Empty))
                && Instant::now() < deadline
            {
                let Ok((stream, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                };
                held.push(stream);
            }
        });
        Self { addr, _stop: stop }
    }
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// A URL nothing listens on
fn closed() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    format!("http://{}", listener.local_addr().unwrap())
}

#[test]
fn setup_logs_in_checks_the_server_and_sets_up_the_installed_agents() {
    let tree = tree();
    let machine = Machine::new();
    // Claude by its folder, Codex by its binary, opencode and pi are not on this machine
    fs::create_dir_all(machine.home().join(".claude")).unwrap();
    machine.binary("codex", "exit 0");

    let out = machine.brain(
        &["setup", "--url", &format!("{}/", tree.base)],
        Some(&format!("{}\n", tree.token)),
    );
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        stdout(&out),
        format!(
            "claude: set up\ncodex: set up\nopencode: not installed\npi: not installed\ngrok: not installed\ncursor: not installed\nconnected to {} as agent\n",
            tree.base
        )
    );
    assert!(!stdout(&out).contains(&tree.token) && !stderr(&out).contains(&tree.token));

    let credentials = machine.credentials();
    assert_eq!(
        fs::metadata(&credentials).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let saved = fs::read_to_string(&credentials).unwrap();
    assert!(
        saved.contains(&tree.token) && saved.contains(&format!("\"{}\"", tree.base)),
        "{saved}"
    );
    let home = machine.home();
    assert!(
        fs::read_to_string(home.join(".claude.json"))
            .unwrap()
            .contains("\"brain\"")
    );
    assert!(
        fs::read_to_string(home.join(".codex/config.toml"))
            .unwrap()
            .contains("[mcp_servers.brain]")
    );
    assert!(!home.join(".config").exists() && !home.join(".pi").exists());

    // The second run has the login, so it needs no URL and no token, and it changes no file
    let before = machine.files();
    let saved_before = fs::read(&credentials).unwrap();
    let again = machine.brain(&["setup"], None);
    assert!(again.status.success(), "{again:?}");
    assert_eq!(
        stdout(&again),
        format!(
            "claude: already set up\ncodex: already set up\nopencode: not installed\npi: not installed\ngrok: not installed\ncursor: not installed\nconnected to {} as agent\n",
            tree.base
        )
    );
    assert_eq!(machine.files(), before);
    assert_eq!(fs::read(&credentials).unwrap(), saved_before);
}

#[test]
fn a_token_the_server_does_not_know_saves_nothing_and_changes_no_agent() {
    let tree = tree();
    let machine = Machine::new();
    fs::create_dir_all(machine.home().join(".claude")).unwrap();
    let before = machine.files();

    let out = machine.brain(&["setup", "--url", &tree.base], Some("not-a-token\n"));
    assert!(!out.status.success(), "{out:?}");
    assert_eq!(stdout(&out), "");
    let err = stderr(&out);
    assert!(
        err.contains(&format!("{} refused the token", tree.base)),
        "{err}"
    );
    assert!(!err.contains("not-a-token"), "{err}");
    assert!(!machine.credentials().exists());
    assert_eq!(machine.files(), before);
}

#[test]
fn a_token_of_several_lines_is_refused_as_a_token_and_never_blamed_on_the_url() {
    let tree = tree();
    let machine = Machine::new();
    fs::create_dir_all(machine.home().join(".claude")).unwrap();
    let before = machine.files();

    let out = machine.brain(
        &["setup", "--url", &tree.base],
        Some("[toolchain]\nchannel = \"1.100.0\"\n"),
    );
    assert!(!out.status.success(), "{out:?}");
    assert_eq!(stdout(&out), "");
    let err = stderr(&out);
    assert!(err.contains("that is not a brain token"), "{err}");
    assert!(!err.contains("is not an address"), "{err}");
    assert!(!machine.credentials().exists());
    assert_eq!(machine.files(), before);
}

#[test]
fn a_server_that_cannot_be_reached_fails_within_the_bound_and_changes_nothing() {
    let machine = Machine::new();
    fs::create_dir_all(machine.home().join(".claude")).unwrap();
    let before = machine.files();
    let url = closed();

    let start = Instant::now();
    let out = machine.brain(&["setup", "--url", &url], Some("some-token\n"));
    assert!(
        start.elapsed() < NO_WAIT,
        "setup waited {:?} on a port nothing listens on",
        start.elapsed()
    );
    assert!(!out.status.success(), "{out:?}");
    assert_eq!(stdout(&out), "");
    let err = stderr(&out);
    assert!(
        err.contains(&format!("cannot reach {url} from this machine")),
        "{err}"
    );
    assert!(!machine.credentials().exists());
    assert_eq!(machine.files(), before);
}

#[test]
fn a_saved_login_the_server_refuses_is_reported_and_kept() {
    let tree = tree();
    let machine = Machine::new();
    fs::create_dir_all(machine.home().join(".claude")).unwrap();
    let login = machine.brain(&["login", "--url", &tree.base], Some("stale-token\n"));
    assert!(login.status.success(), "{login:?}");
    assert_eq!(
        stdout(&login),
        format!("saved {}\n", machine.credentials().display())
    );
    let saved = fs::read(machine.credentials()).unwrap();
    let before = machine.files();

    let out = machine.brain(&["setup"], None);
    assert!(!out.status.success(), "{out:?}");
    assert_eq!(stdout(&out), "");
    let err = stderr(&out);
    assert!(
        err.contains("refused the token") && err.contains("already on this machine"),
        "{err}"
    );
    assert_eq!(fs::read(machine.credentials()).unwrap(), saved);
    assert_eq!(machine.files(), before);
}

#[test]
fn one_agent_that_fails_is_reported_and_the_others_are_still_set_up() {
    let tree = tree();
    let machine = Machine::new();
    let home = machine.home();
    fs::create_dir_all(home.join(".claude")).unwrap();
    fs::create_dir_all(home.join(".config/opencode")).unwrap();
    fs::create_dir_all(home.join(".pi/agent")).unwrap();
    fs::write(home.join(".config/opencode/opencode.json"), "{ // mine").unwrap();

    let out = machine.brain(&["setup", "--url", &tree.base], Some(&tree.token));
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let text = stdout(&out);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 7, "{text}");
    assert_eq!(lines[0], "claude: set up");
    assert_eq!(lines[1], "codex: not installed");
    assert!(
        lines[2].starts_with("opencode: failed: ") && lines[2].contains("is not valid JSON"),
        "{text}"
    );
    assert_eq!(lines[3], "pi: set up");
    assert_eq!(lines[4], "grok: not installed");
    assert_eq!(lines[5], "cursor: not installed");
    assert_eq!(lines[6], format!("connected to {} as agent", tree.base));
    assert!(stderr(&out).contains("setup failed for opencode"));
    assert_eq!(
        fs::read_to_string(home.join(".config/opencode/opencode.json")).unwrap(),
        "{ // mine"
    );
    assert!(home.join(".pi/agent/mcp.json").exists());
}

#[test]
fn with_no_login_no_tailnet_and_no_terminal_setup_names_the_two_ways() {
    let machine = Machine::new();
    fs::create_dir_all(machine.home().join(".claude")).unwrap();
    let before = machine.files();

    let out = machine.brain(&["setup"], None);
    assert!(!out.status.success(), "{out:?}");
    assert_eq!(stdout(&out), "");
    let err = stderr(&out);
    assert!(
        err.contains("brain setup --url <URL>") && err.contains("in a terminal"),
        "{err}"
    );
    assert_eq!(machine.files(), before);

    // A server that asks for a token, and nothing on stdin, has no token to send
    let tree = tree();
    let out = machine.brain(&["setup", "--url", &tree.base], None);
    assert!(!out.status.success(), "{out:?}");
    assert_eq!(stdout(&out), "");
    assert!(
        stderr(&out).contains(
            "no token given. Pipe a token to `brain setup --url <URL>`, or run `brain setup` in a terminal"
        ),
        "{out:?}"
    );
    assert!(!machine.credentials().exists());
    assert_eq!(machine.files(), before);

    // A server that does not answer is named as that before any token is asked for
    let out = machine.brain(&["setup", "--url", "http://127.0.0.1:1"], None);
    assert!(!out.status.success(), "{out:?}");
    let err = stderr(&out);
    assert!(
        err.contains("cannot reach http://127.0.0.1:1 from this machine")
            && err.contains("Nothing was saved or changed"),
        "{err}"
    );
    assert!(!machine.credentials().exists());
}

#[test]
fn on_a_trusted_network_setup_asks_for_nothing_and_saves_a_login_with_no_token() {
    let tree = tree_with(Access::TrustedLoopback);
    let machine = Machine::new();
    fs::create_dir_all(machine.home().join(".claude")).unwrap();

    // No terminal and an empty input: nothing is typed and nothing is piped
    let out = machine.brain(&["setup", "--url", &tree.base], None);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        stdout(&out),
        format!(
            "claude: set up\ncodex: not installed\nopencode: not installed\npi: not installed\ngrok: not installed\ncursor: not installed\nconnected to {} as net:127.0.0.1\n",
            tree.base
        )
    );
    let credentials = machine.credentials();
    assert_eq!(
        fs::metadata(&credentials).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::read_to_string(&credentials).unwrap(),
        format!("url = \"{}\"\n", tree.base)
    );
    assert!(
        fs::read_to_string(machine.home().join(".claude.json"))
            .unwrap()
            .contains("\"brain\"")
    );

    // The second run has the login, asks the server again and changes no file
    let before = machine.files();
    let saved_before = fs::read(&credentials).unwrap();
    for args in [&["setup"][..], &["setup", "--url", &tree.base]] {
        let again = machine.brain(args, None);
        assert!(again.status.success(), "{again:?}");
        assert_eq!(
            stdout(&again),
            format!(
                "claude: already set up\ncodex: not installed\nopencode: not installed\npi: not installed\ngrok: not installed\ncursor: not installed\nconnected to {} as net:127.0.0.1\n",
                tree.base
            )
        );
        assert_eq!(machine.files(), before);
        assert_eq!(fs::read(&credentials).unwrap(), saved_before);
    }

    // The login with no token reads and writes
    let found = machine.brain(&["search", "alpha"], None);
    assert!(found.status.success(), "{found:?}");
    assert!(stdout(&found).contains("note.md"), "{found:?}");
    let got = machine.brain(&["context", "--project", "shop"], None);
    assert!(got.status.success(), "{got:?}");
    let wrote = machine.brain(
        &[
            "remember",
            "--name",
            "trusted-write",
            "--body",
            "trustedwriteword lives here",
            "--wait",
        ],
        None,
    );
    assert!(wrote.status.success(), "{wrote:?}");
    assert!(stdout(&wrote).contains("trusted-write"), "{wrote:?}");
    let written = fs::read_dir(tree.dir.path().join("vault"))
        .unwrap()
        .flatten()
        .any(|entry| entry.path().is_dir());
    assert!(written, "the write did not reach the server's vault");
}

#[test]
fn a_saved_login_with_no_token_is_reported_once_the_server_asks_for_one() {
    let trusted = tree_with(Access::TrustedLoopback);
    let machine = Machine::new();
    fs::create_dir_all(machine.home().join(".claude")).unwrap();

    // `brain login` with nothing on stdin saves the URL alone when the server takes this machine
    let login = machine.brain(&["login", "--url", &trusted.base], None);
    assert!(login.status.success(), "{login:?}");
    assert_eq!(
        fs::read_to_string(machine.credentials()).unwrap(),
        format!("url = \"{}\"\n", trusted.base)
    );

    // Against a server that asks for a token it fails as it did, and keeps the login
    let asks = tree();
    let saved = fs::read(machine.credentials()).unwrap();
    for stdin in [None, Some("\n")] {
        let login = machine.brain(&["login", "--url", &asks.base], stdin);
        assert!(!login.status.success(), "{login:?}");
        assert!(stderr(&login).contains("no token on stdin"), "{login:?}");
        assert_eq!(fs::read(machine.credentials()).unwrap(), saved);
    }
    let dead = machine.brain(&["login", "--url", "http://127.0.0.1:1"], None);
    assert!(stderr(&dead).contains("no token on stdin"), "{dead:?}");

    // A read with no token says what the server asks for
    let machine = Machine::new();
    fs::create_dir_all(machine.credentials().parent().unwrap()).unwrap();
    fs::write(machine.credentials(), format!("url = \"{}\"\n", asks.base)).unwrap();
    fs::set_permissions(machine.credentials(), fs::Permissions::from_mode(0o600)).unwrap();
    let found = machine.brain(&["search", "alpha"], None);
    assert!(!found.status.success(), "{found:?}");
    let err = stderr(&found);
    assert!(
        err.contains("this machine has no token") && err.contains("brain login --url"),
        "{err}"
    );
    // Setup with that login and no terminal names the missing token and changes nothing
    let saved = fs::read(machine.credentials()).unwrap();
    let out = machine.brain(&["setup"], None);
    assert!(!out.status.success(), "{out:?}");
    assert!(stderr(&out).contains("no token given"), "{out:?}");
    assert_eq!(fs::read(machine.credentials()).unwrap(), saved);
}

#[test]
fn tailnet_devices_that_do_not_answer_end_the_search_within_the_bound() {
    let silent = Silent::bind();
    let other = Silent::bind();
    let machine = Machine::new();
    // Local listeners that never answer, so this machine's Tailscale, DNS and network are not probed
    machine.tailscale(
        &format!(
            r#"{{"Self":{{"DNSName":"{}.","Online":true}},"Peer":{{"nodekey:a":{{"DNSName":"{}.","Online":true}}}}}}"#,
            silent.addr, other.addr
        ),
        "{}",
    );

    warm_up(Path::new(env!("CARGO_BIN_EXE_brain")));
    let start = Instant::now();
    let out = machine.brain(&["setup"], None);
    assert!(
        start.elapsed() < NO_WAIT,
        "setup waited {:?} on tailnet devices that do not answer, past the {PROBE_CAP:?} cap",
        start.elapsed()
    );
    assert!(!out.status.success(), "{out:?}");
    assert_eq!(stdout(&out), "");
    let err = stderr(&out);
    assert!(err.contains("no brain server found"), "{err}");
    assert!(err.contains("brain setup --url <URL>"), "{err}");
}

#[test]
fn the_probe_takes_a_real_servers_health_as_brain() {
    let tree = tree();
    let groups = vec![vec![closed(), tree.base.clone()], vec![closed()]];
    assert_eq!(discover::probe(&groups, PROBE_CAP), vec![tree.base]);
}

#[test]
fn a_real_server_reached_under_two_names_is_one_server() {
    let tree = tree();
    let by_name = tree.base.replace("127.0.0.1", "localhost");
    let groups = vec![vec![tree.base.clone()], vec![by_name]];
    assert_eq!(discover::probe(&groups, PROBE_CAP), vec![tree.base]);
}

#[test]
fn on_the_servers_own_host_setup_uses_the_server_beside_it_and_saves_a_token_for_the_agents() {
    let tree = tree_with(Access::Open);
    let machine = Machine::new();
    fs::create_dir_all(machine.home().join(".claude")).unwrap();
    let config = tree.dir.path().join("brain.toml");

    let out = machine.brain(&["--config", config.to_str().unwrap(), "setup"], None);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        stdout(&out),
        format!(
            "claude: set up\ncodex: not installed\nopencode: not installed\npi: not installed\ngrok: not installed\ncursor: not installed\nconnected to {} as agents\n",
            tree.base
        )
    );
    // The token in server.json is new at each start, so setup saves a token of its own
    let saved = fs::read_to_string(machine.credentials()).unwrap();
    assert!(saved.contains(&tree.base), "{saved}");

    let again = machine.brain(&["setup"], None);
    assert!(again.status.success(), "{again:?}");
    assert!(
        stdout(&again).ends_with(&format!("connected to {} as agents\n", tree.base)),
        "{again:?}"
    );
}

#[test]
fn on_the_servers_own_host_an_acl_that_does_not_list_the_agents_saves_no_login() {
    let tree = tree();
    let machine = Machine::new();
    let config = tree.dir.path().join("brain.toml");

    let out = machine.brain(&["--config", config.to_str().unwrap(), "setup"], None);
    assert!(out.status.success(), "{out:?}");
    assert!(
        stdout(&out).ends_with(&format!("connected to {} as local\n", tree.base)),
        "{out:?}"
    );
    assert!(!machine.credentials().exists());
    assert!(stderr(&out).contains("gives `agents` no access"), "{out:?}");
}

#[test]
fn setup_with_an_agent_does_what_it_did_and_takes_no_url() {
    let machine = Machine::new();
    let out = machine.brain(&["setup", "claude"], None);
    assert!(out.status.success(), "{out:?}");
    let text = stdout(&out);
    let home = machine.home();
    assert!(
        text.starts_with(&format!(
            "added MCP server in {}\n",
            home.join(".claude.json").display()
        )),
        "{text}"
    );
    assert_eq!(text.lines().filter(|l| l.starts_with("added ")).count(), 5);
    assert!(text.contains("No URL and token yet."), "{text}");
    assert!(
        text.ends_with(&format!(
            "Add this line to the global AGENTS.md:\n{AGENTS_LINE}\n"
        )),
        "{text}"
    );

    let again = machine.brain(&["setup", "claude"], None);
    assert!(again.status.success(), "{again:?}");
    assert_eq!(
        stdout(&again)
            .lines()
            .filter(|l| l.starts_with("kept "))
            .count(),
        5
    );

    let refused = machine.brain(&["setup", "claude", "--url", "http://127.0.0.1:1"], None);
    assert_eq!(refused.status.code(), Some(2), "{refused:?}");
    let refused = machine.brain(&["setup", "claude", "--yes"], None);
    assert_eq!(refused.status.code(), Some(2), "{refused:?}");
    // `--yes` agrees to a server that was found, and finds none by itself
    let none = machine.brain(&["setup", "--yes"], None);
    assert!(stderr(&none).contains("no brain server found"), "{none:?}");
}
