export function isDossierEntryRetryable(entry) {
  return entry.status === "failed" && ["processing_failed", "interrupted"].includes(entry.reason);
}

export function getDossierBatchEntries(entries) {
  return entries.filter((entry) => entry.kind === "file" && (
    entry.status === "discovered" || isDossierEntryRetryable(entry)
  ));
}

export async function runDossierBatch(entries, {
  isCancelled,
  onStart,
  ingest,
  onSuccess,
  onFailure,
  isRecoveryRequiredError = () => false,
  isCapacityError = () => false,
  onCapacityBlocked = () => {},
  isVaultBusyError = () => false,
  onVaultBusy = () => {},
}) {
  let ready = 0;
  let needsReview = 0;
  let failed = 0;
  let uncertain = 0;
  let timedOut = 0;
  let capacityBlocked = 0;
  let storageBlocked = false;
  let recoveryBlocked = false;
  let completed = 0;
  let stopped = false;

  for (const [index, entry] of entries.entries()) {
    if (isCancelled()) break;
    onStart(entry, index, entries.length);
    try {
      const result = await ingest(entry, index);
      if (result.review_required) needsReview += 1;
      else ready += 1;
      onSuccess(entry, result);
    } catch (error) {
      if (isRecoveryRequiredError(error)) {
        const reason = onFailure(entry, error);
        if (reason === "outcome_uncertain") {
          failed += 1;
          uncertain += 1;
        }
        recoveryBlocked = true;
        stopped = true;
        break;
      }
      if (isVaultBusyError(error)) {
        storageBlocked = true;
        onVaultBusy(entry, error);
        break;
      }
      if (isCapacityError(error)) {
        capacityBlocked = entries.length - index;
        onCapacityBlocked(entry, error);
        break;
      }
      failed += 1;
      const reason = onFailure(entry, error);
      if (reason === "outcome_uncertain" || reason === "ingestion_timeout") uncertain += 1;
      if (reason === "ingestion_timeout") {
        timedOut += 1;
        stopped = true;
      }
    }
    completed += 1;
    if (stopped) break;
  }

  return {
    ready,
    needsReview,
    failed,
    uncertain,
    timedOut,
    capacityBlocked,
    storageBlocked,
    recoveryBlocked,
    completed,
    stopped:
      stopped ||
      (!capacityBlocked &&
        !storageBlocked &&
        isCancelled() &&
        completed < entries.length),
  };
}
