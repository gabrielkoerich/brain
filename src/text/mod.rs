//! Pure text and the atomic file write: parsing, chunking, redaction, markers and learnings entries

pub mod calc;
pub(crate) mod chunk;
pub mod entries;
pub(crate) mod frontmatter;
pub(crate) mod fsio;
pub(crate) mod links;
pub mod marks;
pub mod meta;
pub mod operators;
pub mod props;
pub mod redact;
pub(crate) mod scan;
pub mod section;
pub(crate) mod title;
