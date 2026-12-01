use serde::Serialize;
use serde_json::Value;
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::Path,
};

#[cfg(unix)]
use std::fs::File;

#[derive(Debug, Serialize)]
pub struct TokenWorkspacePublication {
    pub path: String,
    pub document_count: usize,
    pub excluded_count: usize,
    pub partial: bool,
}

/// Writes token-only editor projections as opaque JSON files in a new directory.
/// This is an explicit manual handoff; it does not isolate the client process.
pub fn publish_partial(
    app_data_dir: &Path,
    projections: &[Value],
    excluded_count: usize,
) -> Result<TokenWorkspacePublication, String> {
    if projections.is_empty() {
        return Err("No approved token-only documents are available to publish".to_owned());
    }

    let workspace_root = app_data_dir.join("token-workspaces");
    create_private_dir(&workspace_root)?;
    let publication_ref = uuid::Uuid::new_v4().simple().to_string();
    let staging = workspace_root.join(format!(".staging-{publication_ref}"));
    let destination = workspace_root.join(format!("partial-{publication_ref}"));
    fs::create_dir(&staging).map_err(|_| "Could not create token workspace".to_owned())?;
    if let Err(error) = set_private_dir_permissions(&staging) {
        let _ = fs::remove_dir(&staging);
        return Err(error);
    }

    let result = (|| {
        for projection in projections {
            let alias = format!("document-{}.json", uuid::Uuid::new_v4().simple());
            let bytes = serde_json::to_vec_pretty(projection)
                .map_err(|_| "Token-only projection could not be serialized".to_owned())?;
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            set_private_file_options(&mut options);
            let mut file = options
                .open(staging.join(alias))
                .map_err(|_| "Could not write token workspace projection".to_owned())?;
            file.write_all(&bytes)
                .and_then(|()| file.sync_all())
                .map_err(|_| "Could not persist token workspace projection".to_owned())?;
        }
        sync_directory(&staging)?;
        fs::rename(&staging, &destination)
            .map_err(|_| "Could not atomically publish token workspace".to_owned())?;
        sync_directory(&workspace_root)?;
        Ok(TokenWorkspacePublication {
            path: destination.to_string_lossy().into_owned(),
            document_count: projections.len(),
            excluded_count,
            partial: true,
        })
    })();

    if result.is_err() {
        let _ = fs::remove_dir_all(&staging);
        let _ = fs::remove_dir_all(&destination);
    }
    result
}

fn create_private_dir(path: &Path) -> Result<(), String> {
    if fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err("Token workspace path is unsafe".to_owned());
    }
    fs::create_dir_all(path)
        .map_err(|_| "Could not create token workspace directory".to_owned())?;
    set_private_dir_permissions(path)
}

#[cfg(unix)]
fn set_private_dir_permissions(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .map_err(|_| "Could not secure token workspace directory".to_owned())
}

#[cfg(not(unix))]
fn set_private_dir_permissions(_path: &Path) -> Result<(), String> {
    Ok(())
}

#[cfg(unix)]
fn set_private_file_options(options: &mut OpenOptions) {
    use std::os::unix::fs::OpenOptionsExt;
    options.mode(0o600);
}

#[cfg(not(unix))]
fn set_private_file_options(_options: &mut OpenOptions) {}

#[cfg(unix)]
fn sync_directory(path: &Path) -> Result<(), String> {
    File::open(path)
        .and_then(|directory| directory.sync_all())
        .map_err(|_| "Could not synchronize token workspace directory".to_owned())
}

#[cfg(not(unix))]
fn sync_directory(_path: &Path) -> Result<(), String> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::publish_partial;
    use serde_json::json;

    #[test]
    fn publication_is_atomic_opaque_and_explicitly_partial() {
        let root = tempfile::tempdir().expect("temporary app data");
        let publication = publish_partial(
            root.path(),
            &[json!({"type":"doc", "content":[{"type":"text", "text":"[PERSON:k1:ABC]"}]})],
            2,
        )
        .expect("publication");

        let directory = std::path::Path::new(&publication.path);
        assert!(directory.is_dir());
        assert!(publication.partial);
        assert_eq!(publication.document_count, 1);
        assert_eq!(publication.excluded_count, 2);
        let entries = std::fs::read_dir(directory)
            .expect("published files")
            .collect::<Result<Vec<_>, _>>()
            .expect("directory entries");
        assert_eq!(entries.len(), 1);
        assert!(entries[0]
            .file_name()
            .to_string_lossy()
            .starts_with("document-"));
        assert!(!std::fs::read_dir(directory)
            .expect("published files")
            .any(|entry| entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .starts_with(".staging-")));
    }

    #[test]
    fn empty_publication_fails_without_creating_a_workspace() {
        let root = tempfile::tempdir().expect("temporary app data");
        assert!(publish_partial(root.path(), &[], 0).is_err());
        assert!(!root.path().join("token-workspaces").exists());
    }
}
