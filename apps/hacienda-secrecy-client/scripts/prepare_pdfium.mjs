import { copyFile, mkdir } from "node:fs/promises";
import { dirname, resolve } from "node:path";

const source = resolve("node_modules/@embedpdf/pdfium/dist/pdfium.wasm");
const destination = resolve("public/pdfium.wasm");

await mkdir(dirname(destination), { recursive: true });
await copyFile(source, destination);
