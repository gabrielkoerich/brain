use std::io::{self, BufReader};
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use brain::client::bridge::Bridge;
use brain::vault::session::Spool;

use super::{brain_token, brain_url, project};

pub(crate) fn bridge(url: Option<String>, project: Option<String>) -> anyhow::Result<()> {
    let base = url
        .map_or_else(brain_url, |url| Ok(Some(url)))?
        .context("BRAIN_URL is missing, and --url was not given")?;
    let project = project.or_else(project::current);
    let mut bridge = Bridge::new(&base, &brain_token()?, project).with_spool(Spool::from_env());
    // The bridge reads on a thread of its own, which a stdin lock cannot move to
    let stdout = io::stdout();
    bridge.run(BufReader::new(io::stdin()), stdout.lock())
}

/**
 * The acl file `serve` reads. With no acl file at the default path the server runs in simple mode,
 * where every valid token has the owner's access. A path named with `--acl` must exist, since the
 * owner asked for those grants. A file that exists is always used, even an empty one
 **/
pub(crate) fn acl_path(explicit: Option<PathBuf>, config: &Path) -> anyhow::Result<PathBuf> {
    let Some(path) = explicit else {
        return Ok(default_acl(config));
    };
    if !path
        .try_exists()
        .with_context(|| format!("acl file {}", path.display()))?
    {
        bail!("acl file {} does not exist", path.display());
    }

    Ok(path)
}

fn default_acl(config: &Path) -> PathBuf {
    config
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join("acl.toml")
}
