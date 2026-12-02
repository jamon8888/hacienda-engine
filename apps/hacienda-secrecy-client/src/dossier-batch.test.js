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

test("a failed final file is counted and cancellation does not imply it was skipped", async () => {
  const batch = [
    { kind: "file", status: "discovered" },
    { kind: "file", status: "failed", reason: "processing_failed" },
  ];
  let cancelled = false;
  const result = await runDossierBatch(batch, {
    isCancelled: () => cancelled,
    onStart: () => {},
    ingest: async (_entry, index) => {
      if (index === 1) throw new Error("failed");
      return { review_required: false };
    },
    onSuccess: () => {},
    onFailure: () => {
      cancelled = true;
      return "processing_failed";
    },
  });

  assert.equal(result.failed, 1);
  assert.equal(result.completed, batch.length);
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

test("ingestion timeouts are counted as uncertain outcomes", async () => {
  const result = await runDossierBatch([{ reference: "timed-out" }], {
    isCancelled: () => false,
    onStart: () => {},
    ingest: async () => { throw new Error("timeout"); },
    onSuccess: () => {},
    onFailure: () => "ingestion_timeout",
  });

  assert.equal(result.failed, 1);
  assert.equal(result.uncertain, 1);
});
