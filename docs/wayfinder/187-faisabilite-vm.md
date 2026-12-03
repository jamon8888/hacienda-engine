# Wayfinder #187 — Faisabilité des VM strictes macOS et Windows

> Note de faisabilité documentaire — 2026-11-27, liée à la carte #118 et à la décision de confinement #137.
> Cette note distingue les capacités documentées des plateformes des garanties Hacienda encore à prouver. Aucune VM ni application officielle n’a été exécutée dans le cadre de cette recherche.

## Décision provisoire

Le confinement par VM est **techniquement plausible**, mais la faisabilité du mode strict n’est pas démontrée pour Hacienda ni pour les applications officielles ChatGPT et Claude. Les pistes à éprouver sont Virtualization.framework sur Mac et une VM Hyper-V dédiée sur Windows Pro/Enterprise. Windows Sandbox constitue un candidat de comparaison hors ligne; sa configuration ne suffit pas à autoriser le seul gateway Hacienda. Ne pas activer le mode strict pour une combinaison OS/application tant que les preuves de réseau, de données, de révisions et de nettoyage ne sont pas obtenues.

## Frontière hôte/invité

La décision #137 place les applications IA et leurs exécutants dans la VM, avec seulement une copie de travail tokenisée; le coffre original reste sur l’hôte. Le Secrecy Client Tauri doit donc rester l’autorité hôte pour le coffre, les clés, la rédaction, l’audit et l’acceptation des révisions. Les apps peuvent exiger une authentification dans la VM : un secret de session temporaire peut y exister, mais aucun credential du trousseau hôte ne doit y être copié et l’overlay doit le supprimer à la fermeture. **Déduction à prototyper :** l’hôte publie une projection tokenisée par un canal étroit et authentifié vers l’invité, puis réimporte une révision que le pipeline Hacienda valide avant d’ajouter une version. Cette liaison ne doit exposer ni chemin de coffre, ni clé, ni partage de dossier générique; elle n’est pas démontrée par le code actuel.

Candidats de transport documentés : Apple fournit `VZVirtioSocketDevice` pour des ports hôte/invité; Hyper-V fournit des Hyper-V sockets (`AF_HYPERV` côté hôte Windows et `AF_VSOCK` pour un invité Linux) qui ne passent pas par le réseau IP. Le service Hyper-V doit être enregistré côté hôte et son transport est un flux. **Ces primitives ne fournissent pas le protocole Hacienda** : authentification liée à la session, opérations autorisées, limites de taille, rejet des chemins arbitraires et révocation à la fermeture restent à concevoir et à prouver. [Apple — VZVirtioSocketDevice](https://developer.apple.com/documentation/virtualization/vzvirtiosocketdevice), [Microsoft — Hyper-V sockets](https://learn.microsoft.com/en-us/windows-server/virtualization/hyper-v/make-integration-service)

### Contrat minimal à prototyper

La réponse actuelle `DocumentProjectionResponse` de Tauri contient sous `source` des références `original_ref`, `viewer_ref` et `capability_ref` en plus du contenu tokenisé. Ne pas sérialiser cette réponse entière dans le guest. [DTO et projection LocalFull](../../apps/hacienda-secrecy-client/src-tauri/src/main.rs)

Les commandes Tauri `load_document` et `save_document` exigent aussi la fenêtre principale; `save_document` enregistre ensuite le binding d’original dans l’état du viewer natif. Le bridge VM ne doit donc pas exposer ces commandes telles quelles. Il doit appeler le service hôte par une façade dédiée qui conserve les contrôles de version/pipeline, mais n’exporte pas les capacités du viewer.

Le bridge devrait exposer uniquement :

1. **Ouvrir la projection** : l’hôte publie les fichiers de travail tokenisés autorisés avec un identifiant de document propre à la session et leur version parente; aucun chemin hôte, référence original/viewer/capability, clé, RAG/provenance non nécessaire ou accès de recherche générique.
2. **Soumettre une révision** : le guest retourne l’identifiant de session-document, la version parente et le contenu édité. L’hôte résout lui-même la vraie référence, vérifie l’autorisation/session/version et appelle le pipeline Hacienda avant append; il ne retourne que le statut et la nouvelle version opaque.
3. **Fermer la session** : l’hôte révoque les identifiants du bridge et du gateway, ferme les connexions et détruit l’overlay.

Aucun endpoint de lecture de chemin, d’écriture directe, d’ouverture d’original ou d’exécution de commande. Le DTO de bridge doit être distinct des DTO renderer existants. Ce contrat est une proposition minimale, pas une implémentation existante.

Le prototype #187 porte sur ce broker hôte/invité et l’exécution des apps IA dans le guest; il ne consiste pas à déplacer le Secrecy Client et son coffre dans la VM.

## Capacités documentées

### Windows

- Windows Sandbox est éphémère : fermer la sandbox supprime son contenu. Elle est prise en charge sur Windows Pro, Enterprise et Education, pas Home. Elle exige la virtualisation matérielle activée; une sandbox hébergée dans une VM exige la virtualisation imbriquée. [Microsoft — Windows Sandbox](https://learn.microsoft.com/en-us/windows/security/application-security/application-isolation/windows-sandbox/), [installation et prérequis](https://learn.microsoft.com/en-us/windows/security/application-security/application-isolation/windows-sandbox/windows-sandbox-install)
- Le réseau et le presse-papiers sont activés par défaut; un fichier `.wsb` peut les désactiver et peut partager des dossiers hôte en lecture seule ou lecture-écriture. La configuration documentée permet de couper tout le réseau, pas de limiter l’egress à une destination Hacienda. [Microsoft — configuration `.wsb`](https://learn.microsoft.com/en-us/windows/security/application-security/application-isolation/windows-sandbox/windows-sandbox-configure-using-wsb-file)
- Le Microsoft Store n’est pas disponible dans Windows Sandbox. Un package `.appx` peut être installé manuellement, mais Microsoft précise qu’il ne peut pas être téléchargé depuis le Store dans la sandbox. OpenAI distribue l’application Windows via le Store : installation, authentification et fonctionnement du package officiel dans une sandbox restent à démontrer. [Microsoft — FAQ Sandbox](https://learn.microsoft.com/en-us/windows/security/application-security/application-isolation/windows-sandbox/windows-sandbox-faq), [OpenAI — application Windows](https://help.openai.com/en/articles/20001276-moving-to-the-new-chatgpt-desktop-app)
- Hyper-V client est une piste pour une VM Windows dédiée. Microsoft indique Windows 10/11 Pro ou Enterprise, un CPU 64 bits avec SLAT et extensions de virtualisation comme prérequis; Home n’est pas pris en charge pour le rôle Hyper-V. La politique réseau Hacienda doit être construite et prouvée séparément : l’existence d’Hyper-V ou d’un switch virtuel ne prouve pas l’egress exclusif vers le gateway. [Microsoft — installer Hyper-V](https://learn.microsoft.com/en-us/windows-server/virtualization/hyper-v/get-started/install-hyper-v)

**Déduction :** Windows Sandbox est utile comme contrôle négatif « aucune sortie réseau », mais ne satisfait pas à elle seule « gateway uniquement ». Une VM Hyper-V dédiée est le candidat principal pour tester ChatGPT Desktop et Claude; il faut encore établir l’installation propre, le routage fermé, l’absence de fallback et la suppression de son overlay.

### macOS

- Apple fournit Virtualization.framework pour créer et gérer des VM sur Mac Intel et Apple silicon, avec macOS ou Linux comme invité. L’application hôte choisit explicitement les appareils invités et peut démarrer, arrêter, suspendre ou reprendre une VM. [Apple — Virtualization](https://developer.apple.com/documentation/virtualization)
- L’installation d’un invité macOS utilise une image de restauration et une configuration compatible avec le modèle matériel pris en charge par l’hôte. Les exemples Apple montrent également une base disque commune avec des configurations/identifiants de VM distincts, mais cela ne prouve pas le nettoyage, la signature ou la politique d’egress du client Hacienda. [Apple — installer macOS dans une VM](https://developer.apple.com/documentation/virtualization/installing-macos-on-a-virtual-machine), [exemple Apple de VM macOS](https://developer.apple.com/documentation/virtualization/running-macos-in-a-virtual-machine-on-apple-silicon)

**Déduction :** Virtualization.framework est le candidat natif à étudier. Le prototype doit vérifier les entitlements, la signature et les permissions effectivement exposées, la création d’un overlay jetable et le blocage des sorties si le gateway est indisponible. La documentation API n’est pas une preuve de ces contrôles.

## Applications et rétention fournisseur

### Claude

- Anthropic décrit Cowork comme une application desktop macOS/Windows utilisant une VM Linux via l’hyperviseur Apple ou HCS. Dans sa première architecture, la boucle agent était dans la VM; l’architecture décrite ensuite place la boucle agent et les MCP locaux côté hôte, tandis que l’exécution du code demeure isolée. Cowork peut accéder aux seuls dossiers explicitement accordés; les contrôles MDM de chemins et marketplaces admin sont documentés. Ces garanties propres à Cowork ne prouvent pas celles de Claude Desktop/Chat standard ni du montage Hacienda. [Anthropic — architecture de confinement de Claude](https://www.anthropic.com/research/how-we-contain-claude)
- Anthropic documente un incident où une allowlist vers le domaine API officiel a laissé passer une exfiltration vers un compte contrôlé par un attaquant; la correction a ajouté un proxy qui valide un jeton propre à la VM. Le test doit vérifier les capacités et la provenance des opérations, pas seulement le nom de domaine. [Anthropic — incident et correction](https://www.anthropic.com/research/how-we-contain-claude#risk-we-missed-exfiltration-through-an-approved-domain)
- La documentation Anthropic pour les responsables IT décrit Claude.ai/Cowork comme des produits avec état, sans ZDR disponible pour ces surfaces; les plans Enterprise peuvent avoir des fenêtres de rétention personnalisées à partir de 30 jours. Elle indique que le ZDR est proposé pour Claude Platform API et Claude Code pour les clients admissibles. Confirmer l’offre et le contrat applicables au compte de test; la suppression de la VM ne supprime pas un historique distant. [Anthropic — FAQ pour les responsables IT (PDF)](https://www-cdn.anthropic.com/files/4zrzovbb/website/4b29cc317c727542642b5056e412cf8e779e13d8.pdf)

**Déduction :** si le strict exige zéro rétention fournisseur, la doc consultée ne permet pas de qualifier Claude.ai/Cowork. Si l’exigence est l’absence de clair PII chez le fournisseur, Hacienda doit prouver la tokenisation de tous les payloads; la rétention des tokens reste une décision de politique séparée.

### ChatGPT

- L’application desktop regroupe Chat et Work, avec Codex comme surface distincte. Work sur desktop peut ouvrir des fichiers locaux; ses messages/contexte peuvent être stockés dans le cloud, et certaines conversations cloud Work se synchronisent entre appareils. Les politiques Enterprise peuvent restreindre Browser Use, Computer Use, uploads/downloads et les sites accessibles; une politique configurée doit être vérifiée sur le compte et la version réellement testés. [OpenAI — Work et Codex](https://help.openai.com/en/articles/20001275-chatgpt-work-and-codex), [contrôles Browser/Computer Use](https://help.openai.com/en/articles/20001510-manage-browser-and-computer-use-in-your-enterprise-workspace), [synchronisation Work](https://help.openai.com/en/articles/20001548-agent-security-and-local-work-sync-in-chatgpt)
- La doc macOS indique que l’application peut garder localement des données telles que les titres de chats et crée un fichier temporaire local pour certaines captures d’écran; les fichiers uploadés peuvent être stockés séparément dans le cloud. [OpenAI — rétention dans l’application macOS](https://help.openai.com/en/articles/9268871-data-retention-in-the-chatgpt-macos-app)
- Les chats ordinaires sont conservés jusqu’à suppression ou application d’une politique; Temporary Chat peut être conservé jusqu’à 30 jours et les chats temporaires d’espaces Enterprise admissibles apparaissent dans la Compliance API pendant 30 jours. Le ZDR documenté par OpenAI vise l’API et ses endpoints éligibles; aucune source consultée ne garantit ce ZDR pour l’application ChatGPT Desktop. [OpenAI — rétention ChatGPT](https://help.openai.com/en/articles/8983778-chat-and-file-retention-in-chatgpt), [Temporary Chat](https://help.openai.com/en/articles/8914046-temporary-chat-in-chatgpt), [ZDR API et limites par endpoint](https://developers.openai.com/api/docs/guides/your-data)

**Déduction :** ne pas assimiler Temporary Chat, le réglage Enterprise ou l’effacement de l’overlay à zéro rétention distante. Si zéro rétention distante est une exigence absolue, la surface Desktop doit être refusée tant qu’une garantie spécifique à ce produit/compte n’est pas établie.

## Point d’intégration Hacienda déjà présent

Le flux de révision tokenisée existe dans LocalFull : l’interface expose une projection tokenisée et appelle `saveDocument`; le backend vérifie que la version parente est courante, réémet l’édition via le pipeline PII, ajoute une nouvelle version et échoue fermé en cas d’erreur. [Interface LocalFull](../../apps/hacienda-secrecy-client/src/main.jsx), [sauvegarde Rust](../../apps/hacienda-secrecy-client/src-tauri/src/main.rs)

**Limite de format à résoudre avant le bridge :** `ingest_path` lit les octets d’origine, déduit le MIME de l’extension (`pdf`, `docx`, `xlsx`, `pptx`, texte, CSV, JSON), puis appelle Xberg et persiste la projection. Il refuse l’ingestion tant que le modèle d’embeddings LocalFull n’est pas prêt; l’installation/activation du modèle est donc une précondition actuelle même pour un document destiné seulement à l’application invitée. Les features `pdf`, `office` et `excel` sont activées dans le manifeste Tauri; le registre Xberg compile ainsi les extracteurs PDF, DOCX/PPTX, Excel et CSV utilisés par les MIME envoyés. Ce mapping d’extension n’est toutefois pas une validation du contenu réel : le sélecteur accepte tout fichier, les octets sont transmis sous le MIME déduit du nom et les types inconnus deviennent `application/octet-stream`; l’extraction peut échouer fermé. Hacienda appelle `safe_extraction_config`, qui force `disable_ocr` quand aucune configuration OCR n’est donnée; l’import LocalFull utilise `HaciendaConfig::default()` sans configuration OCR. Le PDF natif textuel est pris en charge, mais un PDF scanné ne bénéficie donc pas d’une garantie OCR. Les documents chargés sont gardés dans le `HashMap` du service LocalFull en mémoire; `load` ne retrouve que les documents de cette session de processus et leur version courante. Un bridge après redémarrage aurait donc besoin d’une nouvelle sélection/résolution hôte, pas seulement d’un identifiant opaque sauvegardé par l’invité. `DocumentProjectionResponse` contient la projection éditeur Tiptap JSON, mais aussi `original_ref`, `viewer_ref` et `capability_ref` sous `source` : cette réponse ne peut pas être transférée telle quelle à l’invité. `SaveDocumentRequest` attend `{ document_ref, version_ref, editor }`. L’éditeur est aplati en texte récursivement, traité par l’issuer PII, puis reprojeté avant l’ajout append-only; la mise en forme/nature de fichier d’origine n’est pas conservée comme round-trip. Dans le code de l’application inspecté, aucun export de cette projection en fichier PDF/Office natif n’est exposé. Le bridge pourrait renvoyer au Secrecy Client une révision JSON Tiptap, mais fournir aux applications invitées un fichier Office/PDF tokenisé exigerait un exporteur et une validation de format distincts.

Sources du constat : [ingestion, limites, projection et commandes Tauri](../../apps/hacienda-secrecy-client/src-tauri/src/main.rs), [features compilées du client](../../apps/hacienda-secrecy-client/src-tauri/Cargo.toml), [OCR implicite désactivé par la façade](../../hacienda-core/src/facade.rs), [issuer, aplatissement texte et reprojection](../../crates/hacienda-backend/src/lib.rs), [validation renderer des références de projection](../../apps/hacienda-secrecy-client/src/tauri-bridge.js).

Le workflow desktop compile le client pour macOS et Windows, mais ne constitue pas un lanceur VM ni une preuve du réseau, de l’isolement ou du nettoyage. [Workflow de build](../../.github/workflows/build-desktop.yaml)

## Protocole minimal à exécuter sur machines réelles

Répéter chaque scénario pour chaque couple **OS × édition × application × surface produit × version** avec des documents et marqueurs PII synthétiques uniquement.

1. Consigner l’OS/édition, le modèle matériel, l’hyperviseur, l’application, le canal/surface, les versions, les signatures et les hashes de l’image et des binaires.
2. Vérifier que l’invité ne voit que le workspace tokenisé et des références opaques; chercher un marqueur synthétique dans les chemins, profils, caches et logs invités.
3. Modifier un token; vérifier une nouvelle révision avec le bon parent. Vérifier qu’une version périmée ou une édition rejetée par le pipeline n’écrit rien.
4. Avec un observateur indépendant du proxy, prouver que le LAN, Internet direct et les destinations témoins sont inaccessibles, que seul le gateway est atteignable, et que l’arrêt du gateway bloque les opérations sans fallback.
5. Vérifier séparément clipboard, drag/drop, captures/partage d’écran, audio, téléchargements, connecteurs, MCP locaux/distants, Computer Use, Work/Cowork, Codex et tâches/cloud sync selon la surface testée.
6. Après arrêt normal, crash, redémarrage et mise à jour, vérifier que l’overlay, les cookies, credentials, chats locaux, captures temporaires, caches et téléchargements invités sont supprimés. Documenter distinctement les données envoyées au fournisseur et leur durée de rétention applicable.
7. Refuser strict mode pour toute combinaison où une sortie, un contenu non tokenisé, un secret ou un état non autorisé n’est pas inspectable ou dont le nettoyage ne peut être démontré.

## État et limites

- **Prouvé par documentation/code :** les capacités des plateformes et politiques citées ci-dessus; le chemin LocalFull de sauvegarde versionnée; la compilation multi-OS du client.
- **Inféré, à valider :** Hyper-V et Virtualization.framework comme candidats prioritaires; Sandbox comme contrôle offline; aucun bénéfice du runtime VM ne garantit la médiation des appels de l’application ou la rétention fournisseur.
- **Non vérifié :** installation et authentification de ChatGPT/Claude dans ces VM; egress exclusif au gateway; interception TLS; comportement en crash/perte gateway; isolation des périphériques; nettoyage de l’image/overlay; politiques et contrats fournisseur du compte réel.

Le poste d’audit était Linux sans KVM ni outils de VM disponibles lors de l’inspection précédente. Aucun essai matériel macOS ou Windows n’est revendiqué. La preuve finale doit être exécutée et conservée par plateforme; les exigences de conformité et de rétention distante restent à valider avec les fournisseurs concernés.
