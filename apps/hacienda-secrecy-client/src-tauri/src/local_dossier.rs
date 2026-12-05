use cap_fs_ext::OpenOptionsSyncExt;
use cap_std::{ambient_authority, fs::Dir};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::Mutex,
};

const MAX_DOSSIER_ENTRIES: usize = 20_000;
const MAX_DOSSIER_DEPTH: usize = 128;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LocalDossierEntry {
    pub reference: String,
    #[serde(default)]
    pub document_ref: Option<String>,
    pub relative_path: String,
    pub kind: String,
    pub status: String,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LocalDossierInventory {
    pub dossier_ref: String,
    pub entries: Vec<LocalDossierEntry>,
    pub complete: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LocalDossierSnapshot {
    pub format_version: u32,
    pub root: PathBuf,
    pub inventory: LocalDossierInventory,
    #[serde(default)]
    fingerprints: HashMap<String, FileFingerprint>,
    #[serde(default)]
    source_keys: HashMap<String, String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct FileFingerprint {
    #[serde(default)]
    content_blake3: String,
}

#[derive(Debug)]
pub struct IndexedDossier {
    reference: String,
    root: PathBuf,
    root_capability: Dir,
    paths: HashMap<String, PathBuf>,
    complete: bool,
    inventory: LocalDossierInventory,
    fingerprints: HashMap<String, FileFingerprint>,
    source_keys: HashMap<String, String>,
}

#[derive(Default)]
pub struct LocalDossierState {
    indexed: Mutex<Option<IndexedDossier>>,
    commands: tokio::sync::Mutex<()>,
}

impl LocalDossierState {
    pub async fn serialize_commands(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.commands.lock().await
    }

    pub fn replace(&self, dossier: IndexedDossier) -> Result<(), String> {
        *self
            .indexed
            .lock()
            .map_err(|_| "Dossier inventory is unavailable".to_owned())? = Some(dossier);
        Ok(())
    }

    pub fn snapshot(&self) -> Result<LocalDossierSnapshot, String> {
        let guard = self
            .indexed
            .lock()
            .map_err(|_| "Dossier inventory is unavailable".to_owned())?;
        let dossier = guard
            .as_ref()
            .ok_or_else(|| "Dossier inventory is no longer available".to_owned())?;
        Ok(LocalDossierSnapshot {
            format_version: 2,
            root: dossier.root.clone(),
            inventory: dossier.inventory.clone(),
            fingerprints: dossier.fingerprints.clone(),
            source_keys: dossier.source_keys.clone(),
        })
    }

    pub fn update_status(
        &self,
        dossier_ref: &str,
        entry_ref: &str,
        status: &str,
        reason: Option<&str>,
    ) -> Result<(), String> {
        if !matches!(status, "processing" | "ready" | "needs_review" | "failed") {
            return Err("Invalid dossier processing status".to_owned());
        }
        let mut guard = self
            .indexed
            .lock()
            .map_err(|_| "Dossier inventory is unavailable".to_owned())?;
        let dossier = guard
            .as_mut()
            .filter(|dossier| dossier.reference == dossier_ref)
            .ok_or_else(|| "Dossier inventory is no longer available".to_owned())?;
        let entry = dossier
            .inventory
            .entries
            .iter_mut()
            .find(|entry| entry.reference == entry_ref && entry.kind == "file")
            .ok_or_else(|| "Dossier entry is unavailable".to_owned())?;
        entry.status = status.to_owned();
        entry.reason = reason.map(str::to_owned);
        Ok(())
    }

    pub fn bind_document(
        &self,
        dossier_ref: &str,
        entry_ref: &str,
        document_ref: &str,
    ) -> Result<(), String> {
        if document_ref.is_empty() || document_ref.len() > 128 {
            return Err("Invalid local document reference".to_owned());
        }
        let mut guard = self
            .indexed
            .lock()
            .map_err(|_| "Dossier inventory is unavailable".to_owned())?;
        let dossier = guard
            .as_mut()
            .filter(|dossier| dossier.reference == dossier_ref)
            .ok_or_else(|| "Dossier inventory is no longer available".to_owned())?;
        let entry = dossier
            .inventory
            .entries
            .iter_mut()
            .find(|entry| entry.reference == entry_ref && entry.kind == "file")
            .ok_or_else(|| "Dossier entry is unavailable".to_owned())?;
        entry.document_ref = Some(document_ref.to_owned());
        Ok(())
    }

    pub fn reserve_document_ref(
        &self,
        dossier_ref: &str,
        entry_ref: &str,
        candidate: &str,
    ) -> Result<String, String> {
        if candidate.is_empty() || candidate.len() > 128 {
            return Err("Invalid local document reference".to_owned());
        }
        let mut guard = self
            .indexed
            .lock()
            .map_err(|_| "Dossier inventory is unavailable".to_owned())?;
        let dossier = guard
            .as_mut()
            .filter(|dossier| dossier.reference == dossier_ref)
            .ok_or_else(|| "Dossier inventory is no longer available".to_owned())?;
        let entry = dossier
            .inventory
            .entries
            .iter_mut()
            .find(|entry| entry.reference == entry_ref && entry.kind == "file")
            .ok_or_else(|| "Dossier entry is unavailable".to_owned())?;
        Ok(entry
            .document_ref
            .get_or_insert_with(|| candidate.to_owned())
            .clone())
    }

    pub async fn open_entry(
        &self,
        dossier_ref: &str,
        entry_ref: &str,
    ) -> Result<(String, fs::File, String), String> {
        let (root, relative_path, filename, expected_fingerprint) = {
            let guard = self
                .indexed
                .lock()
                .map_err(|_| "Dossier inventory is unavailable".to_owned())?;
            let dossier = guard
                .as_ref()
                .filter(|dossier| dossier.reference == dossier_ref)
                .ok_or_else(|| "Dossier inventory is no longer available".to_owned())?;
            if !dossier.complete {
                return Err("Dossier inventory is incomplete".to_owned());
            }
            let relative_path = dossier
                .paths
                .get(entry_ref)
                .ok_or_else(|| "Dossier entry is unavailable".to_owned())?;
            let expected_fingerprint = dossier
                .fingerprints
                .get(entry_ref)
                .ok_or_else(|| "Dossier entry must be rescanned before ingestion".to_owned())?
                .content_blake3
                .clone();
            let filename = relative_path
                .file_name()
                .and_then(std::ffi::OsStr::to_str)
                .filter(|name| is_supported_document(std::ffi::OsStr::new(name)))
                .ok_or_else(|| "Dossier entry is not a supported document".to_owned())?
                .to_owned();
            let root = dossier
                .root_capability
                .try_clone()
                .map_err(|_| "Dossier entry cannot be safely opened".to_owned())?;
            (root, relative_path.clone(), filename, expected_fingerprint)
        };
        let file = tokio::task::spawn_blocking(move || {
            let mut options = cap_std::fs::OpenOptions::new();
            options.read(true).nonblock(true);
            let file = root.open_with(relative_path, &options)?;
            if !file.metadata()?.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "opened dossier entry is not a regular file",
                ));
            }
            Ok::<_, io::Error>(file.into_std())
        })
        .await
        .map_err(|_| "Dossier entry cannot be safely opened".to_owned())?
        .map_err(|_| "Dossier entry cannot be safely opened".to_owned())?;
        Ok((filename, file, expected_fingerprint))
    }
}

impl IndexedDossier {
    fn new(
        root: PathBuf,
        root_capability: Dir,
        paths: HashMap<String, PathBuf>,
        reference: String,
        complete: bool,
        inventory: LocalDossierInventory,
        fingerprints: HashMap<String, FileFingerprint>,
        source_keys: HashMap<String, String>,
    ) -> Self {
        Self {
            root,
            root_capability,
            paths,
            reference,
            complete,
            inventory,
            fingerprints,
            source_keys,
        }
    }

    pub fn snapshot(&self) -> LocalDossierSnapshot {
        LocalDossierSnapshot {
            format_version: 2,
            root: self.root.clone(),
            inventory: self.inventory.clone(),
            fingerprints: self.fingerprints.clone(),
            source_keys: self.source_keys.clone(),
        }
    }
}

pub fn scan(root: &Path) -> Result<(LocalDossierInventory, IndexedDossier), String> {
    let root = root
        .canonicalize()
        .map_err(|_| "Selected dossier cannot be opened".to_owned())?;
    scan_canonical(root, None)
}

pub fn restore(
    snapshot: LocalDossierSnapshot,
) -> Result<(LocalDossierInventory, IndexedDossier), String> {
    if !matches!(snapshot.format_version, 1 | 2) {
        return Err("Saved dossier state version is unsupported".to_owned());
    }
    let root = snapshot
        .root
        .canonicalize()
        .map_err(|_| "Saved dossier source is unavailable".to_owned())?;
    if root != snapshot.root {
        return Err("Saved dossier source changed; select it again".to_owned());
    }
    scan_canonical(root, Some(snapshot))
}

fn scan_canonical(
    root: PathBuf,
    previous: Option<LocalDossierSnapshot>,
) -> Result<(LocalDossierInventory, IndexedDossier), String> {
    if !root.is_dir() {
        return Err("Selected path is not a directory".to_owned());
    }
    let root_capability = Dir::open_ambient_dir(&root, ambient_authority())
        .map_err(|_| "Selected dossier cannot be opened".to_owned())?;

    let dossier_ref = previous
        .as_ref()
        .map(|snapshot| snapshot.inventory.dossier_ref.clone())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let prior_entries = previous.as_ref().map(previous_entries_by_source);
    let prior_fingerprints = previous
        .as_ref()
        .map(|snapshot| snapshot.fingerprints.clone())
        .unwrap_or_default();
    let mut paths = HashMap::new();
    let mut fingerprints = HashMap::new();
    let mut source_keys = HashMap::new();
    let mut entries = Vec::new();
    let mut complete = true;
    let mut pending = vec![(root.clone(), PathBuf::new(), 0_usize)];

    while let Some((directory, relative_directory, depth)) = pending.pop() {
        if entries.len() >= MAX_DOSSIER_ENTRIES {
            complete = false;
            break;
        }
        if depth >= MAX_DOSSIER_DEPTH {
            complete = false;
            entries.push(entry(
                &relative_directory,
                "directory",
                "failed",
                Some("depth_limit"),
                None,
            ));
            continue;
        }

        let children = match fs::read_dir(&directory) {
            Ok(children) => children,
            Err(_) => {
                complete = false;
                entries.push(entry(
                    &relative_directory,
                    "directory",
                    "failed",
                    Some("unreadable_directory"),
                    None,
                ));
                continue;
            }
        };

        for child in children {
            if entries.len() >= MAX_DOSSIER_ENTRIES - 1 {
                complete = false;
                entries.push(entry(
                    &relative_directory,
                    "directory",
                    "failed",
                    Some("entry_limit"),
                    None,
                ));
                break;
            }
            let child = match child {
                Ok(child) => child,
                Err(_) => {
                    complete = false;
                    entries.push(entry(
                        &relative_directory,
                        "unknown",
                        "failed",
                        Some("unreadable_entry"),
                        None,
                    ));
                    continue;
                }
            };
            let file_name = child.file_name();
            let relative_path = relative_directory.join(&file_name);
            let path = child.path();
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(_) => {
                    complete = false;
                    entries.push(entry(
                        &relative_path,
                        "unknown",
                        "failed",
                        Some("metadata_unavailable"),
                        None,
                    ));
                    continue;
                }
            };

            if metadata.file_type().is_symlink() {
                entries.push(entry(
                    &relative_path,
                    "link",
                    "excluded",
                    Some("symbolic_link"),
                    None,
                ));
            } else if metadata.is_dir() {
                let directory_entry = entry(&relative_path, "directory", "discovered", None, None);
                if relative_path.to_str().is_none() {
                    source_keys.insert(directory_entry.reference.clone(), path_key(&relative_path));
                }
                entries.push(directory_entry);
                pending.push((path, relative_path, depth + 1));
            } else if metadata.is_file() {
                let supported = file_name
                    .to_str()
                    .is_some_and(|name| is_supported_document(std::ffi::OsStr::new(name)));
                let fingerprint = if supported {
                    match file_fingerprint(&root_capability, &relative_path) {
                        Ok(fingerprint) => Some(fingerprint),
                        Err(_) => {
                            complete = false;
                            entries.push(entry(
                                &relative_path,
                                "file",
                                "failed",
                                Some("content_unavailable"),
                                None,
                            ));
                            continue;
                        }
                    }
                } else {
                    None
                };
                let source_key = path_key(&relative_path);
                let old_entry = prior_entries
                    .as_ref()
                    .and_then(|entries| entries.get(&source_key));
                let unchanged = supported
                    && old_entry.is_some_and(|old| {
                        old.kind == "file"
                            && prior_fingerprints
                                .get(&old.reference)
                                .or_else(|| prior_fingerprints.get(&old.relative_path))
                                == fingerprint.as_ref()
                    });
                let reference = if old_entry.is_some_and(|old| old.kind == "file") {
                    old_entry.expect("checked prior entry").reference.clone()
                } else {
                    uuid::Uuid::new_v4().to_string()
                };
                if supported {
                    paths.insert(reference.clone(), relative_path.clone());
                    fingerprints.insert(
                        reference.clone(),
                        fingerprint.expect("supported file fingerprint"),
                    );
                }
                let mut current = entry(
                    &relative_path,
                    "file",
                    if supported { "discovered" } else { "excluded" },
                    if supported {
                        None
                    } else {
                        Some("unsupported_format")
                    },
                    Some(reference),
                );
                if relative_path.to_str().is_none() {
                    source_keys.insert(current.reference.clone(), source_key);
                }
                if let Some(old) = old_entry.filter(|old| old.kind == "file") {
                    current.document_ref = unchanged.then(|| old.document_ref.clone()).flatten();
                    if supported
                        && unchanged
                        && current.document_ref.is_some()
                        && matches!(old.status.as_str(), "ready" | "needs_review")
                    {
                        current.status.clone_from(&old.status);
                        current.reason.clone_from(&old.reason);
                    } else if supported && old.status == "processing" {
                        current.status = "failed".to_owned();
                        current.reason = Some("interrupted".to_owned());
                    } else if supported && unchanged && old.status == "failed" {
                        current.status.clone_from(&old.status);
                        current.reason.clone_from(&old.reason);
                    }
                }
                entries.push(current);
            } else {
                entries.push(entry(
                    &relative_path,
                    "special",
                    "excluded",
                    Some("special_file"),
                    None,
                ));
            }
        }
    }

    entries.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    let inventory = LocalDossierInventory {
        dossier_ref,
        entries,
        complete,
    };
    let dossier = IndexedDossier::new(
        root,
        root_capability,
        paths,
        inventory.dossier_ref.clone(),
        complete,
        inventory.clone(),
        fingerprints,
        source_keys,
    );
    Ok((inventory, dossier))
}

fn file_fingerprint(root: &Dir, relative_path: &Path) -> io::Result<FileFingerprint> {
    let mut options = cap_std::fs::OpenOptions::new();
    options.read(true).nonblock(true);
    let file = root.open_with(relative_path, &options)?.into_std();
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let mut file = file;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(FileFingerprint {
        content_blake3: hasher.finalize().to_hex().to_string(),
    })
}

fn path_key(path: &Path) -> String {
    let mut key = String::with_capacity(path.as_os_str().as_encoded_bytes().len() * 2);
    for byte in path.as_os_str().as_encoded_bytes() {
        use std::fmt::Write as _;
        write!(&mut key, "{byte:02x}").expect("writing to String cannot fail");
    }
    key
}

fn previous_entries_by_source(
    snapshot: &LocalDossierSnapshot,
) -> HashMap<String, LocalDossierEntry> {
    let mut entries = HashMap::new();
    let mut ambiguous = std::collections::HashSet::new();
    for entry in &snapshot.inventory.entries {
        let key = snapshot
            .source_keys
            .get(&entry.reference)
            .cloned()
            .unwrap_or_else(|| path_key(Path::new(&entry.relative_path)));
        if entries.remove(&key).is_some() || ambiguous.contains(&key) {
            ambiguous.insert(key);
        } else {
            entries.insert(key, entry.clone());
        }
    }
    entries.retain(|key, _| !ambiguous.contains(key));
    entries
}

pub fn content_matches(expected: &str, bytes: &[u8]) -> bool {
    blake3::hash(bytes).to_hex().as_str() == expected
}

fn entry(
    path: &Path,
    kind: &str,
    status: &str,
    reason: Option<&str>,
    reference: Option<String>,
) -> LocalDossierEntry {
    LocalDossierEntry {
        reference: reference.unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
        document_ref: None,
        relative_path: if path.as_os_str().is_empty() {
            ".".to_owned()
        } else if let Some(path) = path.to_str() {
            path.to_owned()
        } else {
            format!("{path:?}")
        },
        kind: kind.to_owned(),
        status: status.to_owned(),
        reason: reason.map(str::to_owned),
    }
}

pub fn is_supported_document(file_name: &std::ffi::OsStr) -> bool {
    Path::new(file_name)
        .extension()
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(|extension| {
            [
                "pdf", "docx", "xlsx", "pptx", "txt", "md", "markdown", "csv", "json",
            ]
            .iter()
            .any(|allowed| extension.eq_ignore_ascii_case(allowed))
        })
}

#[cfg(test)]
mod tests {
    use super::{entry, is_supported_document, restore, scan, LocalDossierState};
    use std::{fs, io::Read, path::Path};

    #[test]
    fn inventory_marks_supported_and_unsupported_files() {
        let root = std::env::temp_dir().join(format!("hacienda-dossier-{}", uuid::Uuid::new_v4()));
        let nested = root.join("nested");
        fs::create_dir_all(&nested).expect("create synthetic directory");
        fs::write(nested.join("brief.MD"), b"synthetic").expect("create supported file");
        fs::write(nested.join("scan.pdf"), b"synthetic").expect("create OCR-dependent file");
        fs::write(root.join("secrets.exe"), b"synthetic").expect("create unsupported file");

        let (inventory, _) = scan(Path::new(&root)).expect("scan synthetic dossier");
        let markdown = inventory
            .entries
            .iter()
            .find(|entry| entry.relative_path.ends_with("brief.MD"))
            .expect("Markdown entry");
        let pdf = inventory
            .entries
            .iter()
            .find(|entry| entry.relative_path.ends_with("scan.pdf"))
            .expect("PDF entry");
        let unsupported = inventory
            .entries
            .iter()
            .find(|entry| entry.relative_path == "secrets.exe")
            .expect("unsupported entry");

        assert_eq!(markdown.status, "discovered");
        assert_eq!(pdf.status, "discovered");
        assert_eq!(unsupported.status, "excluded");
        assert!(inventory.complete);
        fs::remove_dir_all(root).expect("remove synthetic directory");
    }

    #[cfg(unix)]
    #[test]
    fn inventory_does_not_follow_symlinks_outside_the_root() {
        use std::os::unix::fs::symlink;

        let base = std::env::temp_dir().join(format!("hacienda-dossier-{}", uuid::Uuid::new_v4()));
        let root = base.join("root");
        fs::create_dir_all(&root).expect("create synthetic root");
        fs::write(base.join("outside.txt"), b"synthetic").expect("create outside file");
        symlink(base.join("outside.txt"), root.join("linked.txt")).expect("create symlink");

        let (inventory, _) = scan(Path::new(&root)).expect("scan synthetic dossier");
        let link = inventory
            .entries
            .iter()
            .find(|entry| entry.relative_path == "linked.txt")
            .expect("symlink entry");

        assert_eq!(link.kind, "link");
        assert_eq!(link.status, "excluded");
        assert_eq!(link.reason.as_deref(), Some("symbolic_link"));
        assert!(!inventory
            .entries
            .iter()
            .any(|entry| entry.relative_path == "outside.txt"));
        fs::remove_dir_all(base).expect("remove synthetic directory");
    }

    #[test]
    fn inventory_uses_v1_allowlist_and_rejects_other_xberg_formats() {
        assert!(is_supported_document(Path::new("document.MD").as_os_str()));
        assert!(is_supported_document(Path::new("document.pdf").as_os_str()));
        assert!(is_supported_document(
            Path::new("document.docx").as_os_str()
        ));
        for extension in ["xlsx", "pptx", "txt", "markdown", "csv", "json"] {
            assert!(is_supported_document(
                Path::new(&format!("document.{extension}")).as_os_str()
            ));
        }
        for extension in ["png", "jpg", "jpeg", "eml", "msg", "zip"] {
            assert!(!is_supported_document(
                Path::new(&format!("document.{extension}")).as_os_str()
            ));
        }
        assert!(!is_supported_document(
            Path::new("document.xyz").as_os_str()
        ));
    }

    #[tokio::test]
    async fn incomplete_inventory_cannot_resolve_a_discovered_file() {
        let root = std::env::temp_dir().join(format!("hacienda-dossier-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).expect("create synthetic directory");
        fs::write(root.join("brief.txt"), b"synthetic").expect("create synthetic file");
        let (inventory, mut dossier) = scan(&root).expect("scan synthetic dossier");
        dossier.complete = false;
        let state = LocalDossierState::default();
        state.replace(dossier).expect("save inventory");
        let entry = inventory
            .entries
            .iter()
            .find(|entry| entry.kind == "file")
            .expect("file");
        assert_eq!(
            state
                .open_entry(&inventory.dossier_ref, &entry.reference)
                .await
                .unwrap_err(),
            "Dossier inventory is incomplete"
        );
        drop(state);
        fs::remove_dir_all(root).expect("remove synthetic directory");
    }

    #[test]
    fn root_scan_error_has_a_renderable_relative_path() {
        assert_eq!(
            entry(
                Path::new(""),
                "directory",
                "failed",
                Some("unreadable_directory"),
                None
            )
            .relative_path,
            "."
        );
    }

    #[test]
    fn restored_inventory_keeps_refs_and_states_but_marks_interrupted_or_changed_files() {
        let root = std::env::temp_dir().join(format!("hacienda-dossier-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).expect("create synthetic dossier");
        let source = root.join("brief.txt");
        fs::write(&source, b"first version").expect("create synthetic file");

        let (inventory, indexed) = scan(&root).expect("scan synthetic dossier");
        let entry_ref = inventory.entries[0].reference.clone();
        let dossier_ref = inventory.dossier_ref.clone();
        let state = LocalDossierState::default();
        state.replace(indexed).expect("store inventory");
        state
            .bind_document(&dossier_ref, &entry_ref, "doc-synthetic-alias")
            .expect("bind source to opaque document alias");
        state
            .update_status(&dossier_ref, &entry_ref, "ready", None)
            .expect("persist ready status in memory");
        let ready_snapshot = state.snapshot().expect("snapshot ready inventory");
        let persisted =
            serde_json::to_vec(&ready_snapshot).expect("serialize encrypted snapshot payload");
        let ready_snapshot: super::LocalDossierSnapshot =
            serde_json::from_slice(&persisted).expect("deserialize snapshot after restart");
        let (restored, indexed) =
            restore(ready_snapshot.clone()).expect("restore unchanged dossier");
        assert_eq!(restored.dossier_ref, dossier_ref);
        assert_eq!(restored.entries[0].reference, entry_ref);
        assert_eq!(restored.entries[0].status, "ready");
        assert_eq!(
            restored.entries[0].document_ref.as_deref(),
            Some("doc-synthetic-alias")
        );

        fs::write(&source, b"changed source with another size").expect("change synthetic file");
        let (changed, _) = restore(indexed.snapshot()).expect("restore changed dossier");
        assert_eq!(changed.entries[0].reference, entry_ref);
        assert_eq!(changed.entries[0].status, "discovered");
        assert_eq!(changed.entries[0].document_ref, None);

        state
            .update_status(&dossier_ref, &entry_ref, "processing", None)
            .expect("set in-progress state");
        let interrupted_snapshot = state.snapshot().expect("snapshot in-progress state");
        let (interrupted, _) = restore(interrupted_snapshot).expect("restore interrupted dossier");
        assert_eq!(interrupted.entries[0].status, "failed");
        assert_eq!(
            interrupted.entries[0].reason.as_deref(),
            Some("interrupted")
        );

        drop(state);
        fs::remove_dir_all(root).expect("remove synthetic dossier");
    }

    #[test]
    fn same_length_content_change_with_restored_mtime_invalidates_the_alias() {
        let root = std::env::temp_dir().join(format!("hacienda-dossier-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).expect("create synthetic dossier");
        let source = root.join("brief.txt");
        fs::write(&source, b"first text").expect("write first content");
        let original_mtime = fs::metadata(&source)
            .expect("read initial metadata")
            .modified()
            .expect("read initial modification time");
        let (inventory, indexed) = scan(&root).expect("scan synthetic dossier");
        let entry_ref = inventory.entries[0].reference.clone();
        let state = LocalDossierState::default();
        state.replace(indexed).expect("install inventory");
        state
            .bind_document(&inventory.dossier_ref, &entry_ref, "doc-synthetic")
            .expect("bind synthetic document");
        state
            .update_status(&inventory.dossier_ref, &entry_ref, "ready", None)
            .expect("mark synthetic file ready");
        let snapshot = state.snapshot().expect("snapshot ready inventory");

        fs::write(&source, b"other text").expect("replace same-length content");
        fs::OpenOptions::new()
            .write(true)
            .open(&source)
            .expect("open changed source")
            .set_times(fs::FileTimes::new().set_modified(original_mtime))
            .expect("restore original modification time");
        let (changed, _) = restore(snapshot).expect("restore changed source");
        assert_eq!(changed.entries[0].status, "discovered");
        assert_eq!(changed.entries[0].document_ref, None);
        drop(state);
        fs::remove_dir_all(root).expect("remove synthetic dossier");
    }

    #[tokio::test]
    async fn opened_source_bytes_are_checked_against_the_scanned_content() {
        let root = std::env::temp_dir().join(format!("hacienda-dossier-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).expect("create synthetic dossier");
        let source = root.join("brief.txt");
        fs::write(&source, b"scanned bytes").expect("write initial bytes");
        let (inventory, indexed) = scan(&root).expect("scan synthetic dossier");
        let entry_ref = inventory.entries[0].reference.clone();
        let state = LocalDossierState::default();
        state.replace(indexed).expect("install inventory");
        fs::write(&source, b"changed bytes").expect("change source after scan");
        let (_, mut file, fingerprint) = state
            .open_entry(&inventory.dossier_ref, &entry_ref)
            .await
            .expect("open scanned source");
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).expect("read open source");
        assert!(!super::content_matches(&fingerprint, &bytes));
        drop(file);
        drop(state);
        fs::remove_dir_all(root).expect("remove synthetic dossier");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn colliding_lossy_paths_keep_distinct_file_references_and_bindings() {
        use std::os::unix::ffi::OsStringExt;

        let root = std::env::temp_dir().join(format!("hacienda-dossier-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).expect("create synthetic dossier");
        let invalid_name = std::ffi::OsString::from_vec(b"report\xff.txt".to_vec());
        let invalid_path = root.join(invalid_name);
        let valid_path = root.join("report�.txt");
        fs::write(&invalid_path, b"invalid-name").expect("write non-UTF8 name");
        fs::write(&valid_path, b"valid-name").expect("write valid UTF-8 name");

        let (inventory, indexed) = scan(&root).expect("scan synthetic dossier");
        let same_display_path = inventory
            .entries
            .iter()
            .filter(|entry| entry.kind == "file")
            .collect::<Vec<_>>();
        assert_eq!(same_display_path.len(), 2);
        assert_ne!(
            same_display_path[0].reference,
            same_display_path[1].reference
        );
        assert_ne!(
            same_display_path[0].relative_path,
            same_display_path[1].relative_path
        );
        let snapshot = indexed.snapshot();
        let (_, restored) = restore(snapshot).expect("restore colliding path keys");
        let state = LocalDossierState::default();
        state.replace(restored).expect("install restored inventory");
        let mut opened_contents = Vec::new();
        for entry in same_display_path {
            if let Ok((_, mut file, _)) = state
                .open_entry(&inventory.dossier_ref, &entry.reference)
                .await
            {
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes).expect("read bound file");
                opened_contents.push(bytes);
            }
        }
        assert_eq!(opened_contents, vec![b"valid-name".to_vec()]);
        fs::remove_dir_all(root).expect("remove synthetic dossier");
    }

    #[test]
    fn legacy_ready_entry_without_alias_is_restored_as_discovered() {
        let root = std::env::temp_dir().join(format!("hacienda-dossier-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).expect("create synthetic dossier");
        fs::write(root.join("brief.txt"), b"synthetic").expect("write synthetic file");
        let (inventory, indexed) = scan(&root).expect("scan synthetic dossier");
        let state = LocalDossierState::default();
        state.replace(indexed).expect("install inventory");
        state
            .update_status(
                &inventory.dossier_ref,
                &inventory.entries[0].reference,
                "ready",
                None,
            )
            .expect("mark legacy entry ready");
        let mut legacy = serde_json::to_value(state.snapshot().expect("snapshot inventory"))
            .expect("serialize snapshot");
        legacy["format_version"] = serde_json::json!(1);
        let entry = &mut legacy["inventory"]["entries"][0];
        entry.as_object_mut().unwrap().remove("document_ref");
        entry["status"] = serde_json::json!("ready");
        for fingerprint in legacy["fingerprints"].as_object_mut().unwrap().values_mut() {
            fingerprint["length"] = serde_json::json!(8);
            fingerprint["modified_ns"] = serde_json::json!(1);
            fingerprint
                .as_object_mut()
                .unwrap()
                .remove("content_blake3");
        }
        let legacy = serde_json::from_value(legacy).expect("read legacy snapshot");
        let (restored, _) = restore(legacy).expect("restore legacy snapshot");
        assert_eq!(restored.entries[0].status, "discovered");
        assert_eq!(restored.entries[0].document_ref, None);
        drop(state);
        fs::remove_dir_all(root).expect("remove synthetic dossier");
    }

    #[test]
    fn reservation_keeps_the_same_document_reference_for_retries() {
        let root = std::env::temp_dir().join(format!("hacienda-dossier-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).expect("create synthetic dossier");
        fs::write(root.join("brief.txt"), b"synthetic").expect("write synthetic file");
        let (inventory, indexed) = scan(&root).expect("scan synthetic dossier");
        let state = LocalDossierState::default();
        state.replace(indexed).expect("install inventory");
        let entry_ref = &inventory.entries[0].reference;
        let first = state
            .reserve_document_ref(&inventory.dossier_ref, entry_ref, "doc-stable")
            .expect("reserve first document reference");
        let retry = state
            .reserve_document_ref(&inventory.dossier_ref, entry_ref, "doc-new-random")
            .expect("reserve retry document reference");
        assert_eq!(first, retry);
        drop(state);
        fs::remove_dir_all(root).expect("remove synthetic dossier");
    }

    #[tokio::test]
    async fn dossier_command_gate_serializes_whole_snapshot_updates() {
        let state = LocalDossierState::default();
        let guard = state.serialize_commands().await;
        assert!(state.commands.try_lock().is_err());
        drop(guard);
        assert!(state.commands.try_lock().is_ok());
    }
}
