use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use brain::config::edit::{self, NewSource};
use brain::config::obsidian::{self, DailyNotes};
use brain::config::{self, Config, Daily, Scope};
use brain::serve::http::{self, ForgetSourceReq};
use brain::serve::service::{self, Activate};
use brain::store::db::Writer;
use brain::store::sqlite::{self, WriterBusy};
use brain::upkeep::ingest;
use clap::Subcommand;

use super::start::{home, wait_ready};
use super::{Maintenance, maintenance};

#[derive(Subcommand)]
pub(crate) enum SourceAction {
    /// Index a folder of markdown notes, read in place. Writes it to brain.toml and restarts the
    /// background server
    Add {
        /// The folder to index
        path: PathBuf,
        /// The source name, used in search filters and note ids. Default: the folder's name
        #[arg(long)]
        name: Option<String>,
        /// Who may read its notes: global, project, personal or finance
        #[arg(long, default_value = "global", value_parser = parse_scope)]
        scope: Scope,
        /// The files to index: **/*.md for every note, *.md for the top folder only, <folder>/** for
        /// every file in one folder, or the path of one file
        #[arg(long, default_value = "**/*.md")]
        glob: String,
        /// The project of every note in the folder
        #[arg(long)]
        project: Option<String>,
        /// Let the owner edit, create, rename and delete its notes from the web UI
        #[arg(long)]
        writable: bool,
    },
    /// List the sources in brain.toml
    List,
    /// Stop indexing a source: take it out of brain.toml and delete its docs from the index. Its
    /// files stay
    Remove {
        /// Source name, as `brain source list` prints it
        name: String,
    },
}

/// What the server did with the new config
#[derive(PartialEq, Eq)]
enum Applied {
    Restarted,
    /// A server runs that brain did not install, so only its owner can restart it
    RunsOldConfig,
    /// Another process holds the index and no server answers: a job such as ingest, or a stuck server
    Busy,
    NotRunning,
}

fn parse_scope(name: &str) -> Result<Scope, String> {
    Scope::parse_name(name)
        .ok_or_else(|| format!("{name} is not global, project, personal or finance"))
}

pub(crate) fn source(config_path: &Path, action: SourceAction) -> anyhow::Result<()> {
    if !config_path.exists() {
        bail!(
            "no config at {}. Run `brain start` first, or name one with --config",
            config_path.display()
        );
    }
    match action {
        SourceAction::Add {
            path,
            name,
            scope,
            glob,
            project,
            writable,
        } => {
            let path = fs::canonicalize(&path)
                .with_context(|| format!("no folder at {}", path.display()))?;
            if !path.is_dir() {
                bail!("{} is not a folder", path.display());
            }
            let name = name
                .or_else(|| edit::default_name(&path))
                .with_context(|| format!("{} has no name, pass one with --name", path.display()))?;
            let vault = obsidian::detect(&path);
            let new = NewSource {
                name,
                path,
                glob,
                scope,
                project,
                url_template: vault.as_ref().map(|vault| vault.url_template.clone()),
                ui_writable: writable,
            };
            let mut text = edit::add_source(&read(config_path)?, &new)?;
            let daily = vault.and_then(|vault| daily(&mut text, &new, vault.daily));
            edit::write(config_path, &text)?;
            println!(
                "added source {} at {} to {}",
                new.name,
                new.path.display(),
                config_path.display()
            );
            if new.url_template.is_some() {
                println!("it is an Obsidian vault, so each hit links to its note in Obsidian");
            }
            if let Some(daily) = daily {
                println!("{daily}");
            }
            match apply(config_path)?.0 {
                Applied::Restarted => println!("restarted brain, which indexes it now"),
                Applied::RunsOldConfig => {
                    println!("restart `brain serve` to index it");
                }
                Applied::Busy => println!(
                    "another brain process holds the index and no server answered. A server that runs needs a restart to index it"
                ),
                Applied::NotRunning => {
                    println!("brain is not running. `brain start` indexes it");
                }
            }

            Ok(())
        }
        SourceAction::List => {
            print!("{}", table(&config::load(config_path)?));
            Ok(())
        }
        SourceAction::Remove { name } => {
            let text = read(config_path)?;
            edit::write(config_path, &edit::remove_source(&text, &name)?)?;
            println!("removed source {name} from {}", config_path.display());
            // The table is gone, so a second remove cannot finish the job. The error names what can
            match forget(config_path, &name).with_context(|| {
                format!(
                    "brain.toml no longer lists {name}, but its docs are still in the index. Run `brain forget-source {name}` when brain answers"
                )
            })? {
                Some(deleted) => {
                    println!("deleted {deleted} docs of {name} from the index. Its files stay");
                }
                None => println!(
                    "its docs are still in the index. Restart `brain serve` if it runs, then run `brain forget-source {name}`"
                ),
            }

            Ok(())
        }
    }
}

/// Deletes the docs of a source the config no longer lists. None while a server or a job holds the index
fn forget(config_path: &Path, name: &str) -> anyhow::Result<Option<usize>> {
    let (applied, config) = apply(config_path)?;
    if applied == Applied::RunsOldConfig || applied == Applied::Busy {
        return Ok(None);
    }

    let deleted = match maintenance(&config, Writer::open)? {
        Maintenance::Local(writer) => ingest::forget_source(&config, &writer, name)?,
        Maintenance::Server { base, token } => {
            let req = ForgetSourceReq {
                name: name.to_string(),
            };
            http::remote_admin(&base, &token, "forget-source", &req)?
        }
    };
    Ok(Some(deleted))
}

/// Sets `[daily]` from the vault's daily notes when capture may write to it. Returns what to tell the owner
fn daily(text: &mut String, new: &NewSource, notes: DailyNotes) -> Option<String> {
    let found = match notes {
        DailyNotes::Unset => return None,
        _ if !new.ui_writable => {
            return Some(
                "its daily notes are not set in [daily], since capture cannot write to a read-only source. Add it with --writable for that"
                    .to_string(),
            );
        }
        DailyNotes::Unsupported(why) => {
            return Some(format!("[daily] is left as it is: {why}"));
        }
        DailyNotes::Found {
            folder,
            format,
            template,
        } => (folder, format, template),
    };
    let (folder, format, template) = found;
    // Capture writes only a file the source indexes
    let note = format!("{folder}/{format}");
    if !new.holds(&note) {
        return Some(format!(
            "[daily] is left as it is: the glob {} leaves out its daily notes in {folder}",
            new.glob
        ));
    }

    let daily = Daily {
        folder: format!("{}/{folder}", new.name),
        extra_folders: Vec::new(),
        format,
        template: template.map(|template| format!("{}/{template}", new.name)),
    };
    match edit::set_daily(text, &daily) {
        Ok(Some(next)) => {
            *text = next;
            Some(format!(
                "[daily] now names its daily notes, {}/{}",
                daily.folder, daily.format
            ))
        }
        Ok(None) => Some("[daily] is already set and stays as it is".to_string()),
        Err(err) => Some(format!("[daily] is left as it is: {err:#}")),
    }
}

fn read(config_path: &Path) -> anyhow::Result<String> {
    fs::read_to_string(config_path).with_context(|| format!("read {}", config_path.display()))
}

/// The server reads brain.toml once at start, so a change needs a restart. brain restarts only the
/// service `brain start` installed for this config
fn apply(config_path: &Path) -> anyhow::Result<(Applied, Config)> {
    let config = config::load(config_path)?;
    let home = home()?;
    if http::live_local_server(&config).is_none() {
        match sqlite::lock_writer(&config.index_db()) {
            Ok(_free) => return Ok((Applied::NotRunning, config)),
            Err(err) if err.downcast_ref::<WriterBusy>().is_none() => return Err(err),
            // A server that is still starting holds the writer and may have read the old config
            Err(_busy) => {
                if wait_ready(&config, &home).is_err() {
                    return Ok((Applied::Busy, config));
                }
            }
        }
    }

    let real = fs::canonicalize(config_path)
        .with_context(|| format!("resolve {}", config_path.display()))?;
    if !service::restart(&home, &real, Activate::Now)? {
        return Ok((Applied::RunsOldConfig, config));
    }

    wait_ready(&config, &home)?;
    Ok((Applied::Restarted, config))
}

fn table(config: &Config) -> String {
    let name = config
        .sources
        .iter()
        .map(|source| source.name.len())
        .max()
        .unwrap_or_default()
        .max(4);
    let mut lines = vec![format!(
        "{:name$}  {:8}  {:6}  PATH",
        "NAME", "SCOPE", "WRITES"
    )];
    for source in &config.sources {
        let writes = if !source.read_only {
            "agents"
        } else if source.ui_writable {
            "owner"
        } else {
            "none"
        };
        let missing = if source.path.is_dir() {
            ""
        } else {
            " (missing)"
        };
        lines.push(format!(
            "{:name$}  {:8}  {:6}  {}{missing}",
            source.name,
            source.scope.as_str(),
            writes,
            source.path.display()
        ));
    }
    lines.push(String::new());
    lines.join("\n")
}
