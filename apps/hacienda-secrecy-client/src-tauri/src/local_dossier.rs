use crate::vault_integration::MAX_LOCAL_DOSSIER_STATE_BYTES;
use cap_fs_ext::OpenOptionsSyncExt;
use cap_std::{ambient_authority, fs::Dir};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs,
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

const MAX_DOSSIER_ENTRIES: usize = 20_000;
const MAX_DOSSIER_DEPTH: usize = 128;
const TERMINAL_STATUS_RESERVE_BYTES: usize = 16;
const SNAPSHOT_FORMAT_VERSION: u32 = 1;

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
    modified_ns: Option<i128>,
    #[serde(default)]
    content_hash: Option<String>,
}

pub struct IndexedDossier {
    reference: String,
    root: Dir,
    root_path: PathBuf,
    paths: HashMap<String, PathBuf>,
    complete: bool,
    inventory: LocalDossierInventory,
    fingerprints: HashMap<String, FileFingerprint>,
}

#[derive(Clone, Default)]
pub struct LocalDossierState {
    dossier: std::sync::Arc<Mutex<Option<IndexedDossier>>>,
    operations: std::sync::Arc<tokio::sync::Mutex<()>>,
    recovery_required: Arc<AtomicBool>,
}

impl LocalDossierState {
    pub fn mark_recovery_required(&self) {
        self.recovery_required.store(true, Ordering::Release);
    }

    pub fn recovery_required(&self) -> bool {
        self.recovery_required.load(Ordering::Acquire)
    }

    pub async fn lock_operations(&self) -> tokio::sync::OwnedMutexGuard<()> {
        std::sync::Arc::clone(&self.operations).lock_owned().await
    }

    pub fn replace(&self, dossier: IndexedDossier) -> Result<(), String> {
        *self
            .dossier
            .lock()
            .map_err(|_| "Dossier inventory is unavailable".to_owned())? = Some(dossier);
        Ok(())
    }

    pub fn current_inventory(&self) -> Result<Option<LocalDossierInventory>, String> {
        Ok(self
            .dossier
            .lock()
            .map_err(|_| "Dossier inventory is unavailable".to_owned())?
            .as_ref()
            .map(|dossier| dossier.inventory.clone()))
    }

    pub fn snapshot(&self) -> Result<LocalDossierSnapshot, String> {
        let guard = self
            .dossier
            .lock()
            .map_err(|_| "Dossier inventory is unavailable".to_owned())?;
        let dossier = guard
            .as_ref()
            .ok_or_else(|| "Dossier inventory is no longer available".to_owned())?;
        Ok(dossier.snapshot())
    }

    pub fn update_status(
        &self,
        dossier_ref: &str,
        entry_ref: &str,
        status: &str,
        reason: Option<&str>,
    ) -> Result<(), String> {
        if !matches!(
            status,
            "discovered" | "processing" | "ready" | "needs_review" | "failed"
        ) {
            return Err("Invalid dossier processing status".to_owned());
        }
        let mut guard = self
            .dossier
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

    pub fn begin_processing(
        &self,
        dossier_ref: &str,
        entry_ref: &str,
    ) -> Result<LocalDossierEntry, String> {
        let mut guard = self
            .dossier
            .lock()
            .map_err(|_| "Dossier inventory is unavailable".to_owned())?;
        let dossier = guard
            .as_mut()
            .filter(|dossier| dossier.reference == dossier_ref)
            .ok_or_else(|| "Dossier inventory is no longer available".to_owned())?;
        let previous = {
            let entry = dossier
                .inventory
                .entries
                .iter_mut()
                .find(|entry| entry.reference == entry_ref && entry.kind == "file")
                .ok_or_else(|| "Dossier entry is unavailable".to_owned())?;
            if !is_ingestion_eligible(entry) {
                return Err("Dossier entry is not eligible for ingestion".to_owned());
            }
            let previous = entry.clone();
            entry.status = "processing".to_owned();
            entry.reason = None;
            previous
        };
        if let Err(error) = ensure_terminal_status_reserve(dossier) {
            let Some(entry) = dossier
                .inventory
                .entries
                .iter_mut()
                .find(|entry| entry.reference == entry_ref && entry.kind == "file")
            else {
                return Err("Dossier entry is unavailable".to_owned());
            };
            entry.status = previous.status.clone();
            entry.reason.clone_from(&previous.reason);
            return Err(error);
        }
        Ok(previous)
    }

    pub fn entry_unchanged(&self, dossier_ref: &str, entry_ref: &str) -> Result<bool, String> {
        let (root, relative_path, expected) = {
            let guard = self
                .dossier
                .lock()
                .map_err(|_| "Dossier inventory is unavailable".to_owned())?;
            let dossier = guard
                .as_ref()
                .filter(|dossier| dossier.reference == dossier_ref)
                .ok_or_else(|| "Dossier inventory is no longer available".to_owned())?;
            let relative_path = dossier
                .paths
                .get(entry_ref)
                .ok_or_else(|| "Dossier entry is unavailable".to_owned())?
                .clone();
            let relative_key = relative_path
                .to_str()
                .ok_or_else(|| "Dossier entry path is invalid".to_owned())?;
            let expected = dossier
                .fingerprints
                .get(relative_key)
                .cloned()
                .ok_or_else(|| "Dossier entry fingerprint is unavailable".to_owned())?;
            let root = dossier
                .root
                .try_clone()
                .map_err(|_| "Dossier entry cannot be safely checked".to_owned())?;
            (root, relative_path, expected)
        };
        let Ok(mut file) = open_file_nonblocking(&root, &relative_path) else {
            return Ok(false);
        };
        let Ok(metadata) = file.metadata() else {
            return Ok(false);
        };
        if !metadata.is_file() {
            return Ok(false);
        }
        let Ok(actual) = fingerprint_open_file(&mut file, &metadata) else {
            return Ok(false);
        };
        Ok(same_file_version(&expected, &actual))
    }

    pub async fn open_entry(
        &self,
        dossier_ref: &str,
        entry_ref: &str,
    ) -> Result<(String, fs::File, String), String> {
        let (root, relative_path, filename, expected_fingerprint) = {
            let guard = self
                .dossier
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
            let relative_key = relative_path
                .to_str()
                .ok_or_else(|| "Dossier entry path is invalid".to_owned())?;
            let expected_fingerprint = dossier
                .fingerprints
                .get(relative_key)
                .cloned()
                .ok_or_else(|| "Dossier entry fingerprint is unavailable".to_owned())?;
            let filename = relative_path
                .file_name()
                .and_then(std::ffi::OsStr::to_str)
                .filter(|name| is_supported_document(std::ffi::OsStr::new(name)))
                .ok_or_else(|| "Dossier entry is not a supported document".to_owned())?
                .to_owned();
            let root = dossier.root.try_clone().map_err(|error| {
                tracing::error!(entry_ref, %error, "Could not duplicate dossier capability; rescan the folder and verify it is accessible");
                "Dossier entry cannot be safely opened. Rescan the folder and verify access.".to_owned()
            })?;
            (root, relative_path.clone(), filename, expected_fingerprint)
        };

        let expected_content_hash = expected_fingerprint
            .content_hash
            .clone()
            .ok_or_else(|| "Dossier entry fingerprint is unavailable".to_owned())?;
        let opaque_ref = entry_ref.to_owned();
        let file = tokio::task::spawn_blocking(move || {
            // The capability keeps resolution beneath the selected directory. The
            // nonblocking flag makes a substituted Unix FIFO return immediately;
            // the opened handle is still checked before any content is read.
            let mut options = cap_std::fs::OpenOptions::new();
            options.read(true).nonblock(true);
            let file = root.open_with(relative_path, &options)?;
            if !file.metadata()?.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "opened dossier entry is not a regular file",
                ));
            }
            let metadata = file.metadata()?;
            let mut file = file;
            let actual_fingerprint = fingerprint_open_file(&mut file, &metadata)?;
            if actual_fingerprint.modified_ns.is_none()
                || actual_fingerprint != expected_fingerprint
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "dossier source changed after inventory",
                ));
            }
            Ok::<_, io::Error>(file.into_std())
        })
        .await
        .map_err(|error| {
            tracing::error!(entry_ref = %opaque_ref, %error, "Dossier open worker failed; rescan the folder and retry");
            "Dossier entry cannot be safely opened. Rescan the folder and verify access.".to_owned()
        })?
        .map_err(|error| {
            if error.kind() == io::ErrorKind::InvalidData {
                return "Dossier source changed after inventory".to_owned();
            }
            tracing::error!(entry_ref = %opaque_ref, %error, "Could not open dossier entry inside its directory capability; verify permissions and replace non-regular entries");
            "Dossier entry cannot be safely opened. Rescan the folder and verify access.".to_owned()
        })?;

        Ok((filename, file, expected_content_hash))
    }
}

impl IndexedDossier {
    fn new(
        root: Dir,
        root_path: PathBuf,
        paths: HashMap<String, PathBuf>,
        reference: String,
        complete: bool,
        inventory: LocalDossierInventory,
        fingerprints: HashMap<String, FileFingerprint>,
    ) -> Self {
        Self {
            root,
            root_path,
            paths,
            reference,
            complete,
            inventory,
            fingerprints,
        }
    }

    pub fn snapshot(&self) -> LocalDossierSnapshot {
        LocalDossierSnapshot {
            format_version: SNAPSHOT_FORMAT_VERSION,
            root: self.root_path.clone(),
            inventory: self.inventory.clone(),
            fingerprints: self.fingerprints.clone(),
        }
    }
}

pub fn scan(root: &Path) -> Result<(LocalDossierInventory, IndexedDossier), String> {
    let root = root
        .canonicalize()
        .map_err(|_| "Selected dossier cannot be opened".to_owned())?;
    if root.to_str().is_none() {
        return Err("Dossier root path must use UTF-8 characters".to_owned());
    }
    if !root.is_dir() {
        return Err("Selected path is not a directory".to_owned());
    }
    let root_capability = Dir::open_ambient_dir(&root, ambient_authority())
        .map_err(|_| "Selected dossier cannot be opened".to_owned())?;

    let result = scan_canonical(root, root_capability, None)?;
    ensure_terminal_status_reserve(&result.1)?;
    Ok(result)
}

pub fn restore(
    snapshot: LocalDossierSnapshot,
) -> Result<(LocalDossierInventory, IndexedDossier), String> {
    if snapshot.format_version != SNAPSHOT_FORMAT_VERSION {
        return Err("Saved dossier state version is unsupported".to_owned());
    }
    let root = snapshot.root.canonicalize().map_err(|error| {
        tracing::error!(%error, "Could not resolve saved dossier source");
        "Saved dossier source is unavailable".to_owned()
    })?;
    if root != snapshot.root {
        return Err("Saved dossier source changed; select it again".to_owned());
    }
    let root_capability = Dir::open_ambient_dir(&root, ambient_authority()).map_err(|error| {
        tracing::error!(%error, "Could not open saved dossier source");
        "Saved dossier source is unavailable".to_owned()
    })?;
    let result = scan_canonical(root, root_capability, Some(snapshot))?;
    ensure_terminal_status_reserve(&result.1)?;
    Ok(result)
}

fn ensure_terminal_status_reserve(dossier: &IndexedDossier) -> Result<(), String> {
    let bytes = serde_json::to_vec(&dossier.snapshot())
        .map_err(|_| "Dossier inventory cannot be sized".to_owned())?;
    if bytes.len() > snapshot_size_limit(&dossier.inventory) {
        return Err(
            "Dossier inventory has insufficient encrypted space for ingestion status updates; narrow the folder and scan again"
                .to_owned(),
        );
    }
    Ok(())
}

fn is_ingestion_eligible(entry: &LocalDossierEntry) -> bool {
    entry.status == "discovered"
        || (entry.status == "failed"
            && matches!(
                entry.reason.as_deref(),
                Some("processing_failed" | "interrupted")
            ))
}

fn snapshot_size_limit(inventory: &LocalDossierInventory) -> usize {
    let pending_entries = inventory
        .entries
        .iter()
        .filter(|entry| {
            entry.kind == "file" && (is_ingestion_eligible(entry) || entry.status == "processing")
        })
        .count();
    let reserve = if inventory.complete {
        pending_entries.saturating_mul(TERMINAL_STATUS_RESERVE_BYTES)
    } else {
        0
    };
    MAX_LOCAL_DOSSIER_STATE_BYTES.saturating_sub(reserve)
}

fn scan_canonical(
    root_path: PathBuf,
    root_capability: Dir,
    previous: Option<LocalDossierSnapshot>,
) -> Result<(LocalDossierInventory, IndexedDossier), String> {
    let prior_entries = previous.as_ref().map(|snapshot| {
        snapshot
            .inventory
            .entries
            .iter()
            .map(|entry| (entry.relative_path.clone(), entry.clone()))
            .collect::<HashMap<_, _>>()
    });
    let prior_fingerprints = previous
        .as_ref()
        .map(|snapshot| snapshot.fingerprints.clone())
        .unwrap_or_default();

    let dossier_ref = previous
        .map(|snapshot| snapshot.inventory.dossier_ref)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let mut paths = HashMap::new();
    let mut fingerprints = HashMap::new();
    let mut entries = Vec::new();
    let mut complete = true;
    let mut pending = vec![(PathBuf::new(), 0_usize)];

    while let Some((relative_directory, depth)) = pending.pop() {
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

        let directory = if relative_directory.as_os_str().is_empty() {
            Path::new(".")
        } else {
            relative_directory.as_path()
        };
        let children = match root_capability.read_dir(directory) {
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
            // shortcut: reject non-UTF-8 paths, upgrade when snapshots can persist lossless native-path identities.
            let Some(relative_key) = relative_path.to_str() else {
                complete = false;
                entries.push(entry(
                    &relative_path,
                    "unknown",
                    "failed",
                    Some("invalid_path"),
                    None,
                ));
                continue;
            };
            let file_type = match child.file_type() {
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

            if file_type.is_symlink() {
                entries.push(entry(
                    &relative_path,
                    "link",
                    "excluded",
                    Some("symbolic_link"),
                    None,
                ));
            } else if file_type.is_dir() {
                entries.push(entry(&relative_path, "directory", "discovered", None, None));
                pending.push((relative_path, depth + 1));
            } else if file_type.is_file() {
                let supported = is_supported_document(&file_name);
                let fingerprint = match root_capability.symlink_metadata(&relative_path) {
                    Ok(metadata) if metadata.is_file() && supported => {
                        match open_file_nonblocking(&root_capability, &relative_path) {
                            Ok(mut file) => match file.metadata() {
                                Ok(opened_metadata) if opened_metadata.is_file() => {
                                    fingerprint_open_file(&mut file, &opened_metadata)
                                }
                                _ => Err(io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    "not a regular file",
                                )),
                            },
                            Err(error) => Err(error),
                        }
                    }
                    Ok(metadata) if metadata.is_file() => Ok(file_fingerprint(&metadata)),
                    _ => {
                        complete = false;
                        entries.push(entry(
                            &relative_path,
                            "file",
                            "failed",
                            Some("metadata_unavailable"),
                            None,
                        ));
                        continue;
                    }
                };
                let fingerprint = match fingerprint {
                    Ok(fingerprint) => fingerprint,
                    Err(_) => {
                        complete = false;
                        entries.push(entry(
                            &relative_path,
                            "file",
                            "failed",
                            Some("metadata_unavailable"),
                            None,
                        ));
                        continue;
                    }
                };
                let old_entry = prior_entries
                    .as_ref()
                    .and_then(|entries| entries.get(relative_key))
                    .filter(|old| {
                        old.kind == "file"
                            && prior_fingerprints
                                .get(&old.relative_path)
                                .is_some_and(|previous| same_file_version(previous, &fingerprint))
                    });
                let reference = old_entry
                    .map(|old| old.reference.clone())
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                if supported {
                    paths.insert(reference.clone(), relative_path.clone());
                    fingerprints.insert(relative_key.to_owned(), fingerprint);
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
                if let Some(old) = old_entry {
                    if supported && matches!(old.status.as_str(), "ready" | "needs_review") {
                        if prior_fingerprints
                            .get(&old.relative_path)
                            .is_some_and(|fingerprint| fingerprint.content_hash.is_none())
                        {
                            current.status = "failed".to_owned();
                            current.reason = Some("outcome_uncertain".to_owned());
                        } else {
                            current.status.clone_from(&old.status);
                            current.reason.clone_from(&old.reason);
                        }
                    } else if supported && old.status == "processing" {
                        current.status = "failed".to_owned();
                        current.reason = Some("outcome_uncertain".to_owned());
                    } else if supported && old.status == "failed" {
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
        root_capability,
        root_path,
        paths,
        inventory.dossier_ref.clone(),
        complete,
        inventory.clone(),
        fingerprints,
    );
    Ok((inventory, dossier))
}

fn file_fingerprint(metadata: &cap_std::fs::Metadata) -> FileFingerprint {
    FileFingerprint {
        length: metadata.len(),
        modified_ns: metadata
            .modified()
            .ok()
            .map(|time| signed_ns_since_epoch(time.into_std())),
        content_hash: None,
    }
}

fn fingerprint_open_file(
    file: &mut cap_std::fs::File,
    metadata: &cap_std::fs::Metadata,
) -> io::Result<FileFingerprint> {
    let mut hasher = blake3::Hasher::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    file.seek(SeekFrom::Start(0))?;
    let after = file.metadata()?;
    if after.len() != metadata.len() || after.modified().ok() != metadata.modified().ok() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "file changed while hashing",
        ));
    }
    Ok(FileFingerprint {
        length: metadata.len(),
        modified_ns: metadata
            .modified()
            .ok()
            .map(|time| signed_ns_since_epoch(time.into_std())),
        content_hash: Some(hasher.finalize().to_hex().to_string()),
    })
}

fn open_file_nonblocking(root: &Dir, path: &Path) -> io::Result<cap_std::fs::File> {
    let mut options = cap_std::fs::OpenOptions::new();
    options.read(true).nonblock(true);
    root.open_with(path, &options)
}

fn signed_ns_since_epoch(time: std::time::SystemTime) -> i128 {
    match time.duration_since(std::time::UNIX_EPOCH) {
        Ok(duration) => duration.as_nanos() as i128,
        Err(error) => -(error.duration().as_nanos() as i128),
    }
}

fn same_file_version(previous: &FileFingerprint, current: &FileFingerprint) -> bool {
    previous.modified_ns.is_some()
        && previous.length == current.length
        && previous.modified_ns == current.modified_ns
        && match (&previous.content_hash, &current.content_hash) {
            (Some(previous), Some(current)) => previous == current,
            // Upgrade metadata-only snapshots once, then persist the content hash.
            (None, Some(_)) | (None, None) => true,
            (Some(_), None) => false,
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
                "pdf", "docx", "xlsx", "pptx", "txt", "md", "markdown", "csv", "json",
            ]
            .iter()
            .any(|allowed| extension.eq_ignore_ascii_case(allowed))
        })
}

#[cfg(test)]
mod tests {
    use super::{
        ensure_terminal_status_reserve, entry, is_supported_document, restore, same_file_version,
        scan, signed_ns_since_epoch, snapshot_size_limit, FileFingerprint, IndexedDossier,
        LocalDossierInventory, LocalDossierState, MAX_LOCAL_DOSSIER_STATE_BYTES,
        TERMINAL_STATUS_RESERVE_BYTES,
    };
    use cap_std::{ambient_authority, fs::Dir};
    use std::{
        collections::HashMap,
        fs,
        path::Path,
        time::{Duration, UNIX_EPOCH},
    };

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

    #[cfg(target_os = "linux")]
    #[test]
    fn scan_reports_non_utf8_root_paths_before_serializing_the_snapshot() {
        use std::os::unix::ffi::OsStringExt;

        let root = std::env::temp_dir().join(std::ffi::OsString::from_vec(vec![
            b'h', b'a', b'c', b'i', b'e', b'n', b'd', b'a', b'-', 0xff,
        ]));
        fs::create_dir(&root).expect("create synthetic non-UTF-8 directory");

        let error = scan(&root).err().expect("non-UTF-8 root is rejected");
        assert_eq!(error, "Dossier root path must use UTF-8 characters");

        fs::remove_dir(&root).expect("remove synthetic non-UTF-8 directory");
    }

    #[test]
    fn snapshot_size_reserves_terminal_status_growth_only_for_ingestable_entries() {
        let inventory = |status, reason| LocalDossierInventory {
            dossier_ref: "dossier".to_owned(),
            entries: vec![entry(
                Path::new("brief.pdf"),
                "file",
                status,
                reason,
                Some("entry".to_owned()),
            )],
            complete: true,
        };

        assert_eq!(
            snapshot_size_limit(&inventory("discovered", None)),
            MAX_LOCAL_DOSSIER_STATE_BYTES - TERMINAL_STATUS_RESERVE_BYTES
        );
        assert_eq!(
            snapshot_size_limit(&inventory("failed", Some("interrupted"))),
            MAX_LOCAL_DOSSIER_STATE_BYTES - TERMINAL_STATUS_RESERVE_BYTES
        );
        assert_eq!(
            snapshot_size_limit(&inventory("processing", None)),
            MAX_LOCAL_DOSSIER_STATE_BYTES - TERMINAL_STATUS_RESERVE_BYTES
        );
        assert_eq!(
            snapshot_size_limit(&inventory("failed", Some("outcome_uncertain"))),
            MAX_LOCAL_DOSSIER_STATE_BYTES
        );
        assert_eq!(
            snapshot_size_limit(&inventory("ready", None)),
            MAX_LOCAL_DOSSIER_STATE_BYTES
        );

        let two_entries = LocalDossierInventory {
            dossier_ref: "dossier".to_owned(),
            entries: vec![
                entry(
                    Path::new("first.pdf"),
                    "file",
                    "discovered",
                    None,
                    Some("one".to_owned()),
                ),
                entry(
                    Path::new("second.pdf"),
                    "file",
                    "discovered",
                    None,
                    Some("two".to_owned()),
                ),
            ],
            complete: true,
        };
        assert_eq!(
            snapshot_size_limit(&two_entries),
            MAX_LOCAL_DOSSIER_STATE_BYTES - 2 * TERMINAL_STATUS_RESERVE_BYTES
        );

        let mut incomplete = two_entries;
        incomplete.complete = false;
        assert_eq!(
            snapshot_size_limit(&incomplete),
            MAX_LOCAL_DOSSIER_STATE_BYTES
        );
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

    #[cfg(unix)]
    #[tokio::test]
    async fn open_entry_rejects_a_file_replaced_by_an_external_symlink() {
        use std::os::unix::fs::symlink;

        let base = std::env::temp_dir().join(format!("hacienda-dossier-{}", uuid::Uuid::new_v4()));
        let root = base.join("root");
        fs::create_dir_all(&root).expect("create synthetic root");
        let entry_path = root.join("brief.txt");
        fs::write(&entry_path, b"inside").expect("create indexed file");
        let outside_path = base.join("outside.txt");
        fs::write(&outside_path, b"outside").expect("create outside file");

        let (inventory, dossier) = scan(Path::new(&root)).expect("scan synthetic dossier");
        let file_ref = inventory
            .entries
            .iter()
            .find(|entry| entry.relative_path == "brief.txt")
            .expect("indexed file")
            .reference
            .clone();
        let state = LocalDossierState::default();
        state.replace(dossier).expect("save inventory");

        fs::remove_file(&entry_path).expect("remove indexed file");
        symlink(&outside_path, &entry_path).expect("replace with external symlink");
        assert!(state
            .open_entry(&inventory.dossier_ref, &file_ref)
            .await
            .is_err());

        fs::remove_dir_all(base).expect("remove synthetic directory");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn open_entry_returns_the_handle_ingestion_will_read() {
        use std::io::Read;

        let root = std::env::temp_dir().join(format!("hacienda-dossier-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).expect("create synthetic directory");
        let entry_path = root.join("brief.txt");
        fs::write(&entry_path, b"original bytes").expect("create indexed file");

        let (inventory, dossier) = scan(Path::new(&root)).expect("scan synthetic dossier");
        let file_ref = inventory
            .entries
            .iter()
            .find(|entry| entry.relative_path == "brief.txt")
            .expect("indexed file")
            .reference
            .clone();
        let state = LocalDossierState::default();
        state.replace(dossier).expect("save inventory");
        let (filename, mut file, expected_hash) = state
            .open_entry(&inventory.dossier_ref, &file_ref)
            .await
            .expect("open indexed file");

        fs::remove_file(&entry_path).expect("replace indexed path");
        fs::write(&entry_path, b"replacement bytes").expect("write replacement file");
        let mut contents = Vec::new();
        file.read_to_end(&mut contents)
            .expect("read retained handle");
        assert_eq!(filename, "brief.txt");
        assert_eq!(contents, b"original bytes");
        assert_eq!(
            expected_hash,
            blake3::hash(b"original bytes").to_hex().to_string()
        );

        fs::remove_dir_all(root).expect("remove synthetic directory");
    }

    #[test]
    fn only_discovered_and_safe_failures_can_start_ingestion() {
        let root = std::env::temp_dir().join(format!("hacienda-dossier-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).expect("create synthetic dossier");
        fs::write(root.join("brief.txt"), b"synthetic").expect("create synthetic file");
        let (inventory, indexed) = scan(&root).expect("scan synthetic dossier");
        let dossier_ref = inventory.dossier_ref.clone();
        let entry_ref = inventory.entries[0].reference.clone();
        let state = LocalDossierState::default();
        state.replace(indexed).expect("store inventory");

        let previous = state
            .begin_processing(&dossier_ref, &entry_ref)
            .expect("start discovered file");
        assert_eq!(previous.status, "discovered");
        assert_eq!(
            state.snapshot().expect("snapshot").inventory.entries[0].status,
            "processing"
        );
        assert!(state.begin_processing(&dossier_ref, &entry_ref).is_err());

        state
            .update_status(&dossier_ref, &entry_ref, "ready", None)
            .expect("mark file ready");
        assert!(state.begin_processing(&dossier_ref, &entry_ref).is_err());
        state
            .update_status(
                &dossier_ref,
                &entry_ref,
                "failed",
                Some("outcome_uncertain"),
            )
            .expect("mark outcome uncertain");
        assert!(state.begin_processing(&dossier_ref, &entry_ref).is_err());

        for reason in ["processing_failed", "interrupted"] {
            state
                .update_status(&dossier_ref, &entry_ref, "failed", Some(reason))
                .expect("mark retryable failure");
            assert_eq!(
                state
                    .begin_processing(&dossier_ref, &entry_ref)
                    .expect("retry safe failure")
                    .reason
                    .as_deref(),
                Some(reason)
            );
        }

        drop(state);
        fs::remove_dir_all(root).expect("remove synthetic dossier");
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
        for extension in [
            "png", "jpg", "jpeg", "eml", "msg", "zip", "gif", "webp", "svg",
        ] {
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

    #[cfg(unix)]
    #[tokio::test]
    async fn open_entry_rejects_a_fifo_without_blocking() {
        use std::{ffi::CString, os::unix::ffi::OsStrExt, time::Duration};

        let root = std::env::temp_dir().join(format!("hacienda-dossier-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).expect("create synthetic directory");
        let entry_path = root.join("brief.pdf");
        fs::write(&entry_path, b"indexed regular file").expect("create indexed file");

        let (inventory, dossier) = scan(Path::new(&root)).expect("scan synthetic dossier");
        let file_ref = inventory.entries[0].reference.clone();
        let state = LocalDossierState::default();
        state.replace(dossier).expect("save inventory");

        fs::remove_file(&entry_path).expect("remove indexed file");
        let fifo = CString::new(entry_path.as_os_str().as_bytes()).unwrap();
        // SAFETY: the path is a NUL-terminated name inside a private test directory.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);

        let opened = tokio::time::timeout(
            Duration::from_secs(2),
            state.open_entry(&inventory.dossier_ref, &file_ref),
        )
        .await
        .expect("FIFO open must not block")
        .expect_err("non-regular entries are rejected");
        assert!(opened.contains("cannot be safely opened"));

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
    fn recovery_flag_records_that_the_session_needs_restart() {
        let state = LocalDossierState::default();
        assert!(!state.recovery_required());
        state.mark_recovery_required();
        assert!(state.recovery_required());
    }

    #[test]
    fn restore_keeps_refs_and_completed_states_but_marks_changed_or_interrupted_files() {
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
            .expect("active entry")
            .reference
            .clone();
        let dossier_ref = inventory.dossier_ref.clone();
        let state = LocalDossierState::default();
        state.replace(indexed).expect("store inventory");
        state
            .update_status(&dossier_ref, &entry_ref, "ready", None)
            .expect("update ready status");
        let ready_snapshot = state.snapshot().expect("snapshot ready inventory");
        let (restored, _) = restore(ready_snapshot).expect("restore unchanged dossier");
        assert_eq!(restored.dossier_ref, dossier_ref);
        assert_eq!(restored.entries[0].reference, entry_ref);
        assert_eq!(restored.entries[0].status, "ready");

        fs::write(&source, b"changed source with another size").expect("change source file");
        let (changed, changed_index) = restore(state.snapshot().expect("snapshot changed dossier"))
            .expect("restore changed dossier");
        assert_ne!(changed.entries[0].reference, entry_ref);
        assert_eq!(changed.entries[0].status, "discovered");

        let changed_ref = changed.entries[0].reference.clone();
        state
            .replace(changed_index)
            .expect("replace changed inventory");
        state
            .begin_processing(&dossier_ref, &changed_ref)
            .expect("mark active entry in progress before its durable snapshot");
        let (interrupted, _) = restore(state.snapshot().expect("snapshot in-progress dossier"))
            .expect("restore interrupted dossier");
        let active = interrupted
            .entries
            .iter()
            .find(|entry| entry.reference == changed_ref)
            .expect("active entry");
        let unprocessed = interrupted
            .entries
            .iter()
            .find(|entry| entry.relative_path == "notes.md")
            .expect("unprocessed entry");
        assert_eq!(active.status, "failed");
        assert_eq!(active.reason.as_deref(), Some("outcome_uncertain"));
        assert_eq!(unprocessed.status, "discovered");

        drop(state);
        fs::remove_dir_all(root).expect("remove synthetic dossier");
    }

    #[test]
    fn entry_unchanged_rejects_a_source_modified_during_processing() {
        let root = std::env::temp_dir().join(format!("hacienda-dossier-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).expect("create synthetic dossier");
        let source = root.join("brief.txt");
        fs::write(&source, b"first version").expect("create synthetic file");

        let (inventory, indexed) = scan(&root).expect("scan synthetic dossier");
        let entry_ref = inventory.entries[0].reference.clone();
        let state = LocalDossierState::default();
        state.replace(indexed).expect("store inventory");
        assert!(state
            .entry_unchanged(&inventory.dossier_ref, &entry_ref)
            .expect("check original source"));

        fs::write(&source, b"changed while processing").expect("change source file");
        assert!(!state
            .entry_unchanged(&inventory.dossier_ref, &entry_ref)
            .expect("check changed source"));

        drop(state);
        fs::remove_dir_all(root).expect("remove synthetic dossier");
    }

    #[test]
    fn fingerprints_are_conservative_without_mtime_and_keep_pre_epoch_times() {
        let known = FileFingerprint {
            length: 7,
            modified_ns: Some(10),
            content_hash: Some("same-content".to_owned()),
        };
        assert!(same_file_version(&known, &known));
        assert!(!same_file_version(
            &known,
            &FileFingerprint {
                length: 7,
                modified_ns: None,
                content_hash: Some("same-content".to_owned()),
            }
        ));
        assert!(!same_file_version(
            &known,
            &FileFingerprint {
                length: 7,
                modified_ns: Some(10),
                content_hash: Some("different-content".to_owned()),
            }
        ));
        assert!(same_file_version(
            &FileFingerprint {
                length: 7,
                modified_ns: Some(10),
                content_hash: None,
            },
            &known,
        ));
        assert_eq!(
            signed_ns_since_epoch(UNIX_EPOCH.checked_sub(Duration::from_secs(1)).unwrap()),
            -1_000_000_000
        );
    }

    #[test]
    fn legacy_fingerprints_without_content_hash_still_deserialize() {
        let fingerprint: FileFingerprint = serde_json::from_str(r#"{"length":7,"modified_ns":10}"#)
            .expect("decode pre-hash snapshot fingerprint");
        assert_eq!(fingerprint.content_hash, None);
    }

    #[test]
    fn ready_legacy_entry_restores_as_uncertain_without_a_content_hash() {
        let root = std::env::temp_dir().join(format!("hacienda-dossier-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).expect("create synthetic dossier");
        fs::write(root.join("brief.txt"), b"private content").expect("create synthetic file");
        let (inventory, indexed) = scan(&root).expect("scan synthetic dossier");
        let mut snapshot = indexed.snapshot();
        snapshot.inventory.entries[0].status = "ready".to_owned();
        let path = snapshot.inventory.entries[0].relative_path.clone();
        snapshot
            .fingerprints
            .get_mut(&path)
            .expect("fingerprint exists")
            .content_hash = None;

        let (restored, _indexed) = restore(snapshot).expect("restore legacy snapshot");
        assert_eq!(
            restored.entries[0].reference,
            inventory.entries[0].reference
        );
        assert_eq!(restored.entries[0].status, "failed");
        assert_eq!(
            restored.entries[0].reason.as_deref(),
            Some("outcome_uncertain")
        );

        drop(_indexed);
        drop(indexed);
        fs::remove_dir_all(root).expect("remove synthetic dossier");
    }

    #[test]
    fn oversized_inventory_is_rejected_before_selection_can_publish_it() {
        let root = std::env::temp_dir().join(format!("hacienda-dossier-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).expect("create synthetic directory");
        let oversized = IndexedDossier::new(
            Dir::open_ambient_dir(&root, ambient_authority()).expect("open synthetic directory"),
            root.clone(),
            HashMap::new(),
            uuid::Uuid::new_v4().to_string(),
            true,
            LocalDossierInventory {
                dossier_ref: uuid::Uuid::new_v4().to_string(),
                entries: vec![entry(
                    Path::new(&"x".repeat(MAX_LOCAL_DOSSIER_STATE_BYTES)),
                    "file",
                    "discovered",
                    None,
                    None,
                )],
                complete: true,
            },
            HashMap::new(),
        );
        assert!(ensure_terminal_status_reserve(&oversized)
            .expect_err("oversized snapshot must fail closed")
            .contains("insufficient encrypted space"));
        drop(oversized);
        fs::remove_dir_all(root).expect("remove synthetic directory");
    }
}
