import test from "node:test";
import assert from "node:assert/strict";
import {
  getDossierBatchEntries,
  shouldStartDossierBatchEntry,
  shouldStopDossierBatch,
} from "./dossier-batch.js";

test("cancellation stops at the boundary and leaves unfinished files eligible", () => {
  const inventory = [
    { reference: "done", kind: "file", status: "ready" },
    { reference: "active", kind: "file", status: "failed", reason: "processing_failed" },
    { reference: "untouched", kind: "file", status: "discovered" },
    { reference: "directory", kind: "directory", status: "discovered" },
  ];
  const batch = getDossierBatchEntries(inventory);

  assert.equal(shouldStartDossierBatchEntry(false), true);
  assert.equal(shouldStartDossierBatchEntry(true), false);
  assert.equal(shouldStopDossierBatch(true, 1, batch.length), true);
  assert.deepEqual(getDossierBatchEntries(inventory).map(({ reference }) => reference), ["active", "untouched"]);
});

test("cancellation after the final file reports completion, including a failed file", () => {
  const batch = [
    { kind: "file", status: "ready" },
    { kind: "file", status: "failed", reason: "processing_failed" },
  ];

  assert.equal(shouldStopDossierBatch(true, batch.length, batch.length), false);
  assert.deepEqual(getDossierBatchEntries(batch).map(({ status }) => status), ["failed"]);
});
