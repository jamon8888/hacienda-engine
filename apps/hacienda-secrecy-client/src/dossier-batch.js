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

export async function runDossierBatch(entries, { isCancelled, onStart, ingest, onSuccess, onFailure }) {
  let ready = 0;
  let needsReview = 0;
  let failed = 0;
  let uncertain = 0;
  let completed = 0;

  for (const [index, entry] of entries.entries()) {
    if (!shouldStartDossierBatchEntry(isCancelled())) break;
    onStart(entry, index, entries.length);
    try {
      const result = await ingest(entry, index);
      if (result.review_required) needsReview += 1;
      else ready += 1;
      onSuccess(entry, result);
    } catch (error) {
      failed += 1;
      const reason = onFailure(entry, error);
      if (reason === "outcome_uncertain" || reason === "ingestion_timeout") uncertain += 1;
    }
    completed += 1;
  }

  return {
    ready,
    needsReview,
    failed,
    uncertain,
    completed,
    stopped: shouldStopDossierBatch(isCancelled(), completed, entries.length),
  };
}
