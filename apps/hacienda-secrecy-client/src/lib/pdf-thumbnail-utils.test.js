import test from "node:test";
import assert from "node:assert/strict";
import { PDFIUM_WASM_URL } from "./pdf-thumbnail-utils.js";

test("PDFium WASM is served from the local application origin", () => {
  assert.equal(PDFIUM_WASM_URL, "/pdfium.wasm");
  assert.doesNotMatch(PDFIUM_WASM_URL, /^https?:/i);
});
