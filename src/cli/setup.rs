use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::{env, io};

use anyhow::{Context, bail};
use brain::client::discover::Consent;
use brain::client::setup::AGENTS_LINE;
use brain::{
    client::{discover, setup},
    config,
    serve::{http, token},
};

use super::credentials;

pub(crate) fn login(url: &str) -> anyhow::Result<()> {
    let mut token = String::new();
    Read::read_to_string(&mut io::stdin(), &mut token).context("read stdin")?;
    let token = token.trim();
    // A server that trusts this machine's network takes it with no token, and the URL alone is the login
    if token.is_empty() && !matches!(setup::whoami(url.trim(), ""), Ok(Some(_))) {
        bail!("no token on stdin");
    }

    let path = credentials::path().context("HOME is not set")?;
    credentials::write(&path, url.trim(), token)?;
    println!("saved {}", path.display());
    Ok(())
}

pub(crate) fn setup(agent: &str, home: Option<PathBuf>) -> anyhow::Result<()> {
    let home = match home {
        Some(home) => home,
        None => PathBuf::from(env::var_os("HOME").context("HOME is not set")?),
    };
    for change in setup::setup(agent, &home)? {
        let verb = if change.added { "added" } else { "kept" };
        println!("{verb} {} in {}", change.what, change.path.display());
    }
    match credentials::resolve() {
        // A URL alone is the login of a machine on a network the server trusts
        Ok((Some(_), _)) => {}
        Ok(_) => println!(
            "No URL and token yet. Set BRAIN_URL and BRAIN_TOKEN, or pipe a token to: brain login --url <url>"
        ),
        Err(err) => println!("Credentials: {err:#}"),
    }
    println!("Add this line to the global AGENTS.md:");
    println!("{AGENTS_LINE}");
    Ok(())
}

/// Where `brain setup` got the server it checks
#[derive(Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// The credentials file or the environment
    Saved,
    /// The `server.json` of the server on this host
    Beside,
    /// `--url`, the tailnet or the terminal, saved once the server takes the token
    New,
}

/**
 * The whole setup of a machine: a login when there is none, one request that proves the server
 * takes the token, then every installed agent. Nothing is saved and no agent config changes
 * before the server answered, and stdout holds only the summary
 **/
pub(crate) fn setup_all(
    config: &Path,
    home: Option<PathBuf>,
    url: Option<String>,
    consent: Consent,
) -> anyhow::Result<()> {
    let home = match home {
        Some(home) => home,
        None => PathBuf::from(env::var_os("HOME").context("HOME is not set")?),
    };
    let (url, token, origin) = connection(config, url, consent)?;
    let mut client = match setup::check(&url, &token) {
        Ok(client) => client,
        Err(err) if origin == Origin::New => bail!("{err}. Nothing was saved or changed"),
        Err(err) => bail!("{err}. This is the login already on this machine, nothing was changed"),
    };
    match origin {
        Origin::New => {
            let path = credentials::path().context("HOME is not set")?;
            credentials::write(&path, &url, &token)?;
        }
        // `brain mcp` reads no server.json, whose token is new at each start, so the agents get their own
        Origin::Beside => {
            let config = config::load(config)?;
            let added = token::add_expiring(&config, AGENTS_CLIENT, None)?;
            if let Ok(agents) = setup::check(&url, &added) {
                let path = credentials::path().context("HOME is not set")?;
                credentials::write(&path, &url, &added)?;
                client = agents;
            } else {
                // An acl.toml that does not list the client gives its token nothing
                token::revoke(&config, AGENTS_CLIENT)?;
                eprintln!(
                    "This is the server's own host, and acl.toml gives `{AGENTS_CLIENT}` no access. List it there, or pipe a token from `brain token add <name>` to `brain setup --url {url}`"
                );
            }
        }
        Origin::Saved => {}
    }

    let path = env::var_os("PATH");
    let mut failed = Vec::new();
    for agent in setup::AGENTS {
        if !setup::installed(agent, &home, path.as_deref()) {
            println!("{agent}: not installed");
            continue;
        }

        match setup::setup(agent, &home) {
            Ok(changes) if changes.iter().any(|change| change.added) => println!("{agent}: set up"),
            Ok(_) => println!("{agent}: already set up"),
            Err(err) => {
                println!("{agent}: failed: {err:#}");
                failed.push(agent);
            }
        }
    }
    println!("connected to {url} as {client}");
    if !failed.is_empty() {
        bail!("setup failed for {}", failed.join(", "));
    }

    Ok(())
}

/// The client of the token `brain setup` adds on the server's own host
const AGENTS_CLIENT: &str = "agents";

const NEEDS_TOKEN: &str = "It needs a token: run `brain token add <name>` on a machine that is already connected, or on the server, and paste it here.";

const NO_SERVER: &str =
    "Pipe a token to `brain setup --url <URL>`, or run `brain setup` in a terminal";

/// The server and the token for `brain setup`: the login this machine has, else `--url`, else the
/// server beside this CLI, else the one brain on the tailnet, else what the terminal answers. The
/// token is empty when the server takes this machine with none
fn connection(
    config: &Path,
    url: Option<String>,
    consent: Consent,
) -> anyhow::Result<(String, String, Origin)> {
    let (saved_url, saved_token) = credentials::resolve()?;
    if let (Some(saved), Some(token)) = (&saved_url, &saved_token) {
        if let Some(url) = url.filter(|url| url.trim().trim_end_matches('/') != saved.as_str()) {
            eprintln!(
                "This machine is logged in to {saved}, so --url was not used. To replace the login, pipe a token to `brain login --url {url}`"
            );
        }

        return Ok((saved.clone(), token.clone(), Origin::Saved));
    }

    let stdin = io::stdin();
    let terminal = stdin.is_terminal();
    let mut found = false;
    let saved_url = saved_url.map(|url| url.trim().trim_end_matches('/').to_string());
    let url = if let Some(url) = url.or_else(|| saved_url.clone()) {
        url
    } else {
        let beside = config::load(config)
            .ok()
            .and_then(|config| http::live_local_server(&config));
        if let Some(local) = beside {
            return Ok((local.url, local.token, Origin::Beside));
        }

        // A debug build takes another hosts file from `BRAIN_HOSTS`, so a test never probes this
        // machine's names. A release build does not, since the file's names are vouched for
        let hosts = env::var_os("BRAIN_HOSTS")
            .filter(|_| cfg!(debug_assertions))
            .map_or_else(|| discover::HOSTS.into(), PathBuf::from);
        let servers = discover::find(env::var_os("PATH").as_deref(), &hosts);
        // Before the token is read or sent: a server nothing vouches for gets it only after a yes
        let chosen = discover::choose(&servers, terminal.then(|| stdin.lock()).as_mut(), consent)?;
        match chosen {
            Some(url) => {
                found = true;
                url
            }
            None if terminal => ask("Server URL: ")?,
            None => bail!("no brain server found, and no login on this machine. {NO_SERVER}"),
        }
    };
    let url = url.trim().trim_end_matches('/').to_string();
    if url.is_empty() {
        bail!("no server URL given. {NO_SERVER}");
    }

    // A server that trusts this machine's network asks for no token, so it is asked before the person
    if saved_token.is_none() {
        let saved = saved_url.as_deref() == Some(url.as_str());
        match setup::whoami(&url, "") {
            Ok(Some(_)) if saved => return Ok((url, String::new(), Origin::Saved)),
            Ok(Some(_)) => return Ok((url, String::new(), Origin::New)),
            Ok(None) => {}
            Err(err) if saved => {
                bail!("{err}. This is the login already on this machine, nothing was changed")
            }
            Err(err) => bail!("{err}. Nothing was saved or changed"),
        }
    }

    let token = match saved_token {
        Some(token) => token,
        None if terminal => {
            // `discover::choose` already named the server
            if found {
                eprintln!("{NEEDS_TOKEN}");
            }

            setup::read_hidden("Token (hidden): ")?
        }
        None => {
            let mut token = String::new();
            Read::read_to_string(&mut io::stdin(), &mut token).context("read stdin")?;
            if found && token.trim().is_empty() {
                bail!(
                    "found brain at {url}. {NEEDS_TOKEN} With no terminal, pipe it to `brain setup`"
                );
            }

            token.trim().to_string()
        }
    };
    if token.is_empty() {
        bail!("no token given. {NO_SERVER}");
    }

    // A header cannot hold it, and the request would fail with an error that blames the URL
    if token
        .chars()
        .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        bail!(
            "that is not a brain token: a token is one line with no spaces. Nothing was saved or changed"
        );
    }

    Ok((url, token, Origin::New))
}

fn ask(prompt: &str) -> anyhow::Result<String> {
    eprint!("{prompt}");
    let mut answer = String::new();
    io::stdin().read_line(&mut answer).context("read stdin")?;
    Ok(answer.trim().to_string())
}
