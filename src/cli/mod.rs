pub(crate) mod credentials;
pub(crate) mod eval;
pub(crate) mod maintenance;
pub(crate) mod project;
pub(crate) mod read;
pub(crate) mod serve;
pub(crate) mod setup;
pub(crate) mod source;
pub(crate) mod start;
pub(crate) mod write;

use anyhow::Context;
use brain::config::Config;
use brain::serve::http;
use brain::store::db::Writer;
use brain::store::sqlite::WriterBusy;

fn need(value: Option<String>, name: &str) -> anyhow::Result<String> {
    value.with_context(|| format!("--{name} is required"))
}

/// Where a maintenance job runs: here with the writer, or on the server that holds it
enum Maintenance {
    Local(Writer),
    Server { base: String, token: String },
}

/**
 * Opens the writer, and when a server holds its lock, finds that server from the `server.json` it
 * writes in this config's data dir. It never falls back to `BRAIN_URL`, which may name another host
 **/
fn maintenance(
    config: &Config,
    open: fn(&Config) -> anyhow::Result<Writer>,
) -> anyhow::Result<Maintenance> {
    let err = match open(config) {
        Ok(writer) => return Ok(Maintenance::Local(writer)),
        Err(err) if err.downcast_ref::<WriterBusy>().is_some() => err,
        Err(err) => return Err(err),
    };
    let Some(local) = http::live_local_server(config) else {
        return Err(err);
    };
    eprintln!(
        "running on the server at {}, which holds the writer",
        local.url
    );
    Ok(Maintenance::Server {
        base: local.url,
        token: local.token,
    })
}

/// `BRAIN_URL`, else the credentials file. An unsafe credentials file is an error
fn brain_url() -> anyhow::Result<Option<String>> {
    Ok(credentials::resolve()?.0)
}

/// `BRAIN_TOKEN`, else the credentials file. Empty for a login with no token, which sends no
/// bearer header, see `session::with_token`
pub(crate) fn brain_token() -> anyhow::Result<String> {
    Ok(credentials::resolve()?.1.unwrap_or_default())
}
