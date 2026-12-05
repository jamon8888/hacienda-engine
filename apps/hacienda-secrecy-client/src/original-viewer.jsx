import React, { useEffect, useMemo, useState } from "react";
import { createRoot } from "react-dom/client";
import { PDFViewer } from "./components/extend/pdf-viewer.jsx";
import { DocxViewerPreview } from "./components/extend/docx-viewer.jsx";
import { XlsxViewerPreview } from "./components/extend/xlsx-viewer.jsx";
import "./original-viewer.css";

const VIEWER_FORMATS = new Set(["pdf", "docx", "xlsx"]);

function displayRef(value) {
  return typeof value === "string" && /^[A-Za-z0-9_-]+$/.test(value)
    ? value
    : "non associé";
}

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
  const expiresAt = Number(query.get("expiresAt"));
  const supported = VIEWER_FORMATS.has(format);
  const tenant = displayRef(query.get("tenant"));
  const dossierRef = query.get("dossier");
  const dossier = dossierRef === "unassigned" ? "non associé" : displayRef(dossierRef);
  const document = displayRef(query.get("document"));
  const version = displayRef(query.get("version"));
  const [isDark, setIsDark] = useState(false);
  const [expired, setExpired] = useState(false);

  useEffect(() => {
    const remaining = Math.max(0, expiresAt - Date.now());
    const timeout = window.setTimeout(() => setExpired(true), remaining);
    return () => window.clearTimeout(timeout);
  }, [expiresAt]);

  return (
    <main className="original-viewer">
      <header className="original-viewer-header">
        <div>
          <h1>Document original · viewer local</h1>
          <p>Tenant {tenant} · dossier {dossier} · document {document} · version {version}</p>
        </div>
      </header>
      <section className="original-viewer-body" aria-label="Document original en lecture seule">
        {expired && <div className="original-viewer-message" role="status">
          <h2>Session viewer expirée</h2>
          <p>Fermez cette fenêtre puis rouvrez le document depuis Hacienda.</p>
        </div>}
        {!expired && !supported && <div className="original-viewer-message" role="status">
          <h2>Format non pris en charge par le viewer intégré</h2>
          <p>PPTX, images et EML restent exclus ou en aperçu tokenisé jusqu’à validation de leur matrice OCR et viewer.</p>
        </div>}
        {!expired && supported && !source && <div className="original-viewer-message" role="alert">
          <h2>Session viewer invalide</h2>
          <p>Fermez cette fenêtre puis rouvrez le document depuis Hacienda.</p>
        </div>}
        {!expired && format === "pdf" && source && <PDFViewer src={source} showDownload={false} showUpload={false} className="h-full" />}
        {!expired && format === "docx" && source && <DocxViewerPreview src={source} fileName="document.docx" isDark={isDark} onIsDarkChange={setIsDark} showDownload={false} showUpload={false} className="h-full" />}
        {!expired && format === "xlsx" && source && <XlsxViewerPreview src={source} fileName="document.xlsx" isDark={isDark} onIsDarkChange={setIsDark} showDownload={false} showUpload={false} className="h-full" />}
      </section>
    </main>
  );
}

createRoot(document.getElementById("root")).render(<OriginalDocumentViewer />);
