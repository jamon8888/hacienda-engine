use serde::Serialize;
use serde_json::Value;
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::Path,
    sync::{Arc, Mutex},
};

#[cfg(unix)]
use std::fs::File;

#[derive(Clone, Debug, Serialize)]
pub struct TokenWorkspacePublication {
    pub workspace_id: String,
    pub path: String,
    pub document_count: usize,
    pub excluded_count: usize,
    pub partial: bool,
    pub document_ref: String,
    pub version_ref: String,
}

#[derive(Clone, Default)]
pub struct TokenWorkspaceState(Arc<Mutex<Option<ActivePublication>>>);

struct ActivePublication {
    publication: TokenWorkspacePublication,
    _lease: std::fs::File,
}

impl TokenWorkspaceState {
    #[cfg(test)]
    pub fn current(&self) -> Result<Option<TokenWorkspacePublication>, String> {
        self.0
            .lock()
            .map(|active| active.as_ref().map(|active| active.publication.clone()))
            .map_err(|_| "Token workspace state is unavailable".to_owned())
    }

    pub fn current_or_cleanup(
        &self,
        app_data_dir: &Path,
    ) -> Result<Option<TokenWorkspacePublication>, String> {
        let active = self
            .0
            .lock()
            .map_err(|_| "Token workspace state is unavailable".to_owned())?;
        if let Some(active) = active.as_ref() {
            return Ok(Some(active.publication.clone()));
        }
        if cleanup_previous(app_data_dir)? {
            return Err("Another process has an active token workspace".to_owned());
        }
        Ok(None)
    }

    pub fn publish_once(
        &self,
        app_data_dir: &Path,
        projections: &[Value],
        excluded_count: usize,
        document_ref: &str,
        version_ref: &str,
    ) -> Result<TokenWorkspacePublication, String> {
        let mut active = self
            .0
            .lock()
            .map_err(|_| "Token workspace state is unavailable".to_owned())?;
        if active.is_some() {
            return Err("Revoke the active token workspace before publishing another".to_owned());
        }
        let (publication, lease) = publish_partial_with_lease(
            app_data_dir,
            projections,
            excluded_count,
            document_ref,
            version_ref,
        )?;
        *active = Some(ActivePublication {
            publication: publication.clone(),
            _lease: lease,
        });
        Ok(publication)
    }

    pub fn revoke(&self, app_data_dir: &Path, workspace_id: &str) -> Result<(), String> {
        let mut active = self
            .0
            .lock()
            .map_err(|_| "Token workspace state is unavailable".to_owned())?;
        if active
            .as_ref()
            .map(|active| active.publication.workspace_id.as_str())
            != Some(workspace_id)
        {
            return Err("Token workspace is no longer active".to_owned());
        }
        revoke(app_data_dir, workspace_id)?;
        release_active(&mut active, app_data_dir, workspace_id);
        Ok(())
    }

    pub fn revoke_saved_version(
        &self,
        app_data_dir: &Path,
        document_ref: &str,
        version_ref: &str,
    ) -> Result<bool, String> {
        let mut active = self
            .0
            .lock()
            .map_err(|_| "Token workspace state is unavailable".to_owned())?;
        let Some(publication) = active.as_ref().filter(|active| {
            active.publication.document_ref == document_ref
                && active.publication.version_ref == version_ref
        }) else {
            return Ok(false);
        };
        let workspace_id = publication.publication.workspace_id.clone();
        revoke(app_data_dir, &workspace_id)?;
        release_active(&mut active, app_data_dir, &workspace_id);
        Ok(true)
    }
}

fn release_active(active: &mut Option<ActivePublication>, app_data_dir: &Path, workspace_id: &str) {
    active.take();
    let _ = fs::remove_file(active_lease_path(app_data_dir, workspace_id));
}

/// Writes token-only editor text as opaque files in a new directory.
/// This is an explicit manual handoff; it does not isolate the client process.
#[cfg(test)]
pub fn publish_partial(
    app_data_dir: &Path,
    projections: &[Value],
    excluded_count: usize,
    document_ref: &str,
    version_ref: &str,
) -> Result<TokenWorkspacePublication, String> {
    publish_partial_with_lease(
        app_data_dir,
        projections,
        excluded_count,
        document_ref,
        version_ref,
    )
    .map(|(publication, _lease)| publication)
}

fn publish_partial_with_lease(
    app_data_dir: &Path,
    projections: &[Value],
    excluded_count: usize,
    document_ref: &str,
    version_ref: &str,
) -> Result<(TokenWorkspacePublication, std::fs::File), String> {
    if projections.is_empty() {
        return Err("No approved token-only documents are available to publish".to_owned());
    }

    let workspace_root = app_data_dir.join("token-workspaces");
    create_private_dir(&workspace_root)?;
    let root_lease = lock_workspace_root(app_data_dir)?;
    if cleanup_previous_locked(app_data_dir)? {
        return Err("Another process has an active token workspace".to_owned());
    }
    let publication_ref = uuid::Uuid::new_v4().simple().to_string();
    let mut lock_options = OpenOptions::new();
    lock_options.read(true).write(true).create_new(true);
    set_private_file_options(&mut lock_options);
    let lease_path = active_lease_path(app_data_dir, &publication_ref);
    let lease = lock_options.open(&lease_path).map_err(|error| {
        format!(
            "Could not lock token workspace {}: {error}",
            lease_path.display()
        )
    })?;
    lease.try_lock().map_err(|error| {
        format!(
            "Could not lock token workspace {}: {error}",
            lease_path.display()
        )
    })?;
    let staging = workspace_root.join(format!(".staging-{publication_ref}"));
    let destination = workspace_root.join(format!("partial-{publication_ref}"));
    fs::create_dir(&staging).map_err(|error| {
        format!(
            "Could not create token workspace {}: {error}",
            staging.display()
        )
    })?;
    if let Err(error) = set_private_dir_permissions(&staging) {
        return match fs::remove_dir(&staging) {
            Ok(()) => Err(error),
            Err(cleanup_error) => Err(format!(
                "{error}; failed to remove partial token workspace {}: {cleanup_error}",
                staging.display()
            )),
        };
    }
    drop(root_lease);

    let result = (|| {
        for projection in projections {
            let alias = format!("document-{}.txt", uuid::Uuid::new_v4().simple());
            let bytes = tokenized_text(projection)?.into_bytes();
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            set_private_file_options(&mut options);
            let path = staging.join(alias);
            let mut file = options.open(&path).map_err(|error| {
                format!(
                    "Could not write token workspace projection {}: {error}",
                    path.display()
                )
            })?;
            file.write_all(&bytes)
                .and_then(|()| file.sync_all())
                .map_err(|error| {
                    format!(
                        "Could not persist token workspace projection {}: {error}",
                        path.display()
                    )
                })?;
        }
        sync_directory(&staging)?;
        fs::rename(&staging, &destination).map_err(|error| {
            format!(
                "Could not atomically publish token workspace {}: {error}",
                destination.display()
            )
        })?;
        sync_directory(&workspace_root)?;
        Ok(TokenWorkspacePublication {
            workspace_id: publication_ref.clone(),
            path: destination.to_string_lossy().into_owned(),
            document_count: projections.len(),
            excluded_count,
            partial: true,
            document_ref: document_ref.to_owned(),
            version_ref: version_ref.to_owned(),
        })
    })();

    match result {
        Ok(publication) => Ok((publication, lease)),
        Err(error) => {
            for path in [&staging, &destination] {
                if let Err(cleanup_error) = fs::remove_dir_all(path) {
                    if cleanup_error.kind() != std::io::ErrorKind::NotFound {
                        return Err(format!(
                            "{error}; failed to remove partial token workspace {}: {cleanup_error}",
                            path.display()
                        ));
                    }
                }
            }
            Err(error)
        }
    }
}

fn tokenized_text(projection: &Value) -> Result<String, String> {
    fn collect(node: &Value, output: &mut String) {
        match node {
            Value::Array(nodes) => nodes.iter().for_each(|node| collect(node, output)),
            Value::Object(fields) => match fields.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(text) = fields.get("text").and_then(Value::as_str) {
                        output.push_str(text);
                    }
                }
                Some("hardBreak") => output.push('\n'),
                Some("paragraph" | "heading" | "listItem" | "blockquote" | "codeBlock") => {
                    if let Some(content) = fields.get("content") {
                        collect(content, output);
                    }
                    output.push('\n');
                }
                _ => {
                    if let Some(content) = fields.get("content") {
                        collect(content, output);
                    }
                }
            },
            _ => {}
        }
    }

    let mut output = String::new();
    collect(projection, &mut output);
    while output.ends_with('\n') {
        output.pop();
    }
    if output.is_empty() {
        return Err("Selected document has no tokenized text to publish".to_owned());
    }
    Ok(output)
}

pub fn revoke(app_data_dir: &Path, workspace_id: &str) -> Result<(), String> {
    if !is_workspace_id(workspace_id) {
        return Err("Invalid token workspace reference".to_owned());
    }
    let _root_lease = lock_workspace_root(app_data_dir)?;
    let root = app_data_dir.join("token-workspaces");
    reject_symlink(&root)?;
    let workspace = root.join(format!("partial-{workspace_id}"));
    let metadata = match fs::symlink_metadata(&workspace) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(format!(
                "Token workspace cannot be inspected: {}: {error}",
                workspace.display()
            ));
        }
    };
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err("Token workspace path is unsafe".to_owned());
    }
    match fs::remove_dir_all(&workspace) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "Could not revoke token workspace {}: {error}",
            workspace.display()
        )),
    }
}

/// Removes interrupted staging folders and previously published snapshots at startup.
pub fn cleanup_previous(app_data_dir: &Path) -> Result<bool, String> {
    let _root_lease = lock_workspace_root(app_data_dir)?;
    cleanup_previous_locked(app_data_dir)
}

fn cleanup_previous_locked(app_data_dir: &Path) -> Result<bool, String> {
    let root = app_data_dir.join("token-workspaces");
    match fs::symlink_metadata(&root) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(format!(
                "Token workspace directory cannot be inspected: {}: {error}",
                root.display()
            ));
        }
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err("Token workspace directory is unsafe".to_owned());
        }
        Ok(_) => {}
    }
    let entries = fs::read_dir(&root).map_err(|error| {
        format!(
            "Token workspace directory cannot be read: {}: {error}",
            root.display()
        )
    })?;
    let mut active_workspace_exists = false;
    for entry in entries {
        let entry = entry.map_err(|error| {
            format!(
                "Token workspace entry cannot be read in {}: {error}",
                root.display()
            )
        })?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let id = name
            .strip_prefix("partial-")
            .or_else(|| name.strip_prefix(".staging-"));
        if let Some(id) = id.filter(|id| is_workspace_id(id)) {
            let lease_path = active_lease_path(app_data_dir, id);
            let lease = match fs::symlink_metadata(&lease_path) {
                Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
                    return Err(format!(
                        "Token workspace lease is unsafe: {}",
                        lease_path.display()
                    ));
                }
                Ok(_) => match open_file_no_follow(
                    OpenOptions::new().read(true).write(true),
                    &lease_path,
                ) {
                    Ok(lease) => {
                        if let Err(error) = lease.try_lock() {
                            if matches!(error, std::fs::TryLockError::WouldBlock) {
                                active_workspace_exists = true;
                                continue;
                            }
                            return Err(format!(
                                "Token workspace lease cannot be locked: {}: {error}",
                                lease_path.display()
                            ));
                        }
                        Some(lease)
                    }
                    Err(error) => {
                        return Err(format!(
                            "Token workspace lease cannot be opened: {}: {error}",
                            lease_path.display()
                        ))
                    }
                },
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => {
                    return Err(format!(
                        "Token workspace lease cannot be inspected: {}: {error}",
                        lease_path.display()
                    ))
                }
            };
            let metadata = fs::symlink_metadata(entry.path()).map_err(|error| {
                format!(
                    "Token workspace entry cannot be inspected: {}: {error}",
                    entry.path().display()
                )
            })?;
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(format!(
                    "Token workspace entry is unsafe: {}",
                    entry.path().display()
                ));
            }
            if let Err(error) = fs::remove_dir_all(entry.path()) {
                if error.kind() != std::io::ErrorKind::NotFound {
                    return Err(format!(
                        "Could not clean up previous token workspace {}: {error}",
                        entry.path().display()
                    ));
                }
            }
            drop(lease);
            let _ = fs::remove_file(lease_path);
        }
    }
    for entry in fs::read_dir(&root).map_err(|error| {
        format!(
            "Token workspace directory cannot be read: {}: {error}",
            root.display()
        )
    })? {
        let entry =
            entry.map_err(|error| format!("Token workspace entry cannot be read: {error}"))?;
        let name = entry.file_name();
        let Some(id) = name
            .to_string_lossy()
            .strip_prefix(".active-")
            .map(str::to_owned)
        else {
            continue;
        };
        if !is_workspace_id(&id) {
            continue;
        }
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path).map_err(|error| {
            format!(
                "Token workspace lease cannot be inspected: {}: {error}",
                path.display()
            )
        })?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(format!(
                "Token workspace lease is unsafe: {}",
                path.display()
            ));
        }
        let lease = open_file_no_follow(OpenOptions::new().read(true).write(true), &path).map_err(
            |error| {
                format!(
                    "Token workspace lease cannot be opened: {}: {error}",
                    path.display()
                )
            },
        )?;
        if let Err(error) = lease.try_lock() {
            if matches!(error, std::fs::TryLockError::WouldBlock) {
                active_workspace_exists = true;
                continue;
            }
            return Err(format!(
                "Token workspace lease cannot be locked: {}: {error}",
                path.display()
            ));
        }
        let has_workspace = root.join(format!("partial-{id}")).exists()
            || root.join(format!(".staging-{id}")).exists();
        if !has_workspace {
            drop(lease);
            fs::remove_file(&path).map_err(|error| {
                format!(
                    "Token workspace lease cannot be removed: {}: {error}",
                    path.display()
                )
            })?;
        }
    }
    Ok(active_workspace_exists)
}

fn active_lease_path(app_data_dir: &Path, workspace_id: &str) -> std::path::PathBuf {
    app_data_dir
        .join("token-workspaces")
        .join(format!(".active-{workspace_id}"))
}

fn lock_workspace_root(app_data_dir: &Path) -> Result<std::fs::File, String> {
    let path = app_data_dir.join(".token-workspaces.lock");
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            return Err(format!(
                "Token workspace cleanup lock is unsafe: {}",
                path.display()
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "Token workspace cleanup lock cannot be inspected: {}: {error}",
                path.display()
            ));
        }
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true);
    set_private_file_options(&mut options);
    let lock = open_file_no_follow(&mut options, &path).map_err(|error| {
        format!(
            "Token workspace cleanup lock cannot be opened: {}: {error}",
            path.display()
        )
    })?;
    lock.try_lock().map_err(|error| {
        format!(
            "Token workspace cleanup lock cannot be acquired: {}: {error}",
            path.display()
        )
    })?;
    Ok(lock)
}

fn open_file_no_follow(options: &mut OpenOptions, path: &Path) -> std::io::Result<std::fs::File> {
    if fs::symlink_metadata(path)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to open a symlink",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    options.open(path)
}

fn is_workspace_id(value: &str) -> bool {
    value.len() == 32 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn reject_symlink(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(format!(
                "Token workspace directory is unsafe: {}",
                path.display()
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "Token workspace directory cannot be inspected: {}: {error}",
                path.display()
            ));
        }
    }
    Ok(())
}

fn create_private_dir(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(format!(
                "Token workspace path is unsafe: {}",
                path.display()
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "Token workspace path cannot be inspected: {}: {error}",
                path.display()
            ));
        }
    }
    fs::create_dir_all(path).map_err(|error| {
        format!(
            "Could not create token workspace directory {}: {error}",
            path.display()
        )
    })?;
    set_private_dir_permissions(path)
}

#[cfg(unix)]
fn set_private_dir_permissions(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|error| {
        format!(
            "Could not secure token workspace directory {}: {error}",
            path.display()
        )
    })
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
        .map_err(|error| {
            format!(
                "Could not synchronize token workspace directory {}: {error}",
                path.display()
            )
        })
}

#[cfg(not(unix))]
fn sync_directory(_path: &Path) -> Result<(), String> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{cleanup_previous, publish_partial, revoke, TokenWorkspaceState};
    use serde_json::json;

    #[test]
    fn publication_is_atomic_opaque_and_explicitly_partial() {
        let root = tempfile::tempdir().expect("temporary app data");
        let publication = publish_partial(
            root.path(),
            &[json!({"type":"doc", "content":[{"type":"paragraph", "attrs":{"source_path":"/private/Client.pdf"}, "content":[{"type":"text", "text":"[PERSON:k1:ABC]"}]}]})],
            2,
            "doc_opaque",
            "ver_opaque",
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
        assert!(
            entries[0]
                .file_name()
                .to_string_lossy()
                .starts_with("document-")
                && entries[0].file_name().to_string_lossy().ends_with(".txt")
        );
        let contents = std::fs::read_to_string(entries[0].path()).expect("tokenized text");
        assert_eq!(contents, "[PERSON:k1:ABC]");
        assert!(!contents.contains("Client.pdf"));
        assert!(!std::fs::read_dir(directory)
            .expect("published files")
            .any(|entry| entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .starts_with(".staging-")));
    }

    #[test]
    fn revoke_removes_only_the_generated_workspace_and_startup_cleans_orphans() {
        let root = tempfile::tempdir().expect("temporary app data");
        let publication = publish_partial(
            root.path(),
            &[json!({"type":"doc", "content":[{"type":"paragraph", "content":[{"type":"text", "text":"[PERSON:k1:ABC]"}]}]})],
            0,
            "doc_opaque",
            "ver_opaque",
        )
        .expect("publication");
        assert!(revoke(root.path(), &publication.workspace_id).is_ok());
        assert!(!std::path::Path::new(&publication.path).exists());
        assert!(publish_partial(
            root.path(),
            &[json!({"type":"doc", "content":[{"type":"paragraph", "content":[{"type":"text", "text":"[PERSON:k1:ABC]"}]}]})],
            0,
            "doc_opaque",
            "ver_opaque"
        )
        .is_ok());
        cleanup_previous(root.path()).expect("startup cleanup");
        assert_eq!(
            std::fs::read_dir(root.path().join("token-workspaces"))
                .expect("workspace root")
                .count(),
            0
        );
    }

    #[test]
    fn empty_publication_fails_without_creating_a_workspace() {
        let root = tempfile::tempdir().expect("temporary app data");
        assert!(publish_partial(root.path(), &[], 0, "doc_opaque", "ver_opaque").is_err());
        assert!(!root.path().join("token-workspaces").exists());
    }

    #[test]
    fn code_blocks_keep_a_separator_from_the_following_block() {
        let text = super::tokenized_text(&json!({
            "type":"doc",
            "content":[
                {"type":"codeBlock", "content":[{"type":"text", "text":"[PERSON:k1:ABC]"}]},
                {"type":"paragraph", "content":[{"type":"text", "text":"next"}]}
            ]
        }))
        .expect("tokenized text");
        assert_eq!(text, "[PERSON:k1:ABC]\nnext");
    }

    #[test]
    fn state_revoke_clears_a_workspace_deleted_before_revocation() {
        let root = tempfile::tempdir().expect("temporary app data");
        let workspaces = TokenWorkspaceState::default();
        let projection = [
            json!({"type":"doc", "content":[{"type":"paragraph", "content":[{"type":"text", "text":"[PERSON:k1:ABC]"}]}]}),
        ];
        let publication = workspaces
            .publish_once(root.path(), &projection, 0, "doc_opaque", "ver_opaque")
            .expect("publication");
        std::fs::remove_dir_all(&publication.path).expect("manual deletion");

        workspaces
            .revoke(root.path(), &publication.workspace_id)
            .expect("already-deleted workspace is revoked");
        assert!(workspaces.current().expect("state").is_none());
    }

    #[test]
    fn revocation_serializes_with_startup_cleanup() {
        let root = tempfile::tempdir().expect("temporary app data");
        let publication = publish_partial(
            root.path(),
            &[json!({"type":"doc", "content":[{"type":"paragraph", "content":[{"type":"text", "text":"[PERSON:k1:ABC]"}]}]})],
            0,
            "doc_opaque",
            "ver_opaque",
        )
        .expect("publication");
        let root_lease = super::lock_workspace_root(root.path()).expect("root lock");

        assert!(revoke(root.path(), &publication.workspace_id).is_err());
        assert!(std::path::Path::new(&publication.path).is_dir());
        drop(root_lease);

        revoke(root.path(), &publication.workspace_id).expect("revocation");
        assert!(!std::path::Path::new(&publication.path).exists());
        cleanup_previous(root.path()).expect("cleanup after revocation");
    }

    #[test]
    fn saving_the_published_version_revokes_only_its_matching_handoff() {
        let root = tempfile::tempdir().expect("temporary app data");
        let workspaces = TokenWorkspaceState::default();
        let projection = [
            json!({"type":"doc", "content":[{"type":"paragraph", "content":[{"type":"text", "text":"[PERSON:k1:ABC]"}]}]}),
        ];
        let publication = workspaces
            .publish_once(root.path(), &projection, 0, "doc_opaque", "ver_opaque")
            .expect("publication");

        assert!(!workspaces
            .revoke_saved_version(root.path(), "other_doc", "ver_opaque")
            .expect("unrelated save"));
        assert!(workspaces.current().expect("active state").is_some());
        assert!(workspaces
            .revoke_saved_version(root.path(), "doc_opaque", "ver_opaque")
            .expect("matching save"));
        assert!(!std::path::Path::new(&publication.path).exists());
    }

    #[test]
    fn a_second_process_cannot_create_a_copy_while_one_is_active() {
        let root = tempfile::tempdir().expect("temporary app data");
        let first_process = TokenWorkspaceState::default();
        let second_process = TokenWorkspaceState::default();
        let projection = [
            json!({"type":"doc", "content":[{"type":"paragraph", "content":[{"type":"text", "text":"[PERSON:k1:ABC]"}]}]}),
        ];
        let publication = first_process
            .publish_once(root.path(), &projection, 0, "doc_opaque", "ver_opaque")
            .expect("first publication");

        assert!(cleanup_previous(root.path()).expect("preserve live publication"));
        assert!(second_process
            .publish_once(root.path(), &projection, 0, "doc_opaque", "ver_opaque")
            .is_err());
        assert!(std::path::Path::new(&publication.path).is_dir());
        first_process
            .revoke(root.path(), &publication.workspace_id)
            .expect("first process revokes");
        assert!(!cleanup_previous(root.path()).expect("no active publication remains"));
        assert!(second_process
            .publish_once(root.path(), &projection, 0, "doc_opaque", "ver_opaque")
            .is_ok());
    }

    #[test]
    fn active_publication_survives_renderer_reload_and_blocks_a_second_copy() {
        let root = tempfile::tempdir().expect("temporary app data");
        let workspaces = TokenWorkspaceState::default();
        let projection = [
            json!({"type":"doc", "content":[{"type":"paragraph", "content":[{"type":"text", "text":"[PERSON:k1:ABC]"}]}]}),
        ];
        let publication = workspaces
            .publish_once(root.path(), &projection, 0, "doc_opaque", "ver_opaque")
            .expect("publication");

        // A webview reload drops renderer state but keeps the managed Tauri state.
        assert_eq!(
            workspaces
                .current_or_cleanup(root.path())
                .expect("active publication")
                .unwrap()
                .workspace_id,
            publication.workspace_id
        );
        assert!(workspaces
            .publish_once(root.path(), &projection, 0, "doc_opaque", "ver_opaque")
            .is_err());
        cleanup_previous(root.path()).expect("cleanup must preserve a live handoff");
        assert!(std::path::Path::new(&publication.path).is_dir());
        workspaces
            .revoke(root.path(), &publication.workspace_id)
            .expect("revoke after reload");
        assert!(workspaces.current().expect("empty state").is_none());
    }
}
