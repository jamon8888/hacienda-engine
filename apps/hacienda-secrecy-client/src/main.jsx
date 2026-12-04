import React, { useEffect, useMemo, useRef, useState } from "react";
import { createRoot } from "react-dom/client";
import { invoke } from "@tauri-apps/api/core";
import {
  isDossierCapacityError,
  isDossierVaultBusyError,
} from "./dossier-errors.js";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { EditorContent, useEditor } from "@tiptap/react";
import { Mark, mergeAttributes } from "@tiptap/core";
import StarterKit from "@tiptap/starter-kit";
import {
  canSendToProvider,
  createRendererBridge,
  createTurnRequest,
  listDossierFolder,
  normalizePiiClass,
  readTokenizedChunks,
  tokenizedTextToDocument,
} from "./tauri-bridge.js";
import "./styles.css";

const SensitiveMark = Mark.create({
  name: "haciendaSensitive",
  inclusive: false,
  addAttributes() {
    return {
      tokenClass: { default: "sensitive" },
      tokenId: { default: "manual" },
      mode: { default: "manual-mask" },
      source: { default: "manual" },
      disclosure: { default: "viewer-only" },
    };
  },
  parseHTML() {
    return [{ tag: "span[data-hacienda-sensitive]" }];
  },
  renderHTML({ mark, HTMLAttributes }) {
    const tokenClass = normalizePiiClass(mark.attrs.tokenClass);
    const categoryLabel = CLASS_LABELS[tokenClass] ?? CLASS_LABELS.sensitive;
    return [
      "span",
      mergeAttributes(HTMLAttributes, {
        "data-hacienda-sensitive": "true",
        "data-token-class": mark.attrs.tokenClass,
        "aria-label": `Jeton de catégorie ${categoryLabel}`,
        class: `hacienda-sensitive-token pii-token pii-${tokenClass}`,
      }),
      ["span", { class: "token-value" }, 0],
      ["span", { class: "token-class-label" }, categoryLabel],
    ];
  },
});

const CLASS_LABELS = {
  person: "Personne",
  organization: "Organisation",
  email: "Adresse e-mail",
  phone: "Téléphone",
  matter: "Dossier",
  location: "Lieu",
  address: "Adresse",
  date: "Date",
  identity: "Identifiant officiel",
  financial: "Donnée financière",
  health: "Donnée de santé",
  credential: "Identifiant d’accès",
  network: "Identifiant réseau",
  sensitive: "Donnée sensible",
};

let sessionNumber = 0;
function createSessionIds() {
  sessionNumber += 1;
  const session = `${Date.now().toString(36)}-${sessionNumber.toString(36)}`;
  return {
    conversationId: `conversation-${session}`,
    contextId: `context-${session}`,
  };
}

function TokenizedChunk({ chunk, label }) {
  const document = useMemo(() => tokenizedTextToDocument(chunk), [chunk]);
  const editor = useEditor({
    extensions: [StarterKit.configure({ history: false }), SensitiveMark],
    content: document,
    editable: false,
    editorProps: {
      attributes: {
        class: "token-history-editor",
        role: "group",
        "aria-label": label,
      },
    },
  });
  return editor ? (
    <EditorContent editor={editor} />
  ) : (
    <p>Chargement de la réponse tokenisée…</p>
  );
}

function TokenizedHistory({ turns, onOpenViewer, openingViewer }) {
  if (!turns.length) {
    return (
      <p className="empty-history">
        Les réponses tokenisées apparaîtront ici. Le texte saisi n’est pas
        ajouté à l’historique.
      </p>
    );
  }
  return (
    <ol
      className="history"
      aria-label="Historique des réponses tokenisées"
      aria-live="polite"
    >
      {turns.map((turn, index) => (
        <li className="history-turn" key={`${turn.sequence}-${index}`}>
          <div className="turn-heading">
            <span>
              {turn.provider === "claude" ? "Claude" : "Codex"} · réponse
              tokenisée
            </span>
            <button
              type="button"
              className="viewer-button"
              disabled={
                openingViewer ||
                !turn.chunks.some((chunk) =>
                  chunk.references.some((reference) =>
                    chunk.text.includes(reference.token),
                  ),
                )
              }
              onClick={() => onOpenViewer(turn.chunks)}
            >
              {openingViewer ? "Ouverture…" : "Ouvrir le viewer local"}
            </button>
          </div>
          {turn.chunks.map((chunk, chunkIndex) => (
            <TokenizedChunk
              chunk={chunk}
              label={`Réponse tokenisée, extrait ${chunkIndex + 1}`}
              key={`${chunk.sequence}-${chunkIndex}`}
            />
          ))}
        </li>
      ))}
    </ol>
  );
}

function ReadOnlyProjection({ content }) {
  const editor = useEditor({
    extensions: [StarterKit.configure({ history: false }), SensitiveMark],
    content,
    editable: false,
    editorProps: {
      attributes: {
        class: "document-editor",
        role: "document",
        "aria-label": "Aperçu tokenisé en lecture seule",
      },
    },
  });
  useEffect(() => {
    if (editor) editor.commands.setContent(content, false);
  }, [content, editor]);
  return <div className="document-editor-frame"><EditorContent editor={editor} /></div>;
}

function OriginalViewer() {
  return (
    <details className="original-panel">
      <summary>Ouvrir l’original dans le viewer natif</summary>
      <p className="status" role="status">
        Viewer indisponible dans cette session : le renderer ne reçoit pas de
        références opaques issues par un viewer autorisé, expirant et audité.
        Aucun contenu original n’est affiché ici.
      </p>
    </details>
  );
}

function ManualPseudonymizationPanel({
  category,
  onCategoryChange,
  disabled,
  onPseudonymize,
}) {
  return (
    <section className="manual-panel" aria-labelledby="manual-title">
      <div>
        <p className="eyebrow">ÉDITION TOKEN-ONLY</p>
        <h3 id="manual-title">Pseudonymiser une sélection</h3>
      </div>
      <div className="manual-controls">
        <label>
          <span>Catégorie</span>
          <select
            value={category}
            onChange={(event) => onCategoryChange(event.target.value)}
            disabled={disabled}
          >
            <option value="person">Personne</option>
            <option value="organization">Organisation</option>
            <option value="email">Adresse e-mail</option>
            <option value="phone_number">Téléphone</option>
            <option value="address">Adresse</option>
            <option value="credit_card">Carte bancaire</option>
            <option value="date_of_birth">Date de naissance</option>
          </select>
        </label>
        <button type="button" disabled={disabled} onClick={onPseudonymize}>
          Pseudonymiser la sélection
        </button>
      </div>
      <p className="status" role="status">
        Sélectionnez le texte du message. La valeur brute passe uniquement par
        la commande locale; le texte sélectionné est remplacé par le token avant
        l’envoi.
      </p>
    </section>
  );
}

function LocalDocumentWorkspace({ bridge, onAddSearchContext }) {
  const [projection, setProjection] = useState(null);
  const [dossierPreview, setDossierPreview] = useState(false);
  const [savedDocuments, setSavedDocuments] = useState([]);
  const [inventory, setInventory] = useState(null);
  const [dossierFolder, setDossierFolder] = useState("");
  const [busy, setBusy] = useState(false);
  const [dossierRecoveryRequired, setDossierRecoveryRequired] = useState(false);
  const [embeddingReady, setEmbeddingReady] = useState(false);
  const [searchQuery, setSearchQuery] = useState("");
  const [searchResults, setSearchResults] = useState([]);
  const [workspacePublication, setWorkspacePublication] = useState(null);
  const [workspaceStateReady, setWorkspaceStateReady] = useState(false);
  const [workspaceRestoreBusy, setWorkspaceRestoreBusy] = useState(true);
  const [workspaceRestoreError, setWorkspaceRestoreError] = useState("");
  const [status, setStatus] = useState("");
  const dossierSelectionRef = useRef(0);
  const [editorRevision, setEditorRevision] = useState(0);
  const cancelDossierBatch = useRef(false);
  const [dossierProgress, setDossierProgress] = useState(null);
  const editor = useEditor({
    extensions: [StarterKit.configure({ history: true }), SensitiveMark],
    content: { type: "doc", content: [{ type: "paragraph" }] },
    editorProps: {
      attributes: {
        class: "document-editor",
        "aria-label": "Document tokenisé éditable",
      },
    },
    onUpdate() {
      setEditorRevision((revision) => revision + 1);
    },
  });

  useEffect(() => {
    editor?.setEditable(!busy);
  }, [editor, busy]);

  useEffect(() => {
    if (projection && editor) {
      editor.commands.setContent(projection.editor, false);
      setEditorRevision((revision) => revision + 1);
    }
  }, [projection, editor]);

  useEffect(() => {
    let cancelled = false;
    bridge
      .listLocalDocuments()
      .then((documents) => {
        if (!cancelled) setSavedDocuments(documents);
      })
      .catch(() => {
        if (!cancelled) setSavedDocuments([]);
      });
    bridge
      .restoreLocalDossier()
      .then((restored) => {
        if (cancelled || !restored || dossierSelectionRef.current !== 0) return;
        setInventory(restored);
        setStatus(
          restored.complete
            ? "Dernier dossier restauré depuis le coffre chiffré. Vérifiez l’inventaire avant de reprendre."
            : "Dernier dossier restauré, mais son inventaire est incomplet; le traitement reste bloqué.",
        );
      })
      .catch((error) => {
        if (!cancelled && isDossierRecoveryRequiredError(error))
          setDossierRecoveryRequired(true);
        if (!cancelled)
          setStatus(
            isDossierRecoveryRequiredError(error)
              ? "La sauvegarde du dossier a expiré. Redémarrez le client puis vérifiez Documents enregistrés avant toute nouvelle ingestion."
              : "Le dernier dossier ne peut pas être rouvert. Sélectionnez à nouveau sa source.",
          );
      });
    bridge
      .getTokenizedWorkspace()
      .then((publication) => {
        if (!cancelled) {
          setWorkspacePublication(publication);
          setWorkspaceStateReady(true);
          setWorkspaceRestoreError("");
        }
      })
      .catch((error) => {
        if (!cancelled) {
          const detail = typeof error === "string" ? error : error?.message;
          setWorkspaceRestoreError(
            detail
              ? `${detail}. Enregistrement et publication bloqués jusqu’à la restauration de l’état de la copie précédente.`
              : "Impossible de restaurer l’état de la copie tokenisée; enregistrement et publication bloqués.",
          );
        }
      })
      .finally(() => {
        if (!cancelled) setWorkspaceRestoreBusy(false);
      });
    return () => {
      cancelled = true;
    };
  }, [bridge]);

  async function refreshSavedDocuments() {
    try {
      setSavedDocuments(await bridge.listLocalDocuments());
    } catch {
      setSavedDocuments([]);
    }
  }

  function confirmProjectionReplacement() {
    if (!projection || !editor) return true;
    const hasUnsavedEdits =
      JSON.stringify(editor.getJSON()) !== JSON.stringify(projection.editor);
    return (
      !hasUnsavedEdits ||
      window.confirm(
        "Les modifications non enregistrées de l’éditeur seront perdues si vous continuez. Continuer ?",
      )
    );
  }

  async function loadSavedDocument(document) {
    if (busy) return;
    if (!confirmProjectionReplacement()) return;
    setBusy(true);
    setStatus("");
    try {
      const next = await bridge.loadDocument({
        documentRef: document.document_ref,
        versionRef: document.version_ref,
      });
      setProjection(next);
      setDossierPreview(false);
      setEmbeddingReady(next.rag_ready);
      setStatus("Document restauré depuis le coffre local.");
    } catch {
      setStatus("Impossible de restaurer ce document depuis le coffre local.");
    } finally {
      setBusy(false);
    }
  }

  async function pick() {
    if (busy || dossierRecoveryRequired) return;
    if (!confirmProjectionReplacement()) return;
    setBusy(true);
    setStatus("");
    try {
      const next = await bridge.pickDocument();
      setProjection(next);
      setDossierPreview(false);
      setEmbeddingReady(next.rag_ready);
      await refreshSavedDocuments();
      setStatus("Document tokenisé chargé localement.");
    } catch (error) {
      setStatus(
        error?.message === "Document selection was cancelled"
          ? "Sélection annulée."
          : "Échec fermé de l’ingestion locale.",
      );
    } finally {
      setBusy(false);
    }
  }

  async function pickDossier() {
    if (busy || dossierRecoveryRequired) return;
    setBusy(true);
    setStatus("");
    try {
      const next = await bridge.pickLocalDossier();
      dossierSelectionRef.current += 1;
      setInventory(next);
      setDossierFolder("");
      setStatus(
        next.complete
          ? `Inventaire terminé : ${next.entries.filter((entry) => entry.kind === "file").length} fichier(s).`
          : "Inventaire incomplet : vérifiez les limites et erreurs affichées avant toute suite.",
      );
    } catch (error) {
      const reason = typeof error === "string" ? error : error?.message;
      if (isDossierRecoveryRequiredError(error))
        setDossierRecoveryRequired(true);
      const messages = {
        "Dossier selection was cancelled":
          "Sélection annulée ou sélecteur système indisponible.",
        "Selected dossier cannot be opened":
          "Impossible d’ouvrir le dossier sélectionné.",
        "Selected path is not a directory":
          "La sélection n’est pas un dossier.",
        "Dossier root path must use UTF-8 characters":
          "Le chemin du dossier doit utiliser uniquement des caractères UTF-8.",
        "Dossier inventory is unavailable":
          "L’inventaire local est indisponible.",
        "Invalid local dossier inventory": "L’inventaire reçu est invalide.",
        "Invalid local dossier entry":
          "Une entrée de l’inventaire est invalide.",
      };
      setStatus(
        isDossierRecoveryRequiredError(error)
          ? "La sauvegarde du dossier a expiré. Redémarrez le client puis vérifiez Documents enregistrés avant toute nouvelle ingestion."
          : messages[reason] ||
          (isDossierCapacityError(reason) ||
          reason?.startsWith("Dossier inventory exceeds the supported encrypted size")
            ? "Ce dossier dépasse la taille maximale prise en charge. Sélectionnez un sous-dossier plus petit."
            : null) ||
          "Impossible d’inventorier ce dossier local. Vérifiez l’accès au dossier et réessayez.",
      );
    } finally {
      setBusy(false);
    }
  }

  async function ingestDossierEntry(entry) {
    const retryable =
      entry.status === "failed" &&
      ["processing_failed", "interrupted"].includes(entry.reason);
    if (
      busy ||
      dossierRecoveryRequired ||
      !inventory?.complete ||
      (entry.status !== "discovered" && !retryable) ||
      entry.kind !== "file"
    )
      return;
    if (!confirmProjectionReplacement()) return;
    setBusy(true);
    setStatus("Traitement Hacienda du fichier…");
    setInventory(
      (current) =>
        current && {
          ...current,
          entries: current.entries.map((item) =>
            item.reference === entry.reference
              ? { ...item, status: "processing", reason: null }
              : item,
          ),
        },
    );
    try {
      const next = await bridge.ingestDossierEntry({
        dossierRef: inventory.dossier_ref,
        entryRef: entry.reference,
      });
      setProjection(next);
      setDossierPreview(true);
      setEmbeddingReady(next.rag_ready);
      await refreshSavedDocuments();
      setInventory(
        (current) =>
          current && {
            ...current,
            entries: current.entries.map((item) =>
              item.reference === entry.reference
                ? {
                    ...item,
                    status: next.review_required ? "needs_review" : "ready",
                    reason: null,
                  }
                : item,
            ),
          },
      );
      setStatus(
        next.review_required
          ? `Revue requise pour ${entry.relative_path}.`
          : `Projection tokenisée chargée : ${entry.relative_path}${next.rag_ready ? "" : " (recherche RAG indisponible)"}.`,
      );
    } catch (error) {
      if (isDossierRecoveryRequiredError(error)) {
        setDossierRecoveryRequired(true);
        const uncertain = isDossierIngestOutcomeUncertainError(error);
        setInventory((current) =>
          current && {
            ...current,
            entries: current.entries.map((item) =>
              item.reference === entry.reference
                ? uncertain
                  ? { ...item, status: "failed", reason: "outcome_uncertain" }
                  : { ...item, status: entry.status, reason: entry.reason }
                : item,
            ),
          },
        );
        setStatus(
          uncertain
            ? "La sauvegarde du résultat du fichier a expiré; son enregistrement est incertain. Redémarrez le client puis vérifiez Documents enregistrés avant toute relance."
            : "La sauvegarde de l’état du dossier a expiré avant le lancement du fichier; l’entrée reste à traiter. Redémarrez le client puis vérifiez Documents enregistrés.",
        );
        return;
      }
      if (isDossierCapacityError(error)) {
        setInventory(
          (current) =>
            current && {
              ...current,
              entries: current.entries.map((item) =>
                item.reference === entry.reference
                  ? { ...item, status: entry.status, reason: entry.reason }
                  : item,
              ),
            },
        );
        setStatus(
          "Dossier trop volumineux pour garantir la sauvegarde des états. Réduisez le dossier puis rescanez.",
        );
        return;
      }
      if (isDossierVaultBusyError(error)) {
        setInventory(
          (current) =>
            current && {
              ...current,
              entries: current.entries.map((item) =>
                item.reference === entry.reference
                  ? { ...item, status: entry.status, reason: entry.reason }
                  : item,
              ),
            },
        );
        setStatus(
          "Le coffre local termine une opération précédente; aucun fichier n’a été lancé. Attendez puis reprenez le traitement.",
        );
        return;
      }
      const reason = dossierFailureReason(error);
      if (reason === "ingestion_timeout") setDossierRecoveryRequired(true);
      setInventory(
        (current) =>
          current && {
            ...current,
            entries: current.entries.map((item) =>
              item.reference === entry.reference
                ? { ...item, status: "failed", reason }
                : item,
            ),
          },
      );
      setStatus({
        source_changed: `Source modifiée pendant le traitement : ${entry.relative_path}. Scannez à nouveau le dossier.`,
        outcome_uncertain: `Résultat incertain pour ${entry.relative_path}. Vérifiez les documents enregistrés. Cette version ne peut pas être relancée; modifiez le fichier puis rescanez le dossier.`,
        ingestion_timeout: `Délai dépassé pour ${entry.relative_path}. Résultat incertain : redémarrez le client puis vérifiez Documents enregistrés avant de rescanner ou relancer.`,
        processing_failed: `Échec fermé pour ${entry.relative_path}.`,
      }[reason]);
    } finally {
      setBusy(false);
    }
  }

  async function ingestWholeDossier() {
    if (busy || dossierRecoveryRequired || !inventory) return;
    if (!confirmProjectionReplacement()) return;
    if (!inventory.complete) {
      setStatus("Inventaire incomplet : traitement interdit.");
      return;
    }
    const entries = inventory.entries.filter(
      (entry) =>
        entry.kind === "file" &&
        (entry.status === "discovered" ||
          (entry.status === "failed" &&
            ["processing_failed", "interrupted"].includes(entry.reason))),
    );
    if (!entries.length) {
      setStatus("Aucun fichier pris en charge à traiter.");
      return;
    }
    setBusy(true);
    cancelDossierBatch.current = false;
    setDossierProgress(null);
    setDossierPreview(false);
    setStatus("Traitement Hacienda du dossier…");
    let ready = 0;
    let needsReview = 0;
    let failed = 0;
    let uncertain = 0;
    let timedOut = 0;
    let capacityBlocked = 0;
    let storageBlocked = false;
    let recoveryBlocked = false;
    let stopped = false;
    for (const [index, entry] of entries.entries()) {
      if (cancelDossierBatch.current) {
        stopped = true;
        break;
      }
      setDossierProgress({ current: index + 1, total: entries.length });
      setStatus(
        `Pipeline Hacienda locale · ${index + 1}/${entries.length} · ${entry.relative_path}`,
      );
      setInventory(
        (current) =>
          current && {
            ...current,
            entries: current.entries.map((item) =>
              item.reference === entry.reference
                ? { ...item, status: "processing", reason: null }
                : item,
            ),
          },
      );
      try {
        const next = await bridge.ingestDossierEntry({
          dossierRef: inventory.dossier_ref,
          entryRef: entry.reference,
        });
        setProjection(next);
        setDossierPreview(false);
        setEmbeddingReady(next.rag_ready);
        if (next.review_required) needsReview += 1;
        else ready += 1;
        setInventory(
          (current) =>
            current && {
              ...current,
              entries: current.entries.map((item) =>
                item.reference === entry.reference
                  ? {
                      ...item,
                      status: next.review_required ? "needs_review" : "ready",
                      reason: null,
                    }
                  : item,
              ),
            },
        );
      } catch (error) {
        if (isDossierRecoveryRequiredError(error)) {
          recoveryBlocked = true;
          stopped = true;
          setDossierRecoveryRequired(true);
          const ingestOutcomeUncertain =
            isDossierIngestOutcomeUncertainError(error);
          if (ingestOutcomeUncertain) {
            failed += 1;
            uncertain += 1;
          }
          setInventory((current) =>
            current && {
              ...current,
              entries: current.entries.map((item) =>
                item.reference === entry.reference
                  ? ingestOutcomeUncertain
                    ? { ...item, status: "failed", reason: "outcome_uncertain" }
                    : { ...item, status: entry.status, reason: entry.reason }
                  : item,
              ),
            },
          );
          break;
        }
        if (isDossierVaultBusyError(error)) {
          storageBlocked = true;
          setInventory(
            (current) =>
              current && {
                ...current,
                entries: current.entries.map((item) =>
                  item.reference === entry.reference
                    ? { ...item, status: entry.status, reason: entry.reason }
                    : item,
                ),
              },
          );
          break;
        }
        if (isDossierCapacityError(error)) {
          capacityBlocked = entries.length - index;
          setInventory(
            (current) =>
              current && {
                ...current,
                entries: current.entries.map((item) =>
                  item.reference === entry.reference
                    ? { ...item, status: entry.status, reason: entry.reason }
                    : item,
                ),
              },
          );
          break;
        }
        failed += 1;
        const reason = dossierFailureReason(error);
        if (reason === "outcome_uncertain" || reason === "ingestion_timeout")
          uncertain += 1;
        if (reason === "ingestion_timeout") {
          timedOut += 1;
          stopped = true;
          setDossierRecoveryRequired(true);
        }
        setInventory(
          (current) =>
            current && {
              ...current,
              entries: current.entries.map((item) =>
                item.reference === entry.reference
                  ? { ...item, status: "failed", reason }
                  : item,
              ),
            },
        );
        if (reason === "ingestion_timeout") break;
      }
    }
    stopped = stopped ||
      (!capacityBlocked &&
        cancelDossierBatch.current &&
        ready + needsReview + failed < entries.length);
    const uncertainSummary = uncertain
      ? ` dont ${uncertain} résultat(s) incertain(s) à vérifier avant toute relance`
      : "";
    const timeoutSummary = timedOut
      ? ` (${timedOut} délai(s) dépassé(s) après 30 minutes)`
      : "";
    const timeoutRecovery = timedOut
      ? " Redémarrez le client puis vérifiez Documents enregistrés avant de rescanner ou relancer."
      : "";
    setStatus(
      recoveryBlocked
        ? uncertain
          ? `Traitement suspendu : le document actif a peut-être été enregistré. Redémarrez le client puis vérifiez Documents enregistrés avant de continuer. ${ready} prêt(s), ${needsReview} en attente de revue, ${failed} échec(s).`
          : `Traitement suspendu : l’état local a expiré avant le lancement du fichier. Redémarrez le client puis vérifiez Documents enregistrés; l’entrée reste à traiter. ${ready} prêt(s), ${needsReview} en attente de revue, ${failed} échec(s).`
        : storageBlocked
          ? `Traitement suspendu : le coffre termine une opération précédente; aucun nouveau fichier n’a été lancé et l’entrée reste à traiter. Attendez puis reprenez. ${ready} prêt(s), ${needsReview} en attente de revue, ${failed} échec(s)${uncertainSummary}.`
          : stopped
          ? `Traitement arrêté entre deux fichiers : ${ready} prêt(s), ${needsReview} en attente de revue, ${failed} échec(s)${uncertainSummary}${timeoutSummary}. Le fichier actif est terminé ou marqué incertain; les autres restent à traiter.${timeoutRecovery}`
          : `Traitement terminé : ${ready} prêt(s), ${needsReview} en attente de revue, ${failed} échec(s)${uncertainSummary}${timeoutSummary}${capacityBlocked ? `. ${capacityBlocked} fichier(s) non traité(s) : dossier trop volumineux pour garantir la sauvegarde des états. Réduisez le dossier puis rescanez.` : ". Recherche RAG facultative."}`,
    );
    await refreshSavedDocuments();
    setDossierProgress(null);
    setBusy(false);
  }

  async function publishTokenizedWorkspace() {
    if (
      busy ||
      dossierRecoveryRequired ||
      !projection ||
      projection.review_required ||
      !savedProjectionIsCurrent
    )
      return;
    setBusy(true);
    setStatus("Création d’une copie tokenisée partielle…");
    try {
      const publication = await bridge.publishTokenizedWorkspace({
        documentRef: projection.document_id,
        versionRef: projection.version_id,
      });
      setWorkspacePublication(publication);
      setStatus(
        `Copie partielle publiée : ${publication.document_count} document(s), ${publication.excluded_count} exclu(s).`,
      );
    } catch {
      try {
        const publication = await bridge.getTokenizedWorkspace();
        setWorkspacePublication(publication);
        setWorkspaceStateReady(true);
        setStatus(
          publication
            ? "Copie active restaurée après le refus de publication; révocation disponible."
            : "Publication refusée : aucun document approuvé disponible ou coffre local indisponible.",
        );
      } catch {
        setWorkspaceStateReady(false);
        setStatus(
          "Publication refusée et état de la copie impossible à restaurer; actualisez avant de réessayer.",
        );
      }
    } finally {
      setBusy(false);
    }
  }

  async function revokePublishedWorkspace() {
    if (busy || !workspacePublication) return;
    setBusy(true);
    try {
      await bridge.revokeTokenizedWorkspace(workspacePublication.workspace_id);
      setWorkspacePublication(null);
      setStatus("Copie tokenisée révoquée.");
    } catch {
      setStatus(
        "Révocation impossible. Supprimez le dossier indiqué manuellement.",
      );
    } finally {
      setBusy(false);
    }
  }

  async function installEmbeddingModel() {
    if (busy) return;
    setBusy(true);
    setStatus(
      "Chargement ou installation du modèle multilingue Xberg. Aucun document n’est transmis pendant cette opération.",
    );
    try {
      const model = await bridge.installLocalRagModel();
      setEmbeddingReady(true);
      setStatus(`Modèle de recherche prêt : ${model.model}.`);
    } catch {
      setEmbeddingReady(false);
      setStatus(
        "Modèle de recherche indisponible. Les fichiers peuvent être traités localement, mais pas indexés ni recherchés.",
      );
    } finally {
      setBusy(false);
    }
  }

  async function save() {
    if (!workspaceStateReady || !projection || !editor || busy) return;
    setBusy(true);
    setStatus("");
    let saved;
    try {
      saved = await bridge.saveDocument({
        documentRef: projection.document_id,
        versionRef: projection.version_id,
        editor: editor.getJSON(),
      });
    } catch {
      setStatus(
        "Enregistrement non confirmé. Rechargez le document avant de réessayer.",
      );
      setBusy(false);
      return;
    }
    if (saved.workspace_revoked) setWorkspacePublication(null);
    try {
      const next = await bridge.loadDocument({
        documentRef: saved.document_id,
        versionRef: saved.version_id,
      });
      setProjection(next);
      setDossierPreview(false);
      setEmbeddingReady(next.rag_ready);
      await refreshSavedDocuments();
      setStatus(
        saved.workspace_revocation_error
          ? "Nouvelle version enregistrée, mais l’ancienne copie reste publiée. Révoquez-la ou supprimez-la manuellement."
          : saved.idempotent
            ? "Version déjà enregistrée."
            : "Nouvelle version tokenisée enregistrée.",
      );
    } catch {
      setStatus(
        saved.workspace_revocation_error
          ? "Version enregistrée, mais sa projection n’a pas pu être rechargée et l’ancienne copie reste publiée. Révoquez-la ou supprimez-la manuellement."
          : "Version enregistrée, mais sa projection n’a pas pu être rechargée.",
      );
    } finally {
      setBusy(false);
    }
  }

  async function approveCurrentDocument() {
    if (!projection?.review_required || !editor || busy) return;
    if (
      !window.confirm(
        "Confirmer l’approbation humaine de cette version tokenisée ?",
      )
    )
      return;
    setBusy(true);
    setStatus("");
    try {
      const saved = await bridge.saveDocument({
        documentRef: projection.document_id,
        versionRef: projection.version_id,
        editor: editor.getJSON(),
        approve: true,
      });
      const next = await bridge.loadDocument({
        documentRef: saved.document_id,
        versionRef: saved.version_id,
      });
      setProjection(next);
      setDossierPreview(false);
      setEmbeddingReady(next.rag_ready);
      await refreshSavedDocuments();
      setStatus(
        "Version tokenisée approuvée et enregistrée dans le coffre local.",
      );
    } catch {
      setStatus("Échec fermé : l’approbation n’a pas été enregistrée.");
    } finally {
      setBusy(false);
    }
  }

  async function searchDocuments(event) {
    event.preventDefault();
    if (busy || !embeddingReady || !searchQuery.trim()) return;
    setBusy(true);
    setStatus(
      "Recherche hybride locale. La requête est redacted avant embedding et recherche lexicale.",
    );
    try {
      const results = await bridge.searchLocalDocuments(searchQuery);
      setSearchResults(results);
      setStatus(
        results.length
          ? `${results.length} extrait(s) tokenisé(s) trouvé(s).`
          : "Aucun extrait pertinent trouvé.",
      );
    } catch {
      setSearchResults([]);
      setStatus(
        "Recherche locale indisponible ou redaction incomplète. Aucun extrait n’a été transmis.",
      );
    } finally {
      setBusy(false);
    }
  }

  async function openOriginal() {
    if (!projection || busy) return;
    if (
      ![
        "application/pdf",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
      ].includes(projection.source.mime_type)
    ) {
      setStatus("Ce format reste disponible uniquement sous forme tokenisée.");
      return;
    }
    try {
      const currentProjection = await bridge.loadDocument({
        documentRef: projection.document_id,
        versionRef: projection.version_id,
      });
      await bridge.openOriginal({
        documentRef: currentProjection.document_id,
        versionRef: currentProjection.version_id,
        dossierRef: currentProjection.dossier_ref,
        originalRef: currentProjection.source.original_ref,
        viewerRef: currentProjection.source.viewer_ref,
        capabilityRef: currentProjection.source.capability_ref,
        mimeType: currentProjection.source.mime_type,
      });
      setStatus("Original ouvert dans le viewer natif autorisé.");
    } catch {
      setStatus("Viewer natif indisponible ou autorisation expirée.");
    }
  }

  const savedProjectionIsCurrent = useMemo(() => {
    if (!projection || !editor) return false;
    try {
      return editor.state.doc.eq(editor.schema.nodeFromJSON(projection.editor));
    } catch {
      return false;
    }
  }, [projection, editor, editorRevision]);

  return (
    <section
      className="document-workspace"
      aria-label="Dossier LocalFull tokenisé"
    >
      <div className="section-title">
        <div>
          <p className="eyebrow">LOCAL FULL · LANCEDB EMBEDDED</p>
          <h2>Document tokenisé</h2>
        </div>
        <div className="document-actions">
          <button
            type="button"
            onClick={() => void installEmbeddingModel()}
            disabled={busy}
          >
            {busy && !embeddingReady
              ? "Chargement du modèle…"
              : embeddingReady
                ? "Modèle RAG prêt"
                : "Installer / activer le modèle RAG"}
          </button>
          <button
            type="button"
            onClick={() => void pickDossier()}
            disabled={busy || dossierRecoveryRequired}
          >
            Choisir un dossier
          </button>
          <button
            type="button"
            onClick={() => void pick()}
            disabled={busy || dossierRecoveryRequired}
          >
            {busy ? "Traitement…" : "Choisir un fichier"}
          </button>
          {projection?.review_required && (
            <button
              type="button"
              onClick={() => void approveCurrentDocument()}
              disabled={busy || dossierRecoveryRequired || !editor}
            >
              Approuver la version
            </button>
          )}
          <button
            type="button"
            onClick={() => void save()}
            disabled={
              busy ||
              dossierPreview ||
              dossierRecoveryRequired ||
              !workspaceStateReady ||
              !projection ||
              projection.review_required ||
              !editor
            }
          >
            Enregistrer une version
          </button>
          <button
            type="button"
            onClick={() => void openOriginal()}
            disabled={busy || !projection}
          >
            Viewer natif
          </button>
          <button
            type="button"
            onClick={() => void publishTokenizedWorkspace()}
            disabled={
              busy ||
              dossierRecoveryRequired ||
              !workspaceStateReady ||
              !!workspacePublication ||
              !savedProjectionIsCurrent ||
              projection?.review_required
            }
          >
            Publier cette sélection (partielle)
          </button>
        </div>
      </div>
      <p className="status">
        Limites avant scan : 20 000 entrées, 128 niveaux et un état local chiffré
        d’environ 8 Mio. Une limite atteinte bloque le traitement complet;
        choisissez un sous-dossier si nécessaire.
      </p>
      {dossierRecoveryRequired && (
        <p className="status" role="alert">
          Une opération du dossier a expiré. Redémarrez le client puis vérifiez
          Documents enregistrés avant toute nouvelle ingestion.
        </p>
      )}
      {workspacePublication && (
        <aside className="status" aria-live="polite">
          <strong>Copie tokenisée partielle</strong>
          <p>
            Copie de la version enregistrée à sélectionner manuellement dans
            Claude Code ou Codex. Cette copie n’isole pas le processus client et
            ne prouve pas le contrôle de son trafic réseau.
          </p>
          <code>{workspacePublication.path}</code>
          <button
            type="button"
            onClick={() => void revokePublishedWorkspace()}
            disabled={busy}
          >
            Révoquer cette copie
          </button>
        </aside>
      )}
      {savedDocuments.length > 0 && (
        <nav
          className="saved-local-documents"
          aria-label="Documents du coffre local"
        >
          <strong>Documents enregistrés</strong>
          <ul>
            {savedDocuments.map((document) => (
              <li key={document.document_ref}>
                <button
                  type="button"
                  onClick={() => void loadSavedDocument(document)}
                  disabled={busy}
                >
                  {document.title_token_only || "Document sans titre"}
                </button>
              </li>
            ))}
          </ul>
        </nav>
      )}
      {inventory && (
        <div
          className="local-dossier-inventory"
          aria-label="Inventaire du dossier local"
        >
          <div className="dossier-summary">
            <strong>
              {inventory.complete
                ? "Scan du dossier terminé"
                : "Scan du dossier incomplet"}
            </strong>
            <span>
              {inventory.entries.length} entrée(s) · le scan est distinct du
              traitement. Les fichiers sont ensuite traités séquentiellement.
            </span>
            {dossierProgress && (
              <span role="status" aria-live="polite">
                Progression du lot : {dossierProgress.current}/
                {dossierProgress.total}
              </span>
            )}
            {busy && dossierProgress && (
              <button
                type="button"
                onClick={() => {
                  cancelDossierBatch.current = true;
                }}
              >
                Arrêter après le fichier actif
              </button>
            )}
            {inventory.complete &&
              inventory.entries.some(
                (entry) =>
                  entry.kind === "file" &&
                  (entry.status === "discovered" ||
                    (entry.status === "failed" &&
                      ["processing_failed", "interrupted"].includes(
                        entry.reason,
                      ))),
              ) && (
                <button
                  type="button"
                  onClick={() => void ingestWholeDossier()}
                  disabled={busy || dossierRecoveryRequired}
                >
                  Reprendre le traitement (
                  {
                    inventory.entries.filter(
                      (entry) =>
                        entry.kind === "file" &&
                        (entry.status === "discovered" ||
                          (entry.status === "failed" &&
                            ["processing_failed", "interrupted"].includes(
                              entry.reason,
                            ))),
                    ).length
                  }{" "}
                  fichiers)
                </button>
              )}
          </div>
          <nav className="dossier-breadcrumbs" aria-label="Emplacement du dossier">
            <button type="button" onClick={() => setDossierFolder("")}>Dossier</button>
            {dossierFolder.split("/").filter(Boolean).map((part, index, parts) => {
              const path = parts.slice(0, index + 1).join("/");
              return <React.Fragment key={path}><span aria-hidden="true">/</span><button type="button" onClick={() => setDossierFolder(path)}>{part}</button></React.Fragment>;
            })}
          </nav>
          <ul>
            {listDossierFolder(inventory.entries, dossierFolder).map((entry) => (
              <li key={entry.reference}>
                {entry.kind === "directory" && <button type="button" onClick={() => setDossierFolder(entry.relative_path)}>{entry.relative_path.split("/").at(-1)} /</button>}
                <span className={`dossier-entry-status ${entry.status}`}>
                  {{
                    discovered: "À traiter",
                    processing: "En cours",
                    ready: "Prêt",
                    needs_review: "À revoir",
                    failed: "Échec",
                  }[entry.status] || entry.status}
                </span>
                <span className="dossier-entry-path">
                  {entry.relative_path}
                </span>
                {entry.reason && (
                  <small>
                    {entry.reason === "processing_failed"
                      ? "Extraction, pseudonymisation ou stockage en échec. Le texte du document n’est pas affiché ici."
                      : entry.reason === "ingestion_timeout"
                        ? "Délai dépassé après 30 minutes. Redémarrez le client, puis vérifiez Documents enregistrés avant toute reprise du dossier."
                        : entry.reason === "outcome_uncertain"
                          ? "Le document a peut-être été enregistré. Cette version ne peut pas être relancée; modifiez le fichier puis rescanez le dossier."
                          : entry.reason === "source_changed"
                            ? "La source a changé. Scannez à nouveau le dossier avant de traiter cette version."
                            : entry.reason}
                  </small>
                )}
                {inventory.complete &&
                  entry.kind === "file" &&
                  (entry.status === "discovered" ||
                    (entry.status === "failed" &&
                      ["processing_failed", "interrupted"].includes(
                        entry.reason,
                      ))) && (
                    <button
                      type="button"
                      onClick={() => void ingestDossierEntry(entry)}
                      disabled={busy || dossierRecoveryRequired}
                    >
                      {entry.status === "failed" ? "Réessayer" : "Traiter"}
                    </button>
                  )}
              </li>
            ))}
          </ul>
          {!embeddingReady && (
            <p className="status">
              Le modèle RAG est facultatif pour le traitement. Le modèle GLiNER2
              doit déjà être installé.
            </p>
          )}
        </div>
      )}
      {projection && (
        <>
          <p className="document-meta">
            {dossierPreview ? "Aperçu tokenisé en lecture seule" : "Projection tokenisée éditable"} · {projection.source.mime_type} · version opaque {projection.version_id}
          </p>
          {dossierPreview ? <ReadOnlyProjection content={projection.editor} /> : <div className="document-editor-frame"><EditorContent editor={editor} /></div>}
        </>
      )}
      <form
        className="local-search"
        onSubmit={(event) => void searchDocuments(event)}
      >
        <label htmlFor="local-search-query">
          Rechercher dans les documents tokenisés
        </label>
        <div className="document-actions">
          <input
            id="local-search-query"
            value={searchQuery}
            onChange={(event) => setSearchQuery(event.target.value)}
            maxLength={16_000}
            placeholder="Question ou mots-clés, y compris des PII"
            disabled={busy || !embeddingReady}
          />
          <button
            type="submit"
            disabled={busy || !embeddingReady || !searchQuery.trim()}
          >
            Rechercher localement
          </button>
        </div>
        <p className="status">
          La requête peut contenir des informations sensibles : elle est traitée
          par le détecteur local avant l’index lexical et vectoriel.
        </p>
      </form>
      {searchResults.length > 0 && (
        <ol
          className="local-search-results"
          aria-label="Résultats de recherche locale"
        >
          {searchResults.map((result, index) => (
            <li key={`${result.ordinal}-${index}`}>
              <strong>{result.title_token_only}</strong>
              <p>{result.content_token_only}</p>
              <small>
                Extrait {result.ordinal + 1} · score {result.score.toFixed(3)}
              </small>
              <button
                type="button"
                disabled={busy}
                onClick={() => onAddSearchContext(result)}
              >
                Ajouter au contexte de Claude / Codex
              </button>
            </li>
          ))}
        </ol>
      )}
      {status && (
        <p className="status" role="status">
          {status}
        </p>
      )}
      {workspaceRestoreError && (
        <p className="status" role="alert">
          {workspaceRestoreError}
        </p>
      )}
      {!workspaceStateReady && (
        <button
          type="button"
          disabled={busy || workspaceRestoreBusy}
          onClick={() => {
            setWorkspaceRestoreBusy(true);
            void bridge
              .getTokenizedWorkspace()
              .then((publication) => {
                setWorkspacePublication(publication);
                setWorkspaceStateReady(true);
                setWorkspaceRestoreError("");
                setStatus("");
              })
              .catch((error) => {
                const detail =
                  typeof error === "string" ? error : error?.message;
                setWorkspaceRestoreError(
                  detail
                    ? `${detail}. Enregistrement et publication bloqués jusqu’à la restauration de l’état de la copie précédente.`
                    : "Impossible de restaurer l’état de la copie tokenisée; enregistrement et publication bloqués.",
                );
              })
              .finally(() => setWorkspaceRestoreBusy(false));
          }}
        >
          Réessayer la restauration de la copie
        </button>
      )}
      {!projection && (
        <p className="empty-history">
          Choisissez un document ou un dossier : Hacienda lance l’extraction,
          l’OCR requis, la détection NER et la pseudonymisation localement;
          l’indexation RAG est facultative.
        </p>
      )}
    </section>
  );
}

function dossierFailureReason(error) {
  const detail = typeof error === "string" ? error : error?.message;
  if (detail?.startsWith("Dossier source changed")) return "source_changed";
  if (detail?.startsWith("Dossier ingestion timed out")) return "ingestion_timeout";
  if (detail?.startsWith("Dossier outcome is uncertain")) return "outcome_uncertain";
  return "processing_failed";
}

function isDossierRecoveryRequiredError(error) {
  const detail = typeof error === "string" ? error : error?.message;
  return detail?.startsWith("Dossier recovery requires an application restart");
}

function isDossierIngestOutcomeUncertainError(error) {
  const detail = typeof error === "string" ? error : error?.message;
  return detail?.includes("ingestion outcome is uncertain");
}

const VIEWER_TTL_MS = 59_000;

async function closeViewerWindow() {
  try {
    await getCurrentWindow().close();
  } catch {
    // The capability may already have expired and closed the native window.
  }
}

function LocalViewer() {
  const bridge = useMemo(() => createRendererBridge(invoke), []);
  const sessionActive = useRef(true);
  const [payload, setPayload] = useState(null);
  const [revealed, setRevealed] = useState({});
  const [loadingToken, setLoadingToken] = useState("");
  const [status, setStatus] = useState(
    "Chargement du viewer local token-only…",
  );

  useEffect(() => {
    let active = true;
    const closeTimer = window.setTimeout(() => {
      if (!active) return;
      sessionActive.current = false;
      setRevealed({});
      setStatus("Session locale expirée. Fermeture du viewer.");
      void closeViewerWindow();
    }, VIEWER_TTL_MS);

    bridge
      .localViewerContent()
      .then((content) => {
        if (!active) return;
        setPayload(content);
        setStatus("");
      })
      .catch(() => {
        if (!active) return;
        sessionActive.current = false;
        setRevealed({});
        setStatus(
          "Session viewer indisponible ou expirée. Fermeture sécurisée.",
        );
        window.setTimeout(() => void closeViewerWindow(), 700);
      });

    return () => {
      active = false;
      sessionActive.current = false;
      window.clearTimeout(closeTimer);
    };
  }, [bridge]);

  async function reveal(token) {
    if (!payload || loadingToken) return;
    setLoadingToken(token);
    setStatus("");
    try {
      const value = await bridge.revealLocalToken(token);
      if (!sessionActive.current) return;
      setRevealed((current) => ({ ...current, [token]: value }));
    } catch {
      if (!sessionActive.current) return;
      sessionActive.current = false;
      setRevealed({});
      setStatus(
        "Session viewer expirée ou token indisponible. Fermeture sécurisée.",
      );
      await closeViewerWindow();
    } finally {
      if (sessionActive.current) setLoadingToken("");
    }
  }

  return (
    <main className="shell local-viewer-shell">
      <header className="topbar">
        <div className="brand-mark" aria-hidden="true">
          H
        </div>
        <div>
          <p className="eyebrow">VIEWER LOCAL · SESSION 60 S</p>
          <h1>Révélation contrôlée</h1>
        </div>
        <button
          type="button"
          className="close-viewer"
          onClick={() => {
            sessionActive.current = false;
            setRevealed({});
            void closeViewerWindow();
          }}
        >
          Fermer
        </button>
      </header>
      {status && (
        <p className="status viewer-status" role="status">
          {status}
        </p>
      )}
      {payload && (
        <section
          className="workspace"
          aria-label="Contenu tokenisé dans le viewer local"
        >
          <h2>Contenu tokenisé</h2>
          <TokenizedChunk
            chunk={payload.tokenized}
            label="Document tokenisé du viewer local"
          />
          <div className="viewer-references">
            <h3>Tokens révélables un par un</h3>
            {payload.references.map((reference) => (
              <div
                className="viewer-reference"
                key={`${reference.token}-${reference.class}`}
              >
                <span
                  className={`pii-token pii-${normalizePiiClass(reference.class)}`}
                >
                  <span className="token-value">{reference.token}</span>
                  <span className="token-class-label">
                    {CLASS_LABELS[normalizePiiClass(reference.class)] ??
                      CLASS_LABELS.sensitive}
                  </span>
                </span>
                <button
                  type="button"
                  disabled={
                    Boolean(loadingToken) || Boolean(revealed[reference.token])
                  }
                  onClick={() => void reveal(reference.token)}
                >
                  {loadingToken === reference.token
                    ? "Révélation…"
                    : revealed[reference.token]
                      ? "Révélé"
                      : "Révéler"}
                </button>
                {revealed[reference.token] && (
                  <p className="revealed-value" role="status">
                    {revealed[reference.token]}
                  </p>
                )}
              </div>
            ))}
          </div>
          <p className="viewer-disclosure">
            Chaque clic demande un reveal local audité à usage unique. Cette
            fenêtre ne transmet jamais le plaintext au fournisseur.
          </p>
        </section>
      )}
    </main>
  );
}

function buildLocalViewerPayload(chunks) {
  const text = chunks.map((chunk) => chunk.text).join("\n");
  const references = new Map();
  for (const chunk of chunks) {
    for (const reference of chunk.references) {
      if (text.includes(reference.token)) {
        references.set(`${reference.token}\u0000${reference.class}`, reference);
      }
    }
  }
  const tokenReferences = [...references.values()];
  return {
    tokenized: { text, references: tokenReferences },
    references: tokenReferences,
  };
}

function App() {
  const ids = useMemo(createSessionIds, []);
  const bridge = useMemo(() => createRendererBridge(invoke), []);
  const [provider, setProvider] = useState("claude");
  const [turns, setTurns] = useState([]);
  const [conversationContext, setConversationContext] = useState([]);
  const [retrievedContext, setRetrievedContext] = useState([]);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [hasContent, setHasContent] = useState(false);
  const [hasSelection, setHasSelection] = useState(false);
  const [manualCategory, setManualCategory] = useState("person");
  const [piiStatus, setPiiStatus] = useState(null);
  const [openingViewer, setOpeningViewer] = useState(false);
  const editor = useEditor({
    extensions: [StarterKit.configure({ history: false }), SensitiveMark],
    content: "",
    editorProps: {
      attributes: {
        class: "composer-editor",
        id: "message-composer",
        "aria-label": "Message à envoyer au fournisseur",
        "aria-multiline": "true",
      },
    },
    onUpdate({ editor: currentEditor }) {
      setHasContent(!currentEditor.isEmpty);
    },
    onSelectionUpdate({ editor: currentEditor }) {
      const { from, to, empty } = currentEditor.state.selection;
      setHasSelection(
        !empty &&
          currentEditor.state.doc.textBetween(from, to, "\n").trim().length > 0,
      );
    },
  });
  const providerReady = canSendToProvider(piiStatus);

  useEffect(() => {
    let active = true;
    bridge
      .localPiiStatus()
      .then((status) => {
        if (active) setPiiStatus(status);
      })
      .catch(() => {
        if (active) setPiiStatus(null);
      });
    return () => {
      active = false;
    };
  }, [bridge]);

  useEffect(() => {
    editor?.setEditable(!busy);
  }, [busy, editor]);

  async function pseudonymizeSelection() {
    if (!editor || busy) return;
    const { from, to, empty } = editor.state.selection;
    if (empty) return;
    const value = editor.state.doc.textBetween(from, to, "\n");
    if (!value.trim()) return;
    setBusy(true);
    setError("");
    try {
      const tokenized = await bridge.pseudonymizeSelection({
        category: manualCategory,
        value,
      });
      const reference = tokenized.references[0];
      const inserted = editor.commands.insertContentAt(
        { from, to },
        {
          type: "text",
          text: tokenized.text,
          marks: [
            {
              type: "haciendaSensitive",
              attrs: {
                tokenId: reference.token,
                tokenClass: reference.class,
                mode: "pseudonymize",
                source: "manual",
                disclosure: "viewer-only",
              },
            },
          ],
        },
      );
      if (!inserted || !reference)
        throw new Error(
          "Local pseudonymization did not produce an insertable token",
        );
      setHasSelection(false);
    } catch {
      setError(
        "Pseudonymisation locale indisponible. La sélection n’a pas été ajoutée à l’historique.",
      );
    } finally {
      setBusy(false);
    }
  }

  async function openLocalViewer(chunks) {
    if (openingViewer) return;
    const payload = buildLocalViewerPayload(chunks);
    if (!payload.references.length) return;
    setOpeningViewer(true);
    setError("");
    try {
      await bridge.openLocalViewer(payload.tokenized, payload.references);
    } catch {
      setError(
        "Le viewer local autorisé n’a pas pu être ouvert. Aucun contenu original n’a été affiché ici.",
      );
    } finally {
      setOpeningViewer(false);
    }
  }

  async function submit(event) {
    event.preventDefault();
    if (!editor || busy) return;
    if (!providerReady) {
      setError(
        "Envoi désactivé : le runtime ne confirme pas un détecteur local complet.",
      );
      return;
    }
    const prompt = editor.getText({ blockSeparator: "\n" }).trim();
    if (!prompt) return;

    editor.commands.clearContent(true);
    setBusy(true);
    setError("");
    try {
      const request = createTurnRequest({
        ...ids,
        prompt,
        context: [...conversationContext, ...retrievedContext],
      });
      const response = await bridge.stream(provider, request);
      const chunks = readTokenizedChunks(
        response,
        ids.conversationId,
        ids.contextId,
      ).sort((left, right) => left.sequence - right.sequence);
      const turnNumber = conversationContext.length / 2 + 1;
      setConversationContext((current) => [
        ...current,
        { label: `User turn ${turnNumber}`, content: prompt },
        {
          label: `Assistant turn ${turnNumber}`,
          content: chunks.map((chunk) => chunk.text).join("\n"),
        },
      ]);
      setTurns((current) => [
        ...current,
        { provider, chunks, sequence: current.length },
      ]);
    } catch {
      setError(
        "Échec fermé : le fournisseur ou le filtre local est indisponible. Aucun texte de réponse n’a été ajouté à l’historique.",
      );
    } finally {
      setBusy(false);
    }
  }

  return (
    <main className="shell">
      <header className="topbar">
        <div className="brand-mark" aria-hidden="true">
          H
        </div>
        <div>
          <p className="eyebrow">HACIENDA · LOCAL FIRST</p>
          <h1>Secrecy Client</h1>
        </div>
        <span className="session-badge">
          <span className="session-dot" />
          Session éphémère
        </span>
      </header>

      <section className="workspace" aria-label="Conversation sécurisée">
        <LocalDocumentWorkspace
          bridge={bridge}
          onAddSearchContext={(result) =>
            setRetrievedContext((current) => [
              ...current.filter(
                (item) => item.content !== result.content_token_only,
              ),
              {
                label: result.title_token_only,
                content: result.content_token_only,
              },
            ])
          }
        />
        <div className="section-title">
          <div>
            <p className="eyebrow">ESPACE DE TRAVAIL</p>
            <h2>Conversation tokenisée</h2>
          </div>
          <label className="provider-picker">
            <span>Fournisseur</span>
            <select
              value={provider}
              onChange={(event) => setProvider(event.target.value)}
              disabled={busy}
            >
              <option value="claude">Claude Desktop</option>
              <option value="codex">Codex</option>
            </select>
          </label>
        </div>

        <p
          className={`detector-status ${providerReady ? "ready" : "blocked"}`}
          role="status"
          aria-live="polite"
        >
          Détecteur local :{" "}
          {piiStatus?.detector === "local_model"
            ? "modèle local prêt"
            : piiStatus?.detector === "regex_only"
              ? "regex uniquement"
              : "indisponible"}
          {providerReady ? " · envoi autorisé" : " · envoi bloqué"}
        </p>

        <TokenizedHistory
          turns={turns}
          onOpenViewer={openLocalViewer}
          openingViewer={openingViewer}
        />

        <form className="composer" onSubmit={submit}>
          <label className="composer-label" htmlFor="message-composer">
            Votre message
          </label>
          <div className="editor-frame">
            <EditorContent editor={editor} />
          </div>
          <ManualPseudonymizationPanel
            category={manualCategory}
            onCategoryChange={setManualCategory}
            disabled={!editor || !hasSelection || busy}
            onPseudonymize={() => void pseudonymizeSelection()}
          />
          <div className="composer-footer">
            <p>
              Le message est envoyé au bridge Tauri pour traitement local avant
              transport.
            </p>
            <button
              type="submit"
              disabled={!editor || busy || !hasContent || !providerReady}
            >
              {busy ? "Traitement local…" : "Envoyer"}
            </button>
          </div>
        </form>
        {error && (
          <p className="error-banner" role="alert">
            {error}
          </p>
        )}

        <OriginalViewer />
      </section>
      <footer className="footer-note">
        Les conversations et les messages ne sont pas enregistrés sur cet
        appareil.
      </footer>
    </main>
  );
}

const root = createRoot(document.getElementById("app"));
const isLocalViewer =
  new URLSearchParams(window.location.search).get("viewer") === "local";
root.render(isLocalViewer ? <LocalViewer /> : <App />);
