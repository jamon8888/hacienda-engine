export function isDossierEntryRetryable(entry) {
  return entry.status === "failed" && ["processing_failed", "interrupted"].includes(entry.reason);
}

export function getDossierBatchEntries(entries) {
  return entries.filter((entry) => entry.kind === "file" && (
    entry.status === "discovered" || isDossierEntryRetryable(entry)
  ));
}

export function shouldStopDossierBatch(cancelled, completed, total) {
  return cancelled && completed < total;
}

export function shouldStartDossierBatchEntry(cancelled) {
  return !cancelled;
}
