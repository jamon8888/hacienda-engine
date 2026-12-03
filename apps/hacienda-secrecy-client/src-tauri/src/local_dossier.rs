use cap_fs_ext::OpenOptionsSyncExt;
use cap_std::{ambient_authority, fs::Dir};
use serde::Serialize;
use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    sync::Mutex,
};

const MAX_DOSSIER_ENTRIES: usize = 20_000;
const MAX_DOSSIER_DEPTH: usize = 128;

#[derive(Clone, Debug, Serialize)]
pub struct LocalDossierEntry {
    pub reference: String,
    pub relative_path: String,
    pub kind: &'static str,
    pub status: &'static str,
    pub reason: Option<&'static str>,
}

#[derive(Clone, Debug, Serialize)]
pub struct LocalDossierInventory {
    pub dossier_ref: String,
    pub entries: Vec<LocalDossierEntry>,
    pub complete: bool,
}

pub struct IndexedDossier {
    reference: String,
    root: Dir,
    paths: HashMap<String, PathBuf>,
    complete: bool,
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

    pub async fn open_entry(
        &self,
        dossier_ref: &str,
        entry_ref: &str,
    ) -> Result<(String, fs::File), String> {
        let (root, relative_path, filename) = {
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
            let relative_path = dossier
                .paths
                .get(entry_ref)
                .ok_or_else(|| "Dossier entry is unavailable".to_owned())?;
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
            (root, relative_path.clone(), filename)
        };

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
            Ok::<_, io::Error>(file.into_std())
        })
        .await
        .map_err(|error| {
            tracing::error!(entry_ref = %opaque_ref, %error, "Dossier open worker failed; rescan the folder and retry");
            "Dossier entry cannot be safely opened. Rescan the folder and verify access.".to_owned()
        })?
        .map_err(|error| {
            tracing::error!(entry_ref = %opaque_ref, %error, "Could not open dossier entry inside its directory capability; verify permissions and replace non-regular entries");
            "Dossier entry cannot be safely opened. Rescan the folder and verify access.".to_owned()
        })?;

        Ok((filename, file))
    }
}

impl IndexedDossier {
    pub fn new(
        root: Dir,
        paths: HashMap<String, PathBuf>,
        reference: String,
        complete: bool,
    ) -> Self {
        Self {
            root,
            paths,
            reference,
            complete,
        }
    }
}

pub fn scan(root: &Path) -> Result<(LocalDossierInventory, IndexedDossier), String> {
    let root = root
        .canonicalize()
        .map_err(|_| "Selected dossier cannot be opened".to_owned())?;
    if !root.is_dir() {
        return Err("Selected path is not a directory".to_owned());
    }
    let root_capability = Dir::open_ambient_dir(&root, ambient_authority())
        .map_err(|_| "Selected dossier cannot be opened".to_owned())?;

    let dossier_ref = uuid::Uuid::new_v4().to_string();
    let mut paths = HashMap::new();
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
                let reference = uuid::Uuid::new_v4().to_string();
                if supported {
                    paths.insert(reference.clone(), relative_path.clone());
                }
                entries.push(entry(
                    &relative_path,
                    "file",
                    if supported { "discovered" } else { "excluded" },
                    if supported {
                        None
                    } else {
                        Some("unsupported_format")
                    },
                    Some(reference),
                ));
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
    let dossier = IndexedDossier::new(root_capability, paths, dossier_ref.clone(), complete);
    Ok((
        LocalDossierInventory {
            dossier_ref,
            entries,
            complete,
        },
        dossier,
    ))
}

fn entry(
    path: &Path,
    kind: &'static str,
    status: &'static str,
    reason: Option<&'static str>,
    reference: Option<String>,
) -> LocalDossierEntry {
    LocalDossierEntry {
        reference: reference.unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
        relative_path: if path.as_os_str().is_empty() {
            ".".to_owned()
        } else {
            path.to_string_lossy().into_owned()
        },
        kind,
        status,
        reason,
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
    use super::{entry, is_supported_document, scan, LocalDossierState};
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
        assert_eq!(link.reason, Some("symbolic_link"));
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
        let (filename, mut file) = state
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

        fs::remove_dir_all(root).expect("remove synthetic directory");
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
}
