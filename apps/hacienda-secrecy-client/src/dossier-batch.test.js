import test from "node:test";
import assert from "node:assert/strict";
import {
  getDossierBatchEntries,
  runDossierBatch,
} from "./dossier-batch.js";

test("cancellation stops before starting the next file", async () => {
  const inventory = [
    { reference: "done", kind: "file", status: "ready" },
    { reference: "active", kind: "file", status: "failed", reason: "processing_failed" },
    { reference: "untouched", kind: "file", status: "discovered" },
    { reference: "uncertain", kind: "file", status: "failed", reason: "outcome_uncertain" },
    { reference: "directory", kind: "directory", status: "discovered" },
  ];
  const batch = getDossierBatchEntries(inventory);
  let cancelled = false;
  const started = [];
  const result = await runDossierBatch(batch, {
    isCancelled: () => cancelled,
    onStart: (entry) => started.push(entry.reference),
    ingest: async (entry) => {
      cancelled = true;
      return { review_required: false };
    },
    onSuccess: () => {},
    onFailure: () => {},
  });

  assert.deepEqual(started, ["active"]);
  assert.equal(result.completed, 1);
  assert.equal(result.stopped, true);
  assert.deepEqual(getDossierBatchEntries(inventory).map(({ reference }) => reference), ["active", "untouched"]);
});

test("a failed file does not prevent following files from being processed", async () => {
  const batch = [
    { kind: "file", status: "discovered" },
    { kind: "file", status: "discovered" },
  ];
  const started = [];
  const result = await runDossierBatch(batch, {
    isCancelled: () => false,
    onStart: (_entry, index) => started.push(index),
    ingest: async (_entry, index) => {
      if (index === 0) throw new Error("failed");
      return { review_required: false };
    },
    onSuccess: () => {},
    onFailure: () => "processing_failed",
  });

  assert.equal(result.failed, 1);
  assert.equal(result.ready, 1);
  assert.equal(result.completed, batch.length);
  assert.equal(result.stopped, false);
  assert.deepEqual(started, [0, 1]);
});

test("a failed final file is complete even when cancellation was requested", async () => {
  let cancelled = false;
  const result = await runDossierBatch([{ reference: "last" }], {
    isCancelled: () => cancelled,
    onStart: () => {},
    ingest: async () => {
      cancelled = true;
      throw new Error("failed");
    },
    onSuccess: () => {},
    onFailure: () => "processing_failed",
  });

  assert.equal(result.failed, 1);
  assert.equal(result.completed, 1);
  assert.equal(result.stopped, false);
});

test("uncertain outcomes are counted separately", async () => {
  const result = await runDossierBatch([{ reference: "uncertain" }], {
    isCancelled: () => false,
    onStart: () => {},
    ingest: async () => { throw new Error("uncertain"); },
    onSuccess: () => {},
    onFailure: () => "outcome_uncertain",
  });

  assert.equal(result.failed, 1);
  assert.equal(result.uncertain, 1);
});

test("capacity errors leave the current and following files unprocessed", async () => {
  const entries = [{ reference: "active" }, { reference: "next" }];
  let blocked;
  const result = await runDossierBatch(entries, {
    isCancelled: () => false,
    onStart: () => {},
    ingest: async () => { throw new Error("capacity"); },
    onSuccess: () => {},
    onFailure: () => assert.fail("capacity errors are not file failures"),
    isCapacityError: () => true,
    onCapacityBlocked: (entry) => { blocked = entry.reference; },
  });

  assert.equal(blocked, "active");
  assert.equal(result.capacityBlocked, 2);
  assert.equal(result.failed, 0);
  assert.equal(result.completed, 0);
  assert.equal(result.stopped, false);
});

test("ingestion timeouts count as uncertain outcomes", async () => {
  const started = [];
  const result = await runDossierBatch(
    [{ reference: "timed-out" }, { reference: "must-not-start" }],
    {
      isCancelled: () => false,
      onStart: (entry) => started.push(entry.reference),
      ingest: async () => {
        throw new Error("timeout");
      },
      onSuccess: () => {},
      onFailure: () => "ingestion_timeout",
    },
  );

  assert.equal(result.uncertain, 1);
  assert.equal(result.timedOut, 1);
  assert.equal(result.completed, 1);
  assert.equal(result.stopped, true);
  assert.deepEqual(started, ["timed-out"]);
});

test("recovery-required snapshot failures leave the active entry unadvanced", async () => {
  const started = [];
  const result = await runDossierBatch(
    [{ reference: "not-started" }, { reference: "must-not-start" }],
    {
      isCancelled: () => false,
      onStart: (entry) => started.push(entry.reference),
      ingest: async () => { throw new Error("recovery required"); },
      onSuccess: () => {},
      onFailure: () => "recovery_required",
      isRecoveryRequiredError: () => true,
    },
  );

  assert.deepEqual(started, ["not-started"]);
  assert.equal(result.failed, 0);
  assert.equal(result.completed, 0);
  assert.equal(result.recoveryBlocked, true);
  assert.equal(result.stopped, true);
});

test("recovery-required uncertain commits are counted and stop the batch", async () => {
  const started = [];
  const result = await runDossierBatch(
    [{ reference: "uncertain" }, { reference: "must-not-start" }],
    {
      isCancelled: () => false,
      onStart: (entry) => started.push(entry.reference),
      ingest: async () => { throw new Error("recovery required"); },
      onSuccess: () => {},
      onFailure: () => "outcome_uncertain",
      isRecoveryRequiredError: () => true,
    },
  );

  assert.deepEqual(started, ["uncertain"]);
  assert.equal(result.failed, 1);
  assert.equal(result.uncertain, 1);
  assert.equal(result.completed, 0);
  assert.equal(result.recoveryBlocked, true);
  assert.equal(result.stopped, true);
});

test("vault-busy entries stay unadvanced and stop the batch", async () => {
  const entries = [
    { reference: "busy", status: "discovered" },
    { reference: "must-not-start", status: "discovered" },
  ];
  const started = [];
  let blocked;
  const result = await runDossierBatch(entries, {
    isCancelled: () => false,
    onStart: (entry) => started.push(entry.reference),
    ingest: async () => { throw new Error("busy"); },
    onSuccess: () => {},
    onFailure: () => assert.fail("vault busy is not a file failure"),
    isVaultBusyError: () => true,
    onVaultBusy: (entry) => { blocked = entry.reference; },
  });

  assert.equal(blocked, "busy");
  assert.equal(result.storageBlocked, true);
  assert.equal(result.completed, 0);
  assert.equal(result.stopped, false);
  assert.deepEqual(started, ["busy"]);
});
