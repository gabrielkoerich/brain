//! The errors that callers in many layers match on, and the slug check that raises one

use std::collections::BTreeSet;
use std::error;
use std::fmt::{self, Display, Formatter};
use std::io::{self, ErrorKind};
use std::path::PathBuf;

use anyhow::Result;

/// The query or the doc id is not usable
#[derive(Debug)]
pub struct BadQuery(pub String);

impl fmt::Display for BadQuery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl error::Error for BadQuery {}

/// No doc has this id
#[derive(Debug)]
pub struct DocMissing(pub String);

impl fmt::Display for DocMissing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "no doc {}", self.0)
    }
}

impl error::Error for DocMissing {}

/// A create or rename would replace a file that is already there
#[derive(Debug)]
pub struct Exists;

impl Display for Exists {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("a file is already at that path")
    }
}

impl error::Error for Exists {}

/// Files a pass could not read. The rest of the pass ran, and only these need a retry
#[derive(Debug)]
pub struct Unreadable {
    paths: Vec<PathBuf>,
    error: io::Error,
}

impl Unreadable {
    pub(crate) fn new(paths: Vec<PathBuf>, error: io::Error) -> Self {
        Self { paths, error }
    }

    /// Adds the paths of `more` that this one does not name yet
    pub(crate) fn absorb(&mut self, more: Self) {
        for path in more.paths {
            if !self.paths.contains(&path) {
                self.paths.push(path);
            }
        }
    }

    pub fn kind(&self) -> ErrorKind {
        self.error.kind()
    }

    pub(crate) fn first_path(&self) -> Option<PathBuf> {
        self.paths.first().cloned()
    }

    /// Every path once, for a retry of only these files
    pub(crate) fn path_set(&self) -> BTreeSet<PathBuf> {
        self.paths.iter().cloned().collect()
    }
}

impl Display for Unreadable {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "read {}", self.paths[0].display())?;
        if self.paths.len() > 1 {
            write!(f, " and {} more", self.paths.len() - 1)?;
        }
        Ok(())
    }
}

impl error::Error for Unreadable {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        Some(&self.error)
    }
}

pub(crate) fn check_slug(value: &str, what: &str) -> Result<()> {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return Err(BadQuery(format!("{what} is invalid")).into());
    };
    if !first.is_ascii_alphanumeric()
        || value.len() > 120
        || !chars.all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(BadQuery(format!("{what} is invalid")).into());
    }
    Ok(())
}
