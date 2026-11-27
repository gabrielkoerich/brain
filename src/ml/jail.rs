//! The commands and agents that evals and benchmarks start run in sandbox-jail, never on the host

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Result, anyhow, bail};
use sandbox_jail::{Access, Backend, Error, Policy, Sandbox, known};

/// The sandbox this host starts, or an error that names why none starts
pub fn backend(what: &str) -> Result<Backend> {
    refuse(what, Backend::detect())
}

/// Turns a failed detect into the refusal, so a test can hand it any cause
pub fn refuse(what: &str, detected: Result<Backend, Error>) -> Result<Backend> {
    detected.map_err(|err| anyhow!("{what} runs only in a sandbox, and none starts here: {err}"))
}

pub fn home() -> Result<PathBuf> {
    env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("HOME is not set, so the credentials to hide are unknown"))
}

/**
 * What every sandboxed command shares: the temp dirs writable, nothing else written, the
 * credentials in `home` and `~/.gnupg` hidden, signals and terminals its own, no Apple events, and
 * no mach service past the basic ones, so securityd and the keychain stay out of reach
 **/
fn base(home: &Path, writable: Vec<PathBuf>) -> Policy {
    Policy {
        // The list names macOS's /private dirs on Linux too, and bwrap refuses to bind a missing path
        writable: writable
            .into_iter()
            .chain(known::temp_dirs().into_iter().filter(|dir| dir.exists()))
            .collect(),
        hidden: known::credentials(home)
            .into_iter()
            .chain([home.join(".gnupg")])
            .collect(),
        own_signals: true,
        own_terminals: true,
        apple_events: false,
        mach_services: Access::Only(
            known::BASIC_MACH_SERVICES
                .iter()
                .map(|name| (*name).to_owned())
                .collect(),
        ),
        ..Policy::default()
    }
}

/**
 * Under Seatbelt, `launchctl` starts a job outside the sandbox and a setuid binary runs as root, so
 * neither may run. bwrap refuses `no_exec` and already drops setuid, so its policy stays as is
 **/
pub fn for_backend(backend: Backend, mut policy: Policy) -> Policy {
    if backend == Backend::Seatbelt {
        policy.no_exec.push(known::LAUNCHCTL.into());
        policy
            .no_exec
            .extend(known::setuid_binaries().iter().cloned());
    }

    policy
}

/**
 * The eval's own cargo home and bun cache under `cache`. Cargo trusts an extracted crate in
 * `~/.cargo/registry/src` without a new checksum, so a crate edited in the owner's cache would run
 * on the next host build. The owner's caches stay read-only
 **/
pub fn cache_env(cache: &Path) -> [(&'static str, PathBuf); 2] {
    [
        ("CARGO_HOME", cache.join("cargo")),
        ("BUN_INSTALL_CACHE_DIR", cache.join("bun")),
    ]
}

/// A code map eval check, which runs the repo's tests on the agent's tree: the tree, the build output and the eval's caches writable
pub fn check_policy(home: &Path, tree: &Path, target: Option<&Path>, cache: &Path) -> Policy {
    let writable = [tree.to_path_buf()]
        .into_iter()
        .chain(target.map(Path::to_path_buf))
        .chain(cache_env(cache).into_iter().map(|(_, dir)| dir))
        .collect();
    base(home, writable)
}

/// Claude Code's session data. Its settings, hooks, skills and `~/.claude.json` stay read-only, since the host runs them later
pub const CLAUDE_SESSION_DIRS: [&str; 8] = [
    "projects",
    "todos",
    "shell-snapshots",
    "session-env",
    "sessions",
    "file-history",
    "debug",
    "statsig",
];

/// A code map eval agent: the check's paths, and Claude Code's session data
pub fn agent_policy(home: &Path, tree: &Path, target: Option<&Path>, cache: &Path) -> Policy {
    let mut policy = check_policy(home, tree, target, cache);
    policy.writable.extend(
        CLAUDE_SESSION_DIRS
            .iter()
            .map(|dir| home.join(".claude").join(dir))
            .filter(|path| path.exists()),
    );
    policy
}

/// A policy and the device nodes the sandbox binds, until sandbox-jail#5 adds a `devices` field to `Policy`
pub struct WithDevices {
    pub policy: Policy,
    pub devices: Vec<PathBuf>,
}

/**
 * `brain models bench` in a child brain: the model cache read-only, as everything else, no network,
 * and the NVIDIA nodes in `dev`, so CUDA runs inside bwrap. ONNX Runtime's CUDA libraries stay
 * readable, wherever `LD_LIBRARY_PATH` or `ORT_LIB_LOCATION` puts them, since nothing outside the
 * credentials is hidden
 **/
pub fn bench_policy(home: &Path, dev: &Path) -> WithDevices {
    WithDevices {
        policy: Policy {
            network: false,
            ..base(home, vec![])
        },
        devices: nvidia_devices(dev),
    }
}

/// The NVIDIA driver's nodes in `dev`: the cards, `nvidiactl`, `nvidia-uvm` and the `nvidia-caps` folder
pub fn nvidia_devices(dev: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dev) else {
        return Vec::new();
    };
    let mut nodes: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("nvidia"))
        .map(|entry| dev.join(entry.file_name()))
        .collect();
    nodes.sort();
    nodes
}

/// `program` in a sandbox under `policy`, with every environment variable that may hold a credential removed but `keep`
pub fn command(
    backend: Backend,
    policy: Policy,
    program: impl AsRef<OsStr>,
    keep: &[&str],
) -> Result<Command> {
    command_with_devices(
        backend,
        WithDevices {
            policy,
            devices: Vec::new(),
        },
        program,
        keep,
    )
}

/// `command`, and under bwrap each device node bound read-write. Seatbelt leaves `/dev` as the host has it
pub fn command_with_devices(
    backend: Backend,
    jailed: WithDevices,
    program: impl AsRef<OsStr>,
    keep: &[&str],
) -> Result<Command> {
    let sandbox = Sandbox::new(backend, for_backend(backend, jailed.policy))
        .map_err(|err| anyhow!("sandbox policy: {err}"))?;
    let argv = if backend == Backend::Bwrap {
        bind_devices(sandbox.argv(), &jailed.devices)
    } else {
        sandbox.argv().to_vec()
    };
    let Some((first, rest)) = argv.split_first() else {
        bail!("the sandbox gave no program to run");
    };
    let mut cmd = Command::new(first);
    cmd.args(rest).arg(program);
    for (name, _) in env::vars_os() {
        if let Some(name) = name.to_str()
            && known::secret_env(name)
            && !keep.contains(&name)
        {
            cmd.env_remove(name);
        }
    }
    Ok(cmd)
}

/// bwrap's arguments with a `--dev-bind` for each node before the closing `--`, after its fresh `/dev`
fn bind_devices(argv: &[OsString], devices: &[PathBuf]) -> Vec<OsString> {
    let (head, end) = match argv.split_last() {
        Some((last, head)) if last == "--" => (head, Some(last)),
        _ => (argv, None),
    };
    let binds = devices
        .iter()
        .flat_map(|node| [OsString::from("--dev-bind"), node.into(), node.into()]);
    head.iter()
        .cloned()
        .chain(binds)
        .chain(end.cloned())
        .collect()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn a_missing_backend_refuses_and_names_the_cause() {
        let err = refuse("brain models bench", Err(Error::Nested)).unwrap_err();
        let text = err.to_string();
        assert!(
            text.contains("brain models bench runs only in a sandbox"),
            "{text}"
        );
        assert!(text.contains("inside another one"), "{text}");
        let err = refuse(
            "brain eval codemap",
            Err(Error::Unavailable("bubblewrap is missing".into())),
        )
        .unwrap_err();
        assert!(err.to_string().contains("bubblewrap is missing"), "{err}");
    }

    #[test]
    fn every_temp_dir_a_policy_binds_exists() {
        let home = tempfile::tempdir().unwrap();
        let missing: Vec<_> = base(home.path(), vec![])
            .writable
            .into_iter()
            .filter(|dir| !dir.exists())
            .collect();
        assert!(missing.is_empty(), "bwrap refuses these: {missing:?}");
    }

    #[test]
    fn every_policy_hides_the_credentials_and_writes_no_home() {
        let home = tempfile::tempdir().unwrap();
        let tree = home.path().join("tree");
        let cache = home.path().join("eval-state/cache");
        for policy in [
            agent_policy(home.path(), &tree, None, &cache),
            check_policy(home.path(), &tree, None, &cache),
            bench_policy(home.path(), home.path()).policy,
        ] {
            assert!(policy.hidden.contains(&home.path().join(".ssh")));
            assert!(policy.hidden.contains(&home.path().join(".gnupg")));
            assert!(!policy.apple_events, "Apple events start processes outside");
            let Access::Only(mach) = &policy.mach_services else {
                panic!("every mach service is open, securityd too");
            };
            assert!(!mach.iter().any(|name| name.contains("securityd")));
            let sealed = for_backend(Backend::Seatbelt, policy.clone());
            assert!(sealed.no_exec.contains(&PathBuf::from(known::LAUNCHCTL)));
            assert_eq!(
                for_backend(Backend::Bwrap, policy.clone()).no_exec,
                Vec::<PathBuf>::new()
            );
            assert!(!policy.writable.iter().any(|p| p == home.path()));
            assert!(policy.own_signals && policy.own_terminals);
        }

        let claude = home.path().join(".claude");
        for dir in ["projects", "hooks"] {
            fs::create_dir_all(claude.join(dir)).unwrap();
        }
        let agent = agent_policy(home.path(), &tree, None, &cache);
        assert!(
            agent.writable.contains(&claude.join("projects")),
            "session data writes"
        );
        assert!(
            !agent.writable.iter().any(|p| p == &claude
                || p == &claude.join("hooks")
                || p == &claude.join("settings.json")
                || p == &home.path().join(".claude.json")),
            "settings, hooks and .claude.json stay read-only: {:?}",
            agent.writable
        );
        assert!(!bench_policy(home.path(), home.path()).policy.network);
    }

    #[test]
    fn the_bench_binds_the_nvidia_nodes_that_exist_and_none_on_a_host_without_them() {
        let home = tempfile::tempdir().unwrap();
        let dev = tempfile::tempdir().unwrap();
        assert_eq!(
            bench_policy(home.path(), dev.path()).devices,
            Vec::<PathBuf>::new()
        );
        assert_eq!(
            bench_policy(home.path(), &dev.path().join("missing")).devices,
            Vec::<PathBuf>::new()
        );

        for node in ["nvidia0", "nvidiactl", "nvidia-uvm", "null", "nvme0n1"] {
            fs::write(dev.path().join(node), "").unwrap();
        }
        fs::create_dir(dev.path().join("nvidia-caps")).unwrap();
        let nodes =
            ["nvidia-caps", "nvidia-uvm", "nvidia0", "nvidiactl"].map(|n| dev.path().join(n));
        assert_eq!(bench_policy(home.path(), dev.path()).devices, nodes);

        let argv: Vec<OsString> = ["bwrap", "--dev", "/dev", "--unshare-net", "--"]
            .map(OsString::from)
            .to_vec();
        let bound = bind_devices(&argv, &nodes[2..]);
        let card = nodes[2].as_os_str();
        let at = bound.iter().position(|arg| arg == "--dev-bind").unwrap();
        assert!(
            at > 2,
            "a bind before the fresh /dev is hidden by it: {bound:?}"
        );
        assert_eq!(&bound[at + 1..at + 3], [card, card]);
        assert_eq!(
            bound.last().map(OsString::as_os_str),
            Some(OsStr::new("--"))
        );
        assert_eq!(bound.len(), argv.len() + 6);
        assert_eq!(bind_devices(&argv, &[]), argv);
    }

    #[test]
    fn the_eval_never_writes_the_owners_cargo_or_bun_caches() {
        let home = tempfile::tempdir().unwrap();
        for dir in [
            ".cargo/registry/src",
            ".cargo/git",
            ".cargo/.package-cache",
            ".bun/install/cache",
        ] {
            fs::create_dir_all(home.path().join(dir)).unwrap();
        }
        let tree = home.path().join("tree");
        let cache = home.path().join("eval-state/cache");
        for policy in [
            agent_policy(home.path(), &tree, None, &cache),
            check_policy(home.path(), &tree, None, &cache),
        ] {
            assert!(
                !policy
                    .writable
                    .iter()
                    .any(|p| p.starts_with(home.path().join(".cargo"))
                        || p.starts_with(home.path().join(".bun"))),
                "a crate edited in the owner's cache runs on the next host build: {:?}",
                policy.writable
            );
            for (_, dir) in cache_env(&cache) {
                assert!(policy.writable.contains(&dir), "{dir:?}");
            }
        }
    }
}
