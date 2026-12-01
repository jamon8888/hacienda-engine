import React, { useMemo, useState } from "react";
import { createRoot } from "react-dom/client";
import { PDFViewer } from "./components/extend/pdf-viewer.jsx";
import { DocxViewerPreview } from "./components/extend/docx-viewer.jsx";
import { XlsxViewerPreview } from "./components/extend/xlsx-viewer.jsx";
import { PptxViewerPreview } from "./components/extend/pptx-viewer.jsx";
import "./original-viewer.css";

const VIEWER_FORMATS = new Set(["pdf", "docx", "xlsx", "pptx", "image"]);

function resolveViewerSource(value) {
  if (!value) return null;
  try {
    const url = new URL(value);
    const localOrigin = (url.protocol === "hacienda-viewer:" && url.hostname === "localhost") ||
      (url.protocol === "http:" && url.hostname === "hacienda-viewer.localhost");
    if (!localOrigin || !/^\/[0-9a-f-]{36}\/document$/.test(url.pathname)) return null;
    return url.href;
  } catch {
    return null;
  }
}

function OriginalDocumentViewer() {
  const query = useMemo(() => new URLSearchParams(window.location.search), []);
  const source = resolveViewerSource(query.get("source"));
  const format = query.get("format");
  const supported = VIEWER_FORMATS.has(format);
  const [isDark, setIsDark] = useState(false);

  return (
    <main className="original-viewer">
      <header className="original-viewer-header">
        <div>
          <h1>Document original · viewer local</h1>
          <p>Fenêtre humaine dédiée · accès temporaire · fermé par les contrôles de fenêtre</p>
        </div>
      </header>
      <section className="original-viewer-body" aria-label="Document original en lecture seule">
        {!supported && <div className="original-viewer-message" role="status">
          <h2>Format non pris en charge par le viewer intégré</h2>
          <p>EML, documents hérités et autres formats restent disponibles uniquement via leur projection tokenisée quand Hacienda sait les extraire.</p>
        </div>}
        {supported && !source && <div className="original-viewer-message" role="alert">
          <h2>Session viewer invalide</h2>
          <p>Fermez cette fenêtre puis rouvrez le document depuis Hacienda.</p>
        </div>}
        {format === "pdf" && source && <PDFViewer src={source} showDownload={false} showUpload={false} className="h-full" />}
        {format === "docx" && source && <DocxViewerPreview src={source} fileName="document.docx" isDark={isDark} onIsDarkChange={setIsDark} showDownload={false} showUpload={false} className="h-full" />}
        {format === "xlsx" && source && <XlsxViewerPreview src={source} fileName="document.xlsx" isDark={isDark} onIsDarkChange={setIsDark} showDownload={false} showUpload={false} className="h-full" />}
        {format === "pptx" && source && <PptxViewerPreview src={source} fileName="document.pptx" showDownload={false} showUpload={false} className="h-full" />}
        {format === "image" && source && <div className="grid h-full place-items-center overflow-auto p-4"><img src={source} alt="Document image original" className="max-h-full max-w-full object-contain" onContextMenu={(event) => event.preventDefault()} /></div>}
      </section>
    </main>
  );
}

createRoot(document.getElementById("root")).render(<OriginalDocumentViewer />);
