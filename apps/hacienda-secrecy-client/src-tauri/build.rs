const APP_COMMANDS: &[&str] = &[
    "open-original-viewer",
    "publish-tokenized-workspace",
    "get-tokenized-workspace",
    "revoke-tokenized-workspace",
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

fn validate_command_permissions() {
    let source = include_str!("src/main.rs");
    let mut declared = source
        .lines()
        .filter_map(|line| {
            line.trim()
                .strip_prefix("#[tauri::command(rename = \"")
                .and_then(|value| value.strip_suffix("\")]"))
        })
        .collect::<Vec<_>>();
    let mut configured = APP_COMMANDS.to_vec();
    declared.sort_unstable();
    configured.sort_unstable();
    assert_eq!(
        declared, configured,
        "APP_COMMANDS must match renamed Tauri commands"
    );

    let default_capability = include_str!("capabilities/default.json");
    for command in APP_COMMANDS {
        assert!(
            default_capability.contains(&format!("\"allow-{command}\"")),
            "main capability is missing allow-{command}"
        );
    }
    for capability in [
        include_str!("capabilities/default.json"),
        include_str!("capabilities/local-viewer.json"),
    ] {
        assert!(
            !capability.contains("original-viewer-*"),
            "original viewer windows must not receive IPC capabilities"
        );
    }
}

fn main() {
    validate_command_permissions();
    tauri_build::try_build(
        tauri_build::Attributes::new()
            .app_manifest(tauri_build::AppManifest::new().commands(APP_COMMANDS)),
    )
    .expect("failed to generate Tauri command permissions");
}
