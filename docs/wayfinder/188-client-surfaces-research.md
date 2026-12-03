# Wayfinder #188 — Surfaces locales Claude et Codex

- Vérifié le : 2026-11-27
- Périmètre : documentation officielle actuelle, pas de tests matériels ni d’analyse réseau des binaires.
- Sources : liens primaires Anthropic/OpenAI cités par section.

## Conclusion

Le chemin supportable est une **copie de travail tokenisée**, créée et gérée par Secrecy Client, ouverte comme dossier local par un client de code local. Le dossier source ne doit jamais être choisi comme workspace par Claude/Codex. L’accès local au workspace et le routage des appels modèle sont deux contrôles distincts : ouvrir un dossier ne route pas le réseau par Hacienda.

À ce stade, les seules cibles réalistes à prototyper sont **Claude Code en session locale** et **Codex desktop/CLI en projet local**, chacun avec un provider Hacienda explicitement configuré. Claude chat/Cowork et ChatGPT Chat ne doivent pas être annoncés comme intégrations équivalentes sans preuve spécifique.

## Faits documentés et inférences

**Faits documentés par les éditeurs :** Claude Code Desktop choisit un dossier local; quand une session locale utilise un compte Claude, Desktop fixe `ANTHROPIC_BASE_URL` à l’hôte API Anthropic et ignore les valeurs utilisateur; Desktop propose une configuration d’inférence tierce pour les gateways. Codex local peut travailler dans un projet/dossier local, et Codex accepte un provider configuré avec `base_url` et le protocole Responses. Cowork récent fait tourner les nouvelles tâches de certains plans dans le cloud et atteint les fichiers locaux par Desktop.

**Inférences de cette étude :** un workspace tokenisé devrait être sélectionnable comme dossier de projet dans ces applications; Claude Code Desktop pourrait utiliser le proxy Hacienda par sa configuration d’inférence tierce; Codex peut utiliser Hacienda si celle-ci implémente la compatibilité Responses requise. Les pages éditeur ne prouvent ni que chaque canal/version utilise le gateway pour tous ses appels, ni qu’il n’existe aucune sortie réseau secondaire. Ces points restent des essais de #133, avec observation réseau indépendante et tests macOS/Windows.

## Claude

### Claude Code local (cible à tester)

- Claude Code CLI prend le répertoire courant comme projet; installation officielle sur macOS et Windows/PowerShell. Le desktop Code tab permet aussi de sélectionner un dossier local, d’ajouter des dossiers et d’utiliser une session locale. ([Quickstart](https://code.claude.com/docs/en/quickstart), [Claude Code Desktop](https://code.claude.com/docs/en/desktop), consultés le 2026-11-27.)
- La CLI documente `ANTHROPIC_BASE_URL` et `HTTP_PROXY`/`HTTPS_PROXY`; un gateway Anthropic-compatible est donc une voie documentée pour la CLI. ([Environment variables](https://code.claude.com/docs/en/env-vars), consulté le 2026-11-27.)
- **Limite Desktop déterminante :** dans un local Code session connectée avec un compte Claude, Desktop définit `ANTHROPIC_BASE_URL` vers l’API Anthropic et ignore les valeurs locales de l’utilisateur. Anthropic documente une configuration d’inférence tierce distincte pour utiliser un gateway. Il faut la démontrer sur les versions réellement distribuées; ne pas promettre que définir une variable d’environnement suffit. ([Claude Code Desktop, “Environment variables in local sessions”](https://code.claude.com/docs/en/desktop), consulté le 2026-11-27.)
- **Inférence à éprouver :** cette option tierce permettrait de faire router la session par le proxy Hacienda. La documentation établit que l’option existe, mais ne démontre pas la couverture complète des flux, retries, streaming et connexions auxiliaires pour Hacienda.
- Si la session passe au cloud, elle quitte le poste et n’est plus un client local Hacienda-confined. Les sessions cloud peuvent envoyer/cloner le dépôt dans l’environnement distant; les exclure du profil de protection locale. ([Claude Code in the cloud](https://code.claude.com/docs/en/claude-code-on-the-web), consulté le 2026-11-27.)

### Claude Desktop chat / Cowork (ne pas inclure dans le profil strict)

- Cowork Desktop a accès aux dossiers locaux connectés par le pont Desktop. Depuis le changement annoncé le 2026-10-06, les nouvelles tâches Cowork Pro/Max/Ultra tournent dans le cloud; Desktop transmet au cloud la copie du fichier demandée. Cela expose le workspace au service Anthropic et ne prouve pas l’intermédiation du modèle par Hacienda. ([Cowork availability and local files](https://support.claude.com/en/articles/15520349-use-claude-cowork-on-web-desktop-and-mobile), consulté le 2026-11-27.)
- Claude Projects standard ne doit pas être confondu avec un workspace local. Ne pas utiliser l’application Chat sans essai démontrant dossier sélectionné, routage du modèle au gateway et inspection des pièces jointes/tous canaux.
- **Contrainte contractuelle à examiner avant distribution :** les conditions Claude Code indiquent que l’intégration dans un produit nécessite les termes commerciaux et que l’éditeur ne peut pas payer, revendre ou intermédier l’usage pour les utilisateurs; chacun doit s’authentifier avec son propre credential. Ne jamais collecter ni relayer les credentials de compte Claude. Faire valider le scénario Hacienda/gateway par Anthropic/juridique avant d’en faire une intégration distribuée. ([Legal and compliance](https://code.claude.com/docs/en/legal-and-compliance), consulté le 2026-11-27.)

## Codex

- **Codex desktop local project :** la vue Projects inclut des projets locaux reliés aux dossiers du poste; les chats peuvent lire et changer les fichiers des dossiers joints. Codex CLI travaille dans le répertoire courant ou un répertoire choisi avec `--cd`/`-C`. L’application ChatGPT Project standard, elle, n’ouvre pas directement un dossier local : les fichiers sont uploadés/connectés. ([Projects and chats](https://learn.chatgpt.com/docs/projects), consulté le 2026-11-27.)
- Codex supporte un provider/gateway configuré par `base_url`, avec authentification dédiée. **Son protocole model provider documenté est Responses API (`wire_api = "responses"`)**; le proxy Hacienda exposant seulement `/v1/chat/completions` ou `/v1/messages` ne suffit pas. La configuration provider est utilisateur/système, non un setting injecté par `.codex/config.toml` de projet, ce qui convient à un endpoint contrôlé par l’utilisateur/administrateur. ([Advanced configuration](https://learn.chatgpt.com/docs/config-file/config-advanced), [Connect to a gateway](https://learn.chatgpt.com/docs/enterprise/connect-to-a-gateway), consultés le 2026-11-27.)
- Le sandbox Codex gouverne séparément les permissions de fichiers et de réseau. Sur Windows, la documentation distingue MXC/elevated/unelevated et leurs niveaux d’isolation; un endpoint configuré n’est pas une preuve d’egress exclusif. Les environnements sans réseau peuvent aussi bloquer l’accès au gateway. En profil strict, il faut tester et faire appliquer la liste d’egress au niveau OS. ([Windows sandbox](https://learn.chatgpt.com/docs/windows/windows-sandbox), consulté le 2026-11-27.)
- La clé `chatgpt_base_url` porte sur l’authentification ChatGPT mais « ne configure pas chaque destination réseau Codex ». N’en déduire aucun confinement global. ([Configuration reference](https://learn.chatgpt.com/docs/config-file/config-reference), consulté le 2026-11-27.)

## Parcours produit à spécifier

1. **Choisir le dossier source dans Tauri.** Sélection explicite par le picker natif; le service crée un identifiant dossier durable. Inventaire récursif, confinement sous la racine, liens symboliques non suivis, formats réels vérifiés, politique explicite pour fichiers cachés, archives et erreurs.
2. **Traiter dans l’app.** Extraction locale; OCR local seulement si backend/modèles/langue vérifiés; détection/redaction Hacienda; pseudonymes réversibles; révision humaine des détections faibles; indexation RAG uniquement après tokenisation. État par fichier, et le dossier ne peut pas être publié complet s’il reste une erreur ou une revue en attente.
3. **Persister les frontières.** Coffre chiffré des originaux et correspondances sous clé protégée par le keychain OS; identités/version durables; index token-only; audit sans contenu. Le code actuel ne possède pas encore le coffre durable et conserve les bindings en mémoire.
4. **Créer un workspace géré distinct.** Matérialiser uniquement les projections tokenisées; noms et métadonnées remplacés par des alias opaques; aucun lien physique/symbolique vers l’original; aucun accès à la racine source, au coffre ou aux références viewer. Une mutation du workspace devient un candidat, jamais un writeback direct.
5. **Ouvrir le client local.** Pour Claude Code CLI/Codex CLI, lancer le binaire documenté avec le workspace comme cwd/`--cd`. Pour Claude Code Desktop/Codex Desktop, ouvrir/révéler le workspace puis faire sélectionner ce dossier par l’utilisateur dans l’UI officielle; aucun protocole public vérifié ici ne permet à Tauri de créer leur projet/session directement. Ne pas automatiser l’UI ni modifier les données internes des apps.
6. **Router l’inférence.** Configurer le gateway dans le profil officiel du provider : Claude Code via configuration tierce/gateway testée; Codex via gateway Responses API. Vérifier captures HTTP/SSE/WebSocket et sorties annexes. Une route modèle n’empêche pas par elle-même les sorties directes auth/update/plugins/browser/outils locaux.
7. **Réintégrer les edits.** Reprendre le diff token-only du workspace, l’associer à dossier/version/conversation, vérifier les références de tokens, repasser par Hacienda et créer une nouvelle version après validation humaine. Original toujours immuable; tout format sans import/export fidèle reste lecture seule ou sortie textuelle clairement annoncée.

## Ce qui reste à prouver expérimentalement

- Versions exactes des apps; API/UX stable pour ouvrir automatiquement un workspace sans contournement UI.
- Claude Code Desktop gateway config : endpoint, SSE, OAuth/API key et absence d’appels de génération directs.
- Codex desktop local project + gateway Responses : streaming, tools, retries, compaction, WebSocket, pièces jointes, OAuth et destinations secondaires.
- macOS et Windows : permissions dossier, lancement, sandbox fichier/réseau, redirection egress et panne gateway; aucun résultat documentaire ne remplace ces essais.
- Que noms, chemins, titres, presse-papiers, historiques, logs, caches, télémétrie, uploads et erreurs restent tokenisés ou exclus selon le contrat.

## Sources principales

- Anthropic Claude Code Quickstart — <https://code.claude.com/docs/en/quickstart>
- Anthropic Claude Code Desktop — <https://code.claude.com/docs/en/desktop>
- Anthropic Claude Code environment variables — <https://code.claude.com/docs/en/env-vars>
- Anthropic Claude Code cloud sessions — <https://code.claude.com/docs/en/claude-code-on-the-web>
- Anthropic Claude Code legal/compliance — <https://code.claude.com/docs/en/legal-and-compliance>
- Anthropic Cowork local/cloud behavior — <https://support.claude.com/en/articles/15520349-use-claude-cowork-on-web-desktop-and-mobile>
- OpenAI Projects and local projects — <https://learn.chatgpt.com/docs/projects>
- OpenAI Codex gateway configuration — <https://learn.chatgpt.com/docs/enterprise/connect-to-a-gateway>
- OpenAI Codex advanced configuration — <https://learn.chatgpt.com/docs/config-file/config-advanced>
- OpenAI Codex Windows sandbox — <https://learn.chatgpt.com/docs/windows/windows-sandbox>

## Revue API Context7 — Tauri / Xberg (2026-11-27)

Consultation Context7 des documentations courantes de Xberg et des plugins Tauri v2, comparées au `Cargo.toml` et aux commandes Tauri de ce dépôt. Les pages amont peuvent être plus récentes que les révisions épinglées dans le client; elles indiquent l’API à vérifier, pas la compatibilité binaire de cette révision.

- **Xberg OCR :** les exemples Rust amont activent l’extraction OCR avec `OcrConfig { backend: "tesseract", language: [...], .. }`; `force_ocr` peut forcer les pages PDF. Hacienda configure maintenant Tesseract `fra`+`eng` via `safe_extraction_config`; le Cargo active `ocr`, `bundle-tessdata-eng` et des backends Tract/Candle. Le build/packaging natif et les données de langue restent à vérifier par plateforme. Sources : [Rust OCR extraction](https://github.com/xberg-io/xberg/blob/main/docs-site/src/snippets/rust/ocr/ocr_extraction.md), [force_ocr](https://github.com/xberg-io/xberg/blob/main/docs-site/src/snippets-generated/rust/ocr/ocr_force_all_pages.md), [Rust API](https://github.com/xberg-io/xberg/blob/main/plugin/skills/xberg/references/rust-api.md).
- **Révision Xberg réellement épinglée :** la feature `ocr` enregistre le backend Tesseract; `bundle-tessdata-eng` n’inclut pas automatiquement les bibliothèques natives ni le français. Le client active ces features sans `tesseract-dynamic`; la compilation et la distribution doivent donc être prouvées, avec le bon binaire et les langues sur macOS, Windows et Linux.
- **Sélecteur Tauri :** le plugin officiel Dialog peut ajouter le chemin choisi aux scopes filesystem/asset et son scope n’est pas persistant au redémarrage; la doc conseille une commande dédiée quand la sécurité prime sur la facilité. Secrecy utilise déjà le picker `rfd` dans une commande Rust et garde les chemins côté host; l’inventaire ajouté conserve ce modèle au lieu d’autoriser la lecture filesystem depuis le renderer. Source : [Tauri dialog plugin](https://github.com/tauri-apps/plugins-workspace/tree/v2/plugins/dialog).
- **Lancement de CLI :** le plugin Shell documente `current_dir`, arguments et environnement, avec des scopes d’exécution qui valident le binaire et les arguments. Pour Claude Code/Codex CLI, une intégration ultérieure doit utiliser une commande host allowlistée, fournir uniquement le workspace géré comme répertoire de travail et ne jamais exposer une commande shell arbitraire au renderer. Source : [Tauri shell plugin](https://github.com/tauri-apps/plugins-workspace/tree/v2/plugins/shell).
- **Autorité Tauri :** permissions/capabilities décident quels webviews peuvent appeler quelles commandes; les scopes sont transmis aux commandes, mais le code de commande reste responsable de les interpréter et d’appliquer ses propres validations. Le chemin système doit donc rester côté host et chaque identifiant opaque doit être résolu et revalidé côté Rust. Source Context7 : [Tauri v2 security capabilities](https://v2.tauri.app/security/capabilities/), [runtime authority](https://v2.tauri.app/security/runtime-authority/).
- **LanceDB/RAG :** la documentation Rust décrit une base locale persistante et une recherche vectorielle; la création/upsert de données ne produit pas d’embeddings sans calcul explicite. Hacienda possède son propre `RagStore` et son contrat de provenance d’embedding; la documentation LanceDB amont ne prouve ni la persistance réellement configurée par ce client, ni l’atomicité/idempotence de ses versions. Sources Context7 : [LanceDB Rust](https://docs.rs/lancedb/latest/lancedb/), [query vectors](https://docs.rs/lancedb/latest/lancedb/query/trait.IntoQueryVector.html).

### Effet sur l’implémentation locale

- Le picker de dossier et l’inventaire restent dans `src-tauri`; le renderer ne transmet pas de chemin système et ne reçoit que l’identifiant dossier, un chemin relatif d’affichage et les identifiants opaques d’entrée.
- Le parcours dossier appelle maintenant le traitement séquentiel de Hacienda pour les formats renvoyés par le registre Xberg et charge le modèle avant le lot. L’état demeure en mémoire; ce n’est pas encore une publication atomique/durable.
- Le chemin configure explicitement OCR Tesseract français/anglais et produit la projection token-only avant RAG local. En plus des essais directs `xberg::extract` sur PNG et PDF image-only synthétiques, un essai du `LocalFullDocumentService` le 2026-11-28 a réussi sur un PDF image-only : OCR, GLiNER NER, pseudonymisation, embedding ONNX local, écriture LanceDB et recherche sans retour de l’email d’origine. Cela valide un seul document synthétique, avec un cache GLiNER existant et ONNX Runtime fourni par le paquet. Un garde-fou exige maintenant un résultat Xberg unique et sans erreur; son test unitaire passe. Les lots et corpus réels restent à prouver. Le build release Linux x86_64 et paquet Debian passent avec le préfixe utilisateur du VPS. L’interface démarre sous Xvfb avec WebKit du préfixe; le contrôle dynamique passe dans cet environnement. Le picker affiche toutefois une erreur générique d’inventaire et aucune sélection n’a abouti. L’installation des dépendances système est bloquée par sudo sans mot de passe. Les checks croisés macOS Intel et Windows MSVC s’arrêtent sur les compilateurs natifs absents du VPS.
- Le profil compile aussi reranker/sparse/late-interaction, mais le service Hacienda RAG ne les sélectionne pas encore : la recherche reste dense+lexicale.
