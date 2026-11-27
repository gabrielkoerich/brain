//! The write path into the vault and the session archive

pub mod capture;
pub mod compaction;
pub mod daily;
pub mod edit;
pub mod import;
pub(crate) mod inbox;
pub(crate) mod label;
pub mod memory;
pub mod purge;
pub mod reduce;
pub mod repo;
pub mod session;
pub mod task;
pub mod write;
