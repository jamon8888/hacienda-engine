use std::path::Path;

pub fn sync_parent(path: &Path) -> std::io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "backup has no parent")
    })?;
    #[cfg(unix)]
    {
        std::fs::File::open(parent)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = parent;
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "directory synchronization is unavailable on this platform",
        ))
    }
}

pub fn commit_after_sync<T>(path: &Path, commit: impl FnOnce() -> T) -> std::io::Result<T> {
    sync_parent(path)?;
    Ok(commit())
}

#[cfg(test)]
mod tests {
    use super::commit_after_sync;
    use std::{
        cell::Cell,
        env, fs,
        path::PathBuf,
        time::{SystemTime, UNIX_EPOCH},
    };

    #[test]
    fn commit_is_not_attempted_when_parent_directory_sync_fails() {
        let root: PathBuf = env::temp_dir().join(format!(
            "hacienda-backup-durability-test-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        let path = root.join("not-created").join("backup.hckey");
        let committed = Cell::new(false);
        let result = commit_after_sync(&path, || committed.set(true));
        assert!(result.is_err());
        assert!(!committed.get());
        fs::remove_dir_all(root).unwrap();
    }
}
