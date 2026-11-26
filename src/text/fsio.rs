use std::fs::{self, File};
use std::io::Write as _;
use std::path::Path;
use std::process;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context as _, Result};

static TMP_COUNT: AtomicU64 = AtomicU64::new(0);

pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("dest has no parent")?;
    fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    // Two processes, or two threads, that write one path must not share a temp file
    let tmp = parent.join(format!(
        ".{}.{}-{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("note"),
        process::id(),
        TMP_COUNT.fetch_add(1, Ordering::Relaxed)
    ));
    let written = File::create(&tmp)
        .with_context(|| format!("create {}", tmp.display()))
        .and_then(|mut file| {
            file.write_all(bytes)
                .with_context(|| format!("write {}", tmp.display()))?;
            file.sync_all()
                .with_context(|| format!("sync {}", tmp.display()))
        })
        .and_then(|()| fs::rename(&tmp, path).with_context(|| format!("rename {}", tmp.display())));
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written?;
    if let Ok(dir) = File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::thread;

    use super::*;

    /// Several `brain save` processes write one state file at the same moment
    #[test]
    fn writers_of_one_path_at_once_never_take_each_other_s_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        thread::scope(|scope| {
            let writers: Vec<_> = (0..8)
                .map(|writer| {
                    let path = &path;
                    scope.spawn(move || {
                        for round in 0..50 {
                            atomic_write(path, format!("{writer}-{round}").as_bytes())?;
                        }
                        Ok(())
                    })
                })
                .collect();
            for writer in writers {
                let done: Result<()> = writer.join().unwrap();
                done.unwrap();
            }
        });
        let names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name())
            .collect();
        assert_eq!(names, ["state.json"], "a temp file stayed");
    }
}
