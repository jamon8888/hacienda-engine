use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
};

const MAX_DOSSIER_ENTRIES: usize = 20_000;
const MAX_DOSSIER_DEPTH: usize = 128;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LocalDossierEntry {
    pub reference: String,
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
    fingerprints: HashMap<String, FileFingerprint>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct FileFingerprint {
    length: u64,
    modified_ns: Option<u128>,
}

#[derive(Debug)]
pub struct IndexedDossier {
    reference: String,
    root: PathBuf,
    paths: HashMap<String, PathBuf>,
    complete: bool,
    inventory: LocalDossierInventory,
    fingerprints: HashMap<String, FileFingerprint>,
}

#[derive(Default)]
pub struct LocalDossierState(Mutex<Option<IndexedDossier>>);

impl LocalDossierState {
    pub fn replace(&self, dossier: IndexedDossier) -> Result<(), String> {
        *self
            .0
            .lock()
            .map_err(|_| "Dossier inventory is unavailable".to_owned())? = Some(dossier);
        Ok(())
    }

    pub fn snapshot(&self) -> Result<LocalDossierSnapshot, String> {
        let guard = self
            .0
            .lock()
            .map_err(|_| "Dossier inventory is unavailable".to_owned())?;
        let dossier = guard
            .as_ref()
            .ok_or_else(|| "Dossier inventory is no longer available".to_owned())?;
        Ok(LocalDossierSnapshot {
            format_version: 1,
            root: dossier.root.clone(),
            inventory: dossier.inventory.clone(),
            fingerprints: dossier.fingerprints.clone(),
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
            .0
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

    pub fn path_for(&self, dossier_ref: &str, entry_ref: &str) -> Result<PathBuf, String> {
        let guard = self
            .0
            .lock()
            .map_err(|_| "Dossier inventory is unavailable".to_owned())?;
        let dossier = guard
            .as_ref()
            .filter(|dossier| dossier.reference == dossier_ref)
            .ok_or_else(|| "Dossier inventory is no longer available".to_owned())?;
        if !dossier.complete {
            return Err("Dossier inventory is incomplete".to_owned());
        }
        let path = dossier
            .paths
            .get(entry_ref)
            .ok_or_else(|| "Dossier entry is unavailable".to_owned())?;
        validate_indexed_file(&dossier.root, path)
    }
}

impl IndexedDossier {
    fn new(
        root: PathBuf,
        paths: HashMap<String, PathBuf>,
        reference: String,
        complete: bool,
        inventory: LocalDossierInventory,
        fingerprints: HashMap<String, FileFingerprint>,
    ) -> Self {
        Self {
            root,
            paths,
            reference,
            complete,
            inventory,
            fingerprints,
        }
    }

    pub fn snapshot(&self) -> LocalDossierSnapshot {
        LocalDossierSnapshot {
            format_version: 1,
            root: self.root.clone(),
            inventory: self.inventory.clone(),
            fingerprints: self.fingerprints.clone(),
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
    if snapshot.format_version != 1 {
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

    let dossier_ref = previous
        .as_ref()
        .map(|snapshot| snapshot.inventory.dossier_ref.clone())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let prior_entries = previous.as_ref().map(|snapshot| {
        snapshot
            .inventory
            .entries
            .iter()
            .map(|entry| (entry.relative_path.clone(), entry.clone()))
            .collect::<HashMap<_, _>>()
    });
    let prior_fingerprints = previous
        .map(|snapshot| snapshot.fingerprints)
        .unwrap_or_default();
    let mut paths = HashMap::new();
    let mut fingerprints = HashMap::new();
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
                entries.push(entry(&relative_path, "directory", "discovered", None, None));
                pending.push((path, relative_path, depth + 1));
            } else if metadata.is_file() {
                let supported = is_supported_document(&file_name);
                let fingerprint = file_fingerprint(&metadata);
                let old_entry = prior_entries
                    .as_ref()
                    .and_then(|entries| entries.get(&relative_path.to_string_lossy().to_string()));
                let unchanged = old_entry.is_some_and(|old| {
                    old.kind == "file"
                        && prior_fingerprints.get(&old.relative_path) == Some(&fingerprint)
                });
                let reference = if old_entry.is_some_and(|old| old.kind == "file") {
                    old_entry.expect("checked prior entry").reference.clone()
                } else {
                    uuid::Uuid::new_v4().to_string()
                };
                if supported {
                    paths.insert(reference.clone(), path);
                    fingerprints.insert(relative_path.to_string_lossy().into_owned(), fingerprint);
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
                if let Some(old) = old_entry.filter(|old| old.kind == "file") {
                    if supported
                        && unchanged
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
        paths,
        inventory.dossier_ref.clone(),
        complete,
        inventory.clone(),
        fingerprints,
    );
    Ok((inventory, dossier))
}

fn file_fingerprint(metadata: &fs::Metadata) -> FileFingerprint {
    FileFingerprint {
        length: metadata.len(),
        modified_ns: metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_nanos()),
    }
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
        relative_path: if path.as_os_str().is_empty() {
            ".".to_owned()
        } else {
            path.to_string_lossy().into_owned()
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
                "pdf", "docx", "xlsx", "pptx", "txt", "md", "markdown", "csv", "json", "png",
                "jpg", "jpeg",
            ]
            .iter()
            .any(|allowed| extension.eq_ignore_ascii_case(allowed))
        })
}

fn validate_indexed_file(root: &Path, path: &Path) -> Result<PathBuf, String> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|_| "Dossier entry is no longer available".to_owned())?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err("Dossier entry is not a regular file".to_owned());
    }
    let canonical = path
        .canonicalize()
        .map_err(|_| "Dossier entry is no longer available".to_owned())?;
    if !canonical.starts_with(root) {
        return Err("Dossier entry is outside the selected folder".to_owned());
    }
    Ok(canonical)
}

#[cfg(test)]
mod tests {
    use super::{entry, is_supported_document, restore, scan, LocalDossierState};
    use std::{fs, path::Path};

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
        for extension in [
            "xlsx", "pptx", "txt", "markdown", "csv", "json", "png", "jpg", "jpeg",
        ] {
            assert!(is_supported_document(
                Path::new(&format!("document.{extension}")).as_os_str()
            ));
        }
        for extension in ["eml", "msg", "zip", "gif", "webp", "svg"] {
            assert!(!is_supported_document(
                Path::new(&format!("document.{extension}")).as_os_str()
            ));
        }
        assert!(!is_supported_document(
            Path::new("document.xyz").as_os_str()
        ));
    }

    #[test]
    fn incomplete_inventory_cannot_resolve_a_discovered_file() {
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
                .path_for(&inventory.dossier_ref, &entry.reference)
                .unwrap_err(),
            "Dossier inventory is incomplete"
        );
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
        fs::write(root.join("notes.md"), b"second file").expect("create second file");

        let (inventory, indexed) = scan(&root).expect("scan synthetic dossier");
        let entry_ref = inventory
            .entries
            .iter()
            .find(|entry| entry.relative_path == "brief.txt")
            .expect("first entry")
            .reference
            .clone();
        let dossier_ref = inventory.dossier_ref.clone();
        let state = LocalDossierState::default();
        state.replace(indexed).expect("store inventory");
        state
            .update_status(&dossier_ref, &entry_ref, "ready", None)
            .expect("persist ready status in memory");
        let ready_snapshot = state.snapshot().expect("snapshot ready inventory");
        let (restored, indexed) =
            restore(ready_snapshot.clone()).expect("restore unchanged dossier");
        assert_eq!(restored.dossier_ref, dossier_ref);
        assert_eq!(restored.entries[0].reference, entry_ref);
        assert_eq!(restored.entries[0].status, "ready");

        fs::write(&source, b"changed source with another size").expect("change synthetic file");
        let (changed, _) = restore(indexed.snapshot()).expect("restore changed dossier");
        assert_eq!(changed.entries[0].reference, entry_ref);
        assert_eq!(changed.entries[0].status, "discovered");

        state
            .update_status(&dossier_ref, &entry_ref, "processing", None)
            .expect("set in-progress state");
        let interrupted_snapshot = state.snapshot().expect("snapshot in-progress state");
        let (interrupted, _) = restore(interrupted_snapshot).expect("restore interrupted dossier");
        let active = interrupted
            .entries
            .iter()
            .find(|entry| entry.reference == entry_ref)
            .unwrap();
        let unprocessed = interrupted
            .entries
            .iter()
            .find(|entry| entry.relative_path == "notes.md")
            .unwrap();
        assert_eq!(active.status, "failed");
        assert_eq!(active.reason.as_deref(), Some("interrupted"));
        assert_eq!(unprocessed.status, "discovered");

        fs::remove_dir_all(root).expect("remove synthetic dossier");
    }
}
