const APP_COMMANDS: &[&str] = &[
    "open-original-viewer",
    "stream-claude",
    "stream-codex",
    "open-local-viewer",
    "local-viewer-content",
    "reveal-local-token",
    "pseudonymize-selection",
    "local-pii-status",
    "pick-document",
    "pick-local-dossier",
    "restore-local-dossier",
    "ingest-dossier-entry",
    "install-local-rag-model",
    "search-local-documents",
    "load-document",
    "list-local-documents",
    "save-document",
    "email-accounts",
    "email-mailboxes",
    "email-messages",
    "email-ingest",
    "email-search",
    "email-authorize-message",
    "email-open-original",
    "team-email-sources",
    "team-email-ingest",
    "team-email-job",
    "team-email-job-result",
    "team-email-search",
    "team-viewer-capability",
    "team-viewer-reveal",
    "team-viewer-open",
    "team-viewer-audit",
];

fn main() {
    tauri_build::try_build(
        tauri_build::Attributes::new()
            .app_manifest(tauri_build::AppManifest::new().commands(APP_COMMANDS)),
    )
    .expect("failed to generate Tauri command permissions");
}
