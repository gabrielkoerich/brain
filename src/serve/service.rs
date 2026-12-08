//! The service that keeps `brain serve` running: a `LaunchAgent` on macOS, a systemd user unit on Linux

use std::path::{Path, PathBuf};
use std::process::Command;
use std::{env, fs};

use anyhow::{Context, Result, bail};
use toml::Value;

use crate::vault::session::job::{bootout, load_agent, write_private, xml};

pub const LABEL: &str = "dev.brain.serve";
const UNIT: &str = "brain.service";

/// What the service runs: `exe serve --config config --listen listen` in `data_dir`, with the caller's `PATH`
pub struct Service {
    pub exe: PathBuf,
    pub config: PathBuf,
    pub listen: String,
    pub data_dir: PathBuf,
    pub path: String,
}

/// Whether `install` and `uninstall` tell launchd or systemd, which a test skips
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Activate {
    Now,
    Skip,
}

/// `$XDG_CONFIG_HOME/brain/brain.toml`, or `~/.config/brain/brain.toml`, beside the credentials
pub fn default_config_path() -> Option<PathBuf> {
    Some(xdg("XDG_CONFIG_HOME", ".config")?.join("brain/brain.toml"))
}

/// `$XDG_DATA_HOME/brain`, or `~/.local/share/brain`
pub fn default_data_dir() -> Option<PathBuf> {
    Some(xdg("XDG_DATA_HOME", ".local/share")?.join("brain"))
}

fn xdg(name: &str, under_home: &str) -> Option<PathBuf> {
    if let Some(dir) = env::var_os(name).filter(|dir| !dir.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    let home = env::var_os("HOME").filter(|dir| !dir.is_empty())?;
    Some(PathBuf::from(home).join(under_home))
}

/// The config `brain start` writes when there is none: the vault inside `data_dir` as the one source
pub fn default_config(data_dir: &Path) -> String {
    let quote = |path: &Path| Value::String(path.to_string_lossy().into_owned()).to_string();
    let vault = quote(&data_dir.join("vault"));
    format!(
        "vault = {vault}\ndata_dir = {}\n\n[[sources]]\nname = \"vault\"\npath = {vault}\nglob = \"**/*.md\"\nscope = \"global\"\nread_only = false\n",
        quote(data_dir)
    )
}

/// The service file on this OS
pub fn file(home: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        home.join("Library/LaunchAgents")
            .join(format!("{LABEL}.plist"))
    } else {
        home.join(".config/systemd/user").join(UNIT)
    }
}

/// Where the service writes its log. systemd keeps it in the journal
pub fn log(home: &Path) -> Option<PathBuf> {
    cfg!(target_os = "macos").then(|| home.join("Library/Logs/brain.log"))
}

pub fn plist(service: &Service, home: &Path, log: &Path) -> String {
    let exe = xml(&service.exe.to_string_lossy());
    let config = xml(&service.config.to_string_lossy());
    let listen = xml(&service.listen);
    let data_dir = xml(&service.data_dir.to_string_lossy());
    let home = xml(&home.to_string_lossy());
    let path = xml(&service.path);
    let log = xml(&log.to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{LABEL}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{exe}</string>
    <string>serve</string>
    <string>--config</string>
    <string>{config}</string>
    <string>--listen</string>
    <string>{listen}</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>HOME</key>
    <string>{home}</string>
    <key>PATH</key>
    <string>{path}</string>
  </dict>
  <key>WorkingDirectory</key>
  <string>{data_dir}</string>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>StandardOutPath</key>
  <string>{log}</string>
  <key>StandardErrorPath</key>
  <string>{log}</string>
</dict>
</plist>
"#
    )
}

pub fn unit(service: &Service) -> String {
    let quote = unit_quote;
    format!(
        "[Unit]\nDescription=brain\n\n[Service]\nExecStart={} serve --config {} --listen {}\nWorkingDirectory={}\nEnvironment={}\nRestart=on-failure\n\n[Install]\nWantedBy=default.target\n",
        quote(&service.exe.to_string_lossy()),
        quote(&service.config.to_string_lossy()),
        quote(&service.listen),
        quote(&service.data_dir.to_string_lossy()),
        quote(&format!("PATH={}", service.path)),
    )
}

fn unit_quote(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Writes the service file and starts it, replacing one that runs
pub fn install(home: &Path, service: &Service, activate: Activate) -> Result<PathBuf> {
    let path = file(home);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    if let Some(log) = log(home) {
        if let Some(parent) = log.parent() {
            fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        }
        write_private(&path, plist(service, home, &log).as_bytes())?;
    } else {
        write_private(&path, unit(service).as_bytes())?;
    }
    if activate == Activate::Now {
        if cfg!(target_os = "macos") {
            load_agent(&path)?;
        } else {
            systemctl(&["daemon-reload"])?;
            systemctl(&["enable", UNIT])?;
            systemctl(&["restart", UNIT])?;
        }
    }

    Ok(path)
}

/// Stops the service and removes its file. None when there was no service
pub fn uninstall(home: &Path, activate: Activate) -> Result<Option<PathBuf>> {
    let path = file(home);
    if !path.exists() {
        return Ok(None);
    }

    if activate == Activate::Now {
        if cfg!(target_os = "macos") {
            bootout(&path)?;
        } else {
            let _ = systemctl(&["disable", "--now", UNIT]);
        }
    }
    fs::remove_file(&path).with_context(|| format!("remove {}", path.display()))?;
    if activate == Activate::Now && !cfg!(target_os = "macos") {
        systemctl(&["daemon-reload"])?;
    }

    Ok(Some(path))
}

/// Starts the installed service again, so it reads `config`. False when no service runs that config
pub fn restart(home: &Path, config: &Path, activate: Activate) -> Result<bool> {
    let path = file(home);
    let Ok(text) = fs::read_to_string(&path) else {
        return Ok(false);
    };
    // The whole argument, so brain.toml never matches a service that runs brain.toml.bak
    let config = config.to_string_lossy();
    let argument = if cfg!(target_os = "macos") {
        format!("<string>{}</string>", xml(&config))
    } else {
        format!("--config {} ", unit_quote(&config))
    };
    if !text.contains(&argument) {
        return Ok(false);
    }

    if activate == Activate::Now {
        if cfg!(target_os = "macos") {
            load_agent(&path)?;
        } else {
            systemctl(&["restart", UNIT])?;
        }
    }

    Ok(true)
}

fn systemctl(args: &[&str]) -> Result<()> {
    let status = Command::new("systemctl")
        .arg("--user")
        .args(args)
        .status()
        .context("systemctl --user")?;
    if !status.success() {
        bail!("systemctl --user {} failed", args.join(" "));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::config;

    fn service() -> Service {
        Service {
            exe: PathBuf::from("/opt/brain & co/brain"),
            config: PathBuf::from("/h/.config/brain/brain.toml"),
            listen: "127.0.0.1:8787".into(),
            data_dir: PathBuf::from("/h/.local/share/brain"),
            path: "/usr/bin:/opt/homebrew/bin".into(),
        }
    }

    #[test]
    fn the_default_config_parses_with_the_vault_inside_the_data_dir() {
        let data_dir = Path::new("/h/My \"data\"/brain");
        let config = config::parse(&default_config(data_dir)).unwrap();
        assert_eq!(config.data_dir, data_dir);
        assert_eq!(config.vault, data_dir.join("vault"));
        assert_eq!(config.sources.len(), 1);
        assert_eq!(config.sources[0].name, "vault");
        assert_eq!(config.sources[0].path, config.vault);
    }

    #[test]
    fn restart_takes_only_the_service_that_runs_the_config() {
        let home = tempfile::tempdir().unwrap();
        let config = Path::new("/h/.config/brain/brain.toml");
        assert!(!restart(home.path(), config, Activate::Skip).unwrap());

        install(home.path(), &service(), Activate::Skip).unwrap();
        assert!(restart(home.path(), config, Activate::Skip).unwrap());
        // A path that only holds the config's path, or is held by it, is another config
        for other in [
            "/elsewhere/brain.toml",
            "/h/.config/brain/brain",
            "/.config/brain/brain.toml",
        ] {
            assert!(
                !restart(home.path(), Path::new(other), Activate::Skip).unwrap(),
                "{other}"
            );
        }
    }

    #[test]
    fn the_plist_runs_serve_with_the_config_in_the_data_dir_and_restarts_it() {
        let text = plist(
            &service(),
            Path::new("/h"),
            Path::new("/h/Library/Logs/brain.log"),
        );
        assert!(text.contains("<string>/opt/brain &amp; co/brain</string>\n    <string>serve</string>\n    <string>--config</string>\n    <string>/h/.config/brain/brain.toml</string>\n    <string>--listen</string>\n    <string>127.0.0.1:8787</string>"), "{text}");
        assert!(
            text.contains("<key>WorkingDirectory</key>\n  <string>/h/.local/share/brain</string>"),
            "{text}"
        );
        assert!(
            text.contains("<key>PATH</key>\n    <string>/usr/bin:/opt/homebrew/bin</string>"),
            "{text}"
        );
        assert!(text.contains("<key>KeepAlive</key>\n  <true/>"), "{text}");
    }

    #[test]
    fn the_unit_quotes_each_path() {
        let text = unit(&service());
        assert!(text.contains("ExecStart=\"/opt/brain & co/brain\" serve --config \"/h/.config/brain/brain.toml\" --listen \"127.0.0.1:8787\"\n"), "{text}");
        assert!(
            text.contains("WorkingDirectory=\"/h/.local/share/brain\"\n"),
            "{text}"
        );
        assert!(
            text.contains("Environment=\"PATH=/usr/bin:/opt/homebrew/bin\"\n"),
            "{text}"
        );
    }

    #[test]
    fn install_writes_the_service_owner_only_and_uninstall_removes_it() {
        let home = tempfile::tempdir().unwrap();
        let path = install(home.path(), &service(), Activate::Skip).unwrap();
        assert_eq!(path, file(home.path()));
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(fs::read_to_string(&path).unwrap().contains("serve"));

        assert_eq!(
            uninstall(home.path(), Activate::Skip).unwrap(),
            Some(path.clone())
        );
        assert!(!path.exists());
        assert_eq!(uninstall(home.path(), Activate::Skip).unwrap(), None);
    }
}
