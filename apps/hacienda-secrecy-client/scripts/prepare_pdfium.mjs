import { copyFile, mkdir } from "node:fs/promises";
import { createRequire } from "node:module";
import { dirname, resolve } from "node:path";

const require = createRequire(import.meta.url);
let source;
try {
  source = require.resolve("@embedpdf/pdfium/pdfium.wasm");
} catch (error) {
  throw new Error("Could not resolve the installed @embedpdf/pdfium package", { cause: error });
}
const destination = resolve("public/pdfium.wasm");

await mkdir(dirname(destination), { recursive: true });
await copyFile(source, destination);
