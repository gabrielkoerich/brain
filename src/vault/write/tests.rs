use std::fs;

use crate::config::Config;
use crate::ml::device::Device;
use crate::ml::embed::{Embedder, HashEmbedder};
use crate::store::db::Writer;
use crate::vault::write::{Edit, Remember};
use crate::{config, store::sqlite};

pub(super) const VECTOR_MODEL: &str = "test-redact";
pub(super) const VECTOR_DIM: i32 = 32;

pub(super) struct Tree {
    pub(super) writer: Writer,
    pub(super) config: Config,
    _dir: tempfile::TempDir,
}

impl Tree {
    pub(super) fn new() -> Self {
        Self::build(None)
    }

    pub(super) fn with_embedder() -> Self {
        Self::build(Some(Box::new(HashEmbedder::new(
            VECTOR_MODEL,
            VECTOR_DIM,
            Device::Cpu,
        ))))
    }

    fn build(embedder: Option<Box<dyn Embedder>>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("vault");
        let notes = dir.path().join("webapp").join("md");
        let data = dir.path().join("data");
        fs::create_dir_all(&vault).unwrap();
        fs::create_dir_all(&notes).unwrap();
        fs::create_dir_all(&data).unwrap();
        let config = config::parse(&format!(
            r#"
            vault = "{vault}"
            data_dir = "{data}"
            [[sources]]
            name = "vault"
            path = "{vault}"
            glob = "**/*.md"
            scope = "global"
            read_only = false
            [[sources]]
            name = "notes"
            path = "{notes}"
            glob = "**/*.md"
            scope = "personal"
            read_only = true
            "#,
            vault = vault.display(),
            notes = notes.display(),
            data = data.display(),
        ))
        .unwrap();
        let writer = Writer::spawn_configured(&config, embedder, None, None).unwrap();
        Self {
            writer,
            config,
            _dir: dir,
        }
    }
}

pub(super) fn remember_req(name: &str, body: &str, key: &str) -> Remember {
    Remember {
        name: name.into(),
        title: None,
        body: body.into(),
        doc_type: Some("feedback".into()),
        scope: "project".into(),
        project: Some("shop".into()),
        topic: None,
        agent: "claude".into(),
        session: "sess-1".into(),
        idempotency_key: key.into(),
        propose_always: false,
        always: false,
    }
}

pub(super) fn edit_req(id: &str, rev: i64, section: &str, body: &str, key: &str) -> Edit {
    Edit {
        id: id.into(),
        rev,
        section: Some(section.into()),
        body: body.into(),
        force: false,
        agent: "claude".into(),
        session: "sess-1".into(),
        idempotency_key: key.into(),
        spooled: false,
    }
}

pub(super) fn statuses(config: &Config, name: &str) -> Vec<(String, String, i64)> {
    let conn = sqlite::open_reader(&config.index_db()).unwrap();
    let mut stmt = conn
        .prepare("SELECT path, status, always FROM docs WHERE name = ?1 ORDER BY path")
        .unwrap();
    stmt.query_map([name], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
        ))
    })
    .unwrap()
    .map(|row| row.unwrap())
    .collect()
}
