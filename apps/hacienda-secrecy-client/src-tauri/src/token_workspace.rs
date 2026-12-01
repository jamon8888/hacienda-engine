use serde::Serialize;
use serde_json::Value;
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::Path,
    sync::Mutex,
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

#[derive(Default)]
pub struct TokenWorkspaceState(Mutex<Option<TokenWorkspacePublication>>);

impl TokenWorkspaceState {
    pub fn current(&self) -> Result<Option<TokenWorkspacePublication>, String> {
        self.0
            .lock()
            .map(|active| active.clone())
            .map_err(|_| "Token workspace state is unavailable".to_owned())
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
        let publication = publish_partial(
            app_data_dir,
            projections,
            excluded_count,
            document_ref,
            version_ref,
        )?;
        *active = Some(publication.clone());
        Ok(publication)
    }

    pub fn revoke(&self, app_data_dir: &Path, workspace_id: &str) -> Result<(), String> {
        let mut active = self
            .0
            .lock()
            .map_err(|_| "Token workspace state is unavailable".to_owned())?;
        if active
            .as_ref()
            .map(|publication| publication.workspace_id.as_str())
            != Some(workspace_id)
        {
            return Err("Token workspace is no longer active".to_owned());
        }
        revoke(app_data_dir, workspace_id)?;
        *active = None;
        Ok(())
    }
}

/// Writes token-only editor text as opaque files in a new directory.
/// This is an explicit manual handoff; it does not isolate the client process.
pub fn publish_partial(
    app_data_dir: &Path,
    projections: &[Value],
    excluded_count: usize,
    document_ref: &str,
    version_ref: &str,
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
            let alias = format!("document-{}.txt", uuid::Uuid::new_v4().simple());
            let bytes = tokenized_text(projection)?.into_bytes();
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
            workspace_id: publication_ref,
            path: destination.to_string_lossy().into_owned(),
            document_count: projections.len(),
            excluded_count,
            partial: true,
            document_ref: document_ref.to_owned(),
            version_ref: version_ref.to_owned(),
        })
    })();

    if result.is_err() {
        let _ = fs::remove_dir_all(&staging);
        let _ = fs::remove_dir_all(&destination);
    }
    result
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
                Some("paragraph" | "heading" | "listItem" | "blockquote") => {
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
    let root = app_data_dir.join("token-workspaces");
    reject_symlink(&root)?;
    let workspace = root.join(format!("partial-{workspace_id}"));
    let metadata = fs::symlink_metadata(&workspace)
        .map_err(|_| "Token workspace is no longer available".to_owned())?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err("Token workspace path is unsafe".to_owned());
    }
    fs::remove_dir_all(workspace).map_err(|_| "Could not revoke token workspace".to_owned())
}

/// Removes interrupted staging folders and previously published snapshots at startup.
pub fn cleanup_previous(app_data_dir: &Path) -> Result<(), String> {
    let root = app_data_dir.join("token-workspaces");
    match fs::symlink_metadata(&root) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err("Token workspace directory cannot be inspected".to_owned()),
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err("Token workspace directory is unsafe".to_owned());
        }
        Ok(_) => {}
    }
    let entries =
        fs::read_dir(&root).map_err(|_| "Token workspace directory cannot be read".to_owned())?;
    for entry in entries {
        let entry = entry.map_err(|_| "Token workspace entry cannot be read".to_owned())?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let id = name
            .strip_prefix("partial-")
            .or_else(|| name.strip_prefix(".staging-"));
        if id.is_some_and(is_workspace_id) {
            let metadata = fs::symlink_metadata(entry.path())
                .map_err(|_| "Token workspace entry cannot be inspected".to_owned())?;
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err("Token workspace entry is unsafe".to_owned());
            }
            fs::remove_dir_all(entry.path())
                .map_err(|_| "Could not clean up previous token workspace".to_owned())?;
        }
    }
    Ok(())
}

fn is_workspace_id(value: &str) -> bool {
    value.len() == 32 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn reject_symlink(path: &Path) -> Result<(), String> {
    if fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return Err("Token workspace directory is unsafe".to_owned());
    }
    Ok(())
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
            &[json!({"type":"doc"})],
            0,
            "doc_opaque",
            "ver_opaque",
        )
        .expect("publication");
        assert!(revoke(root.path(), &publication.workspace_id).is_ok());
        assert!(!std::path::Path::new(&publication.path).exists());
        assert!(publish_partial(
            root.path(),
            &[json!({"type":"doc"})],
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
                .current()
                .expect("active publication")
                .unwrap()
                .workspace_id,
            publication.workspace_id
        );
        assert!(workspaces
            .publish_once(root.path(), &projection, 0, "doc_opaque", "ver_opaque")
            .is_err());
        workspaces
            .revoke(root.path(), &publication.workspace_id)
            .expect("revoke after reload");
        assert!(workspaces.current().expect("empty state").is_none());
    }
}
