use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use brain::config::{self, Config};
use brain::serve::http::{self, LocalServer};
use brain::serve::service::{self, Activate, Service};

const READY_WAIT: Duration = Duration::from_secs(30);

/// The config file: `--config` or `BRAIN_CONFIG`, else brain.toml here, else the one `brain start` writes
pub(crate) fn config_path(explicit: Option<PathBuf>) -> PathBuf {
    let here = PathBuf::from("brain.toml");
    if let Some(path) = explicit {
        return path;
    }
    if here.exists() {
        return here;
    }

    service::default_config_path().unwrap_or(here)
}

/**
 * Writes the default config when there is none at its path, then installs the service and waits
 * for the server to answer. A config named with `--config` must exist, since the owner chose it
 **/
pub(crate) fn start(config_path: &Path, listen: String) -> anyhow::Result<()> {
    let home = home()?;
    if !config_path.exists() {
        if service::default_config_path().as_deref() != Some(config_path) {
            bail!("config {} does not exist", config_path.display());
        }

        let data_dir = service::default_data_dir().context("HOME is not set")?;
        write_new(config_path, &service::default_config(&data_dir))?;
        println!("wrote {}", config_path.display());
    }

    let config = config::load(config_path)?;
    fs::create_dir_all(&config.vault)
        .with_context(|| format!("create {}", config.vault.display()))?;
    let service = Service {
        exe: env::current_exe().context("find the brain binary")?,
        config: fs::canonicalize(config_path)
            .with_context(|| format!("resolve {}", config_path.display()))?,
        listen,
        data_dir: config.data_dir.clone(),
        path: env::var("PATH").unwrap_or_default(),
    };
    let file = service::install(&home, &service, Activate::Now)?;
    println!("installed {}", file.display());

    let local = wait_ready(&config, &home)?;
    println!(
        "brain runs at {}. Run `brain setup` to connect your agents",
        local.url
    );
    Ok(())
}

/// Waits for the server of this config to answer, and names its log when it does not
pub(crate) fn wait_ready(config: &Config, home: &Path) -> anyhow::Result<LocalServer> {
    let deadline = Instant::now() + READY_WAIT;
    while Instant::now() < deadline {
        if let Some(local) = http::live_local_server(config) {
            return Ok(local);
        }

        thread::sleep(Duration::from_millis(500));
    }
    let log = service::log(home).map_or_else(
        || "journalctl --user -u brain".to_string(),
        |log| log.display().to_string(),
    );
    bail!("brain did not answer within 30 s, see {log}")
}

pub(crate) fn stop() -> anyhow::Result<()> {
    match service::uninstall(&home()?, Activate::Now)? {
        Some(file) => println!("stopped brain and removed {}", file.display()),
        None => println!("brain is not installed as a service"),
    }

    Ok(())
}

pub(crate) fn home() -> anyhow::Result<PathBuf> {
    env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .context("HOME is not set")
}

fn write_new(path: &Path, text: &str) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .with_context(|| format!("create {}", path.display()))?;
    file.write_all(text.as_bytes())
        .with_context(|| format!("write {}", path.display()))?;
    file.sync_all()
        .with_context(|| format!("sync {}", path.display()))
}
