# Wayfinder #188 — Contrat du dossier local et des clients IA

- Date de validation documentaire : 2026-11-27
- Statut : **spécification finalisée; implémentation et preuves plateforme en cours**.
- Issue parente : [#118](https://github.com/jamon8888/hacienda-engine/issues/118)
- Suit les contrats de confiance [#125](125-topologie-confiance.md), viewer/édition [#129](../superpowers/specs/2026-11-14-wayfinder-129-editor-viewer-lancedb-contract.md), preuve client [#133](133-preuve-protection.md) et la faisabilité VM facultative [#187](https://github.com/jamon8888/hacienda-engine/issues/187).
- État client documenté séparément : [188-client-surfaces-research.md](188-client-surfaces-research.md).

## Décision produit

Secrecy Client ouvre un dossier source local, en inventorie les fichiers, extrait et traite localement les formats annoncés, applique la détection et pseudonymisation Hacienda, puis crée un **nouveau dossier de travail géré** contenant uniquement des projections tokenisées. Claude Code ou Codex pourront consommer ce workspace comme projet local après raccordement et preuve du canal. Le dossier source, ses chemins, le coffre et la table de correspondance ne sont jamais accessibles à ces agents.

Le lancement d’un client et l’accès local aux fichiers ne prouvent pas que ses appels réseau passent par Hacienda. L’intégration n’est affichée comme **protégée** que pour un triplet versionné OS/client/canal dont le routage, les flux auxiliaires et les pannes ont passé la preuve indépendante de #133/#155. Sinon l’UI indique explicitement « dossier tokenisé; routage non vérifié » et ne prétend pas confiner la session.

## Parcours normatif

### 1. Sélection et inventaire

1. L’utilisateur choisit un dossier avec le sélecteur natif Tauri. Il choisit explicitement le périmètre; aucune ingestion implicite du parent ou d’un dossier voisin.
2. Le client canonicalise la racine et parcourt récursivement les fichiers réguliers. Il ne suit aucun lien symbolique, junction ou reparse point et refuse toute résolution hors racine. Il ne lit pas les sockets, périphériques ou autres fichiers spéciaux.
3. L’inventaire conserve dans la base locale le chemin relatif d’origine; l’interface locale peut montrer le nom original. Noms, chemins et métadonnées sont eux-mêmes considérés comme potentiellement sensibles et ne sont jamais recopiés tels quels dans le workspace IA, les prompts, l’index, les traces ou les erreurs fournisseur.
4. Chaque entrée obtient un identifiant opaque stable et un état visible : `discovered`, `queued`, `processing`, `needs_review`, `ready`, `failed`, `excluded`. Les erreurs de permission, fichiers cachés, formats refusés, incohérences de contenu, limites atteintes et documents protégés/corrompus restent visibles avec une raison exploitable qui ne révèle pas de contenu.
5. Les archives ne sont pas extraites récursivement en v1. Toute limite (nombre de fichiers, taille fichier/totale, profondeur et temps) est fixée par configuration produit, affichée avant lancement et appliquée sans contournement; atteindre une limite marque l’inventaire incomplet et empêche de déclarer le dossier complet.

### 2. Matrice de traitement v1

L’extension seule ne détermine pas le type. Le client valide MIME/signature et structure avant de transmettre à l’extracteur. Une extension annoncée avec contenu incompatible est refusée.

| Format v1 proposé | Traitement et disponibilité |
|---|---|
| PDF | Extraction texte locale; PDF image/scanné uniquement si le backend OCR local est présent, vérifié et disponible pour la langue détectée. |
| DOCX, XLSX | Extraction locale vers projection textuelle tokenisée; viewer selon #129/#151; pas de round-trip fidèle à promettre. |
| PPTX | Projection Markdown/tokenisée tant que le viewer natif n’est pas validé selon #129/#151; pas de round-trip fidèle à promettre. |
| TXT, Markdown, CSV, JSON | Lecture locale bornée, validation d’encodage/structure, projection tokenisée. |
| Images PNG/JPEG | **Non prises en charge en v1 tant que OCR image et viewer ne passent pas leur matrice de preuves**; elles restent `excluded/unsupported`. |
| Archives, EML/MSG, HWP, formats Apple iWork et autres | Hors v1 jusqu’à contrat d’extraction, sécurité et preuve dédiés; aucun fallback en clair. |

La liste effective publiée dans une version est la liste réellement activée et prouvée sur cette version, pas la liste théorique des crates Xberg. Elle doit inclure OS, architecture, backend/modèle, langues et limites testées. Le profil Cargo Secrecy active maintenant les familles Xberg `formats`, `ocr`, `embeddings`, `chunking`, `reranker`, `sparse-embeddings` et `late-interaction`, avec `bundle-tessdata-eng`. Cela ne prouve pas qu’un binaire est livré ni que chaque format/backend fonctionne. L’app configure Tesseract `fra`+`eng`; ces données doivent être disponibles au runtime. Les backends OCR alternatifs et fonctions de retrieval avancées ne sont pas encore sélectionnés par le service Hacienda.

L’inventaire appelle `xberg::list_supported_formats()` et l’action explicite « Traiter tout le dossier » traite séquentiellement les entrées supportées. Chaque fichier passe par Hacienda : extraction Xberg (OCR quand requis), NER GLiNER, pseudonymisation réversible, projection token-only et indexation dense locale si le modèle est prêt. Le code en cours pour #190 ajoute un instantané d’inventaire chiffré et une restauration du lot après redémarrage; cela ne constitue pas la publication durable/atomique du workspace exigée par #191 ni le catalogue canonique par document/version prévu par #145/#154.

### 3. Extraction, pseudonymisation et revue

1. Chaque fichier est traité isolément et localement : inspection/validation → extraction (OCR compris si requis) → détection Hacienda → pseudonymisation réversible Hacienda → validation de sortie token-only → persistance locale.
2. OCR, extraction, détection et audit requis doivent tous réussir. Une erreur ou absence de backend requis donne `failed`, jamais un fichier « prêt » avec OCR omis. Les textes originaux et OCR bruts ne sont pas envoyés au modèle d’embedding ni au fournisseur.
3. Les détections à revoir passent par `needs_review`. La revue montre le clair seulement dans le viewer local autorisé. L’utilisateur peut corriger/approuver; l’approbation déclenche une nouvelle validation et crée une version. Le clair n’est pas injecté dans les conversations IA.
4. Les tokens gardent le contrat Hacienda existant, leurs identifiants de clé et leur portée document/version. Pas de format de pseudonyme propre à Secrecy. Réhydratation uniquement dans l’application locale, action explicite et auditée; la perte de la clé de récupération supprime la garantie de réversibilité.
5. L’indexation et les embeddings sont une étape séparée, facultative pour consulter les fichiers. Si RAG est activé, seuls chunks, métadonnées minimales et vecteurs issus du contenu tokenisé y entrent. Une panne d’embedding bloque la recherche RAG, pas l’accès au viewer tokenisé.

### 4. Publication atomique du dossier tokenisé

1. Secrecy crée un workspace distinct sous son répertoire géré, jamais dans le dossier source. Il n’utilise ni lien symbolique, ni hardlink, ni référence directe vers l’original.
2. Il matérialise des fichiers de projection tokenisée et des noms/chemins opaques générés par le client. Aucun titre, nom d’origine, chemin, EXIF, nom d’auteur, commentaire ou métadonnée non examinée n’est exporté par défaut. Un manifeste local privé relie alias, source, dossier, version et hash; il n’est pas dans le workspace visible par l’agent.
3. La publication **complète** est atomique : tous les fichiers inclus sont `ready`; tout fichier `needs_review` bloque. Les exclusions/échecs sont toujours visibles. Une publication partielle exige une sélection explicite et un récapitulatif des entrées exclues; elle est marquée `partial`, jamais « complète ».
4. Aucun coffre, clé, map de réhydratation, référence viewer ni source n’est accessible au processus Claude/Codex. L’instantané de reprise du lot est chiffré dans le coffre local; il ne remplace ni le catalogue document/version de #145/#154, ni une publication atomique de workspace.
5. Le workspace publié est une version immuable. Une modification IA est un candidat séparé tokenisé, associé explicitement à dossier/version/conversation (#134), contrôlé par Hacienda, puis accepté par l’utilisateur comme nouvelle version. Aucun writeback vers la source. Les formats sans round-trip fidèle restent lecture seule ou export texte clairement identifié (#129/#151).

### 5. Ouverture dans Claude et Codex

Le client propose **Ouvrir le workspace** et affiche son chemin local, le nom/version du dossier et l’état de protection. Les clients desktop officiels peuvent ne pas exposer d’API publique de création de projet/session : dans ce cas, Tauri révèle le dossier et guide l’utilisateur pour le sélectionner dans l’UI officielle. Ne pas automatiser l’interface, modifier les bases internes de ces applications, ou présumer que l’ouverture configure le proxy.

| Surface | Contrat et statut |
|---|---|
| Claude Code CLI local | Cible de validation. La CLI documente `ANTHROPIC_BASE_URL`; l’utilisateur garde son authentification. Lancer avec le workspace comme répertoire courant et une configuration de gateway explicite. Prouver flux, authentification et sorties auxiliaires avant d’afficher protégé. |
| Claude Code Desktop, session locale | Cible conditionnelle. Le compte Claude impose l’endpoint Anthropic et ignore la variable utilisateur; une configuration d’inférence tierce est nécessaire et doit être prouvée sur versions supportées. Vérification commerciale/juridique avant distribution. |
| Claude Chat et Cowork | Hors profil strict v1. L’accès à des fichiers locaux par Desktop ne prouve pas le routage via Hacienda; certaines tâches peuvent être exécutées dans le cloud. |
| Codex CLI/Desktop, projet local | Cible de validation via provider personnalisé `base_url` avec `wire_api = "responses"`. Hacienda possède déjà `POST /v1/responses` et `/v1/models`; le raccordement/configuration du client officiel et la preuve de bout en bout restent à faire. Le provider personnalisé est distinct de la connexion ChatGPT standard. |
| ChatGPT Chat/Work, Codex Cloud | Hors profil strict v1. Ne pas assimiler Work/Chat/Codex Cloud au projet Codex local ni promettre que toutes les données/tous les flux sont confinés au gateway. |

Pour Claude Code intégré à un produit, la revue Anthropic des conditions commerciales est un jalon de lancement (#192). L’application ne collecte ni ne stocke les identifiants Claude/OpenAI de l’utilisateur.

### 6. Route réseau, sessions et RAG

- La configuration de provider dirige les appels de modèle compatibles vers Hacienda; elle ne garantit pas à elle seule l’absence de trafic direct pour authentification, mises à jour, plugins, navigateur, outils, télémétrie ou téléchargements.
- Le mode strict refuse la session si la route n’est pas configurée, si Hacienda est indisponible, ou si une destination/canal ne peut pas être contrôlé. Aucun fallback fournisseur direct.
- Association dossier–conversation–version explicite, durable et révocable (#134). L’identité du processus ne suffit pas à inférer le dossier. Toute nouvelle version invalide les contextes RAG précédents jusqu’à réindexation/validation (#135).
- RAG seulement dans le proxy Hacienda, appliquant tenant/dossier/version/ACL avant retrieval et n’insérant que des extraits tokenisés avec citations opaques. MCP n’est pas nécessaire à l’accès dossier, au workspace ou au RAG.
- Le confinement réseau/fichier du poste est distinct du proxy. Le mode VM de #187 est une option stricte supplémentaire; son existence ou sa spec ne constitue pas une preuve d’egress sur macOS/Windows.

## Critères de recette de livraison

La spécification est complète; ces critères conditionnent la déclaration de fonctionnalité livrée/protégée :

- [ ] Inventaire macOS et Windows : dossier profond, liens, junctions, fichiers cachés, erreurs d’accès, limites, annulation, reprise et changements pendant le scan.
- [ ] Corpus synthétique pour chaque format annoncé, PDF texte/scanné, plusieurs langues OCR annoncées, PDF mixte, fichiers malformés/chiffrés et extensions trompeuses.
- [ ] Vérification de non-fuite par noms/chemins/titres/metadata, logs, caches, workspace, index, embeddings, prompts, erreurs et sorties fournisseur.
- [ ] Coffre, map et versions survivent au redémarrage; rotation/récupération testée; tokens inconnus/clé perdue échouent sans révélation implicite.
- [ ] Publication complète/partielle atomique et états cohérents après crash; fichiers originaux inchangés.
- [ ] Matrice par version OS × application × canal × authentification × provider : sélection workspace, streaming/SSE, outils, pièces jointes, retries, compaction, proxy indisponible et trafic secondaire.
- [ ] Observation réseau indépendante et contrôles OS prouvent le profil strict; test négatif confirme blocage direct, panne et configuration client modifiée.
- [ ] Revue juridique Anthropic enregistrée avant toute offre Claude Code intégrée/distribuée.

## État code vérifié le 2026-11-28, puis évolution proposée le 2026-12-01

- `pick-local-dossier` inventorie récursivement (20 000 entrées, profondeur 128), sans suivre liens symboliques/fichiers spéciaux. Les formats viennent du registre Xberg. Le traitement par lot est séquentiel et explicite; le renderer affiche les résultats.
- `ingest_path` valide le MIME depuis le nom et le contenu, puis appelle Hacienda. Avant projection, il exige exactement un résultat Xberg et aucune erreur d’extraction non fatale; le document est rejeté sinon. Un test couvre résultat absent, multiple et partiel. Le runtime configure Tesseract `fra`+`eng`; NER/pseudonymisation précèdent la projection token-only et l’indexation par le modèle local. Le bouton de lot initialise le modèle avant le parcours.
- Le profil Tauri active extraction/formats/OCR et plusieurs familles embeddings/retrieval Xberg. Il exclut API/MCP/LLM réseau. Le runtime choisit Tesseract et le preset d’embedding Hacienda; une feature compilée ne signifie pas qu’un backend alternatif est utilisé.
- La branche de travail de #190 ajoute la persistance chiffrée d’un seul inventaire actif dans le coffre SQLite, la restauration au lancement, la réconciliation au rescan (références conservées par chemin relatif) et le marquage des traitements interrompus comme résultats incertains non relançables. Si le résultat d’une ingestion est incertain, vérifiez d’abord les documents enregistrés; cette version ne peut pas être relancée. Modifiez le fichier puis rescanez pour que sa nouvelle version soit traitée. Les racines et chemins relatifs doivent être UTF-8; le scanner rejette explicitement les racines qui ne le sont pas et exclut les chemins relatifs non UTF-8. Avant d’accepter l’inventaire, le scanner réserve jusqu’à 16 octets par fichier encore traitable afin que chaque transition terminale puisse être sauvegardée; les dossiers trop proches de la limite chiffrée de 8 Mio doivent être réduits puis rescannés. Les transitions de statut réécrivent l’instantané borné complet deux fois par fichier; les très gros lots peuvent être lents et nécessiteraient un journal chiffré par entrée si les mesures le justifient. C’est une reprise d’interface/lot, pas une preuve anti-rollback ni une persistance canonique de chaque document, version, audit ou index. Les fichiers pris en charge sont identifiés par taille, date de modification et empreinte BLAKE3; un snapshot historique sans empreinte est migré en comparant ses métadonnées une fois, puis le nouvel état chiffré conserve l’empreinte du contenu. Les anciennes entrées marquées prêtes ou à relire deviennent temporairement « résultat incertain » pendant cette migration, car leur contenu exact ne peut pas être prouvé; vérifiez les documents enregistrés avant de modifier et rescanner un fichier. La PR reste à valider par CI et sur macOS/Windows natifs.
- Le renderer expose la progression par fichier et permet d’arrêter le lot entre deux fichiers; le traitement déjà lancé termine avant l’arrêt. Une ingestion est bornée à 30 minutes; si elle dépasse ce délai ou si l’écriture d’état dépasse son délai, le lot s’arrête et aucune nouvelle opération du coffre n’est lancée dans cette session. Redémarrez le client pour réconcilier le coffre, puis vérifiez Documents enregistrés avant toute reprise; les fichiers non lancés conservent leur état. Si l’expiration survient avant le lancement, l’entrée reste à traiter; après le commit d’une ingestion, son résultat est incertain et n’est pas relançable automatiquement. Après un arrêt brutal en cours de fichier, la restauration marque aussi son résultat incertain et conserve les fichiers suivants dans leur état non traité.
- La publication complète et immuable du dossier de travail n’est pas implémentée. #195 ajoute une copie tokenisée partielle d’une projection sauvegardée, publiée par renommage atomique et sélectionnée manuellement; cela ne rend pas le dossier entier disponible dans Claude/Codex, n’isole pas le processus client et ne prouve pas le contrôle de l’egress.
- Le build release Tauri Linux x86_64 et le paquet Debian amd64 (143 MiB) ont été reconstruits le 2026-11-28 avec les dépendances extraites dans un préfixe utilisateur; les paquets système n’ont pas été modifiés. Le binaire du paquet correspond octet pour octet à celui compilé et `ldd -r` ne signale aucune dépendance manquante avec ce préfixe. Les API Xberg `extract` et OCR Tesseract `fra`+`eng` extraient correctement une image PNG synthétique et un PDF image-only synthétique (1 résultat, 0 erreur chacun). Le 2026-11-28, un essai du vrai `LocalFullDocumentService` sur un PDF image-only synthétique a réussi : OCR, NER, pseudonymisation (`[EMAIL:local:…]`), embeddings locaux, indexation LanceDB et recherche; la réponse ne contient pas l’adresse originale. Le modèle GLiNER provenait du cache local et ONNX Runtime du paquet Linux. Ce test ponctuel utilisait une clé de test éphémère; aucun corpus client n’a été utilisé. Un garde-fou exige maintenant un résultat unique sans erreur Xberg; son test unitaire passe. Lots multi-fichiers et corpus réel restent à vérifier. L’interface Tauri a été ouverte sous Xvfb avec `proot` et les bibliothèques WebKit du préfixe utilisateur; `ldd -r` passe avec ce préfixe. Le clic sur « Choisir un dossier » a affiché l’erreur générique d’inventaire : aucune sélection n’a été confirmée, le picker n’est donc pas validé. `sudo -n apt-get update` échoue faute de mot de passe sudo; aucune dépendance système n’a été installée et le faux root ne vaut pas installation Debian réelle. Les `cargo check` croisés macOS Intel/Windows MSVC n’aboutissent pas sans compilateur/SDK natif (`cc` Linux ne comprend pas `-arch`; Windows requiert `lib.exe`). macOS/Windows restent donc à valider sur runners natifs.
- Le lien document/original est en mémoire. Le renderer reçoit des références viewer/original; cette projection ne doit pas être copiée directement dans un workspace IA.
- La sauvegarde Tiptap aplatit le texte et n’établit pas un round-trip PDF/Office fidèle.
- Le handler Codex Responses existe dans `hacienda-api/src/handlers/codex_responses.rs`, la route `/v1/responses` est enregistrée et a des tests de gateway. Cela ne prouve pas que Codex officiel est configuré dessus ni l’egress complet.

## Mise à jour du 2026-12-01 (code ajouté, CI en attente)

- Une commande produit une copie **toujours partielle** de la projection éditoriale explicitement sélectionnée, uniquement si la version active est `saved`/`approved`. Le fichier reçoit un alias UUID et le répertoire est publié par renommage atomique. Aucun nom source, métadonnée ni référence coffre/viewer n’est exporté; le chemin est montré pour sélection manuelle. Les autres versions actives sont comptées comme exclues.
- La copie active est suivie dans l’état natif pendant la durée du processus : après rechargement du webview, l’interface récupère son chemin et son identifiant pour permettre révocation et éviter une seconde publication. Le prochain démarrage nettoie les snapshots précédents; cette tranche ne fournit pas de manifeste durable. L’enregistrement d’une nouvelle version tente de révoquer la copie affichée pour l’ancienne version. Cette copie n’isole pas le processus Claude/Codex, ne prouve pas l’egress et les clients ne sont pas déclarés intégrés/protégés. L’export complet, le manifeste privé chiffré, la liaison durable conversation–dossier–version et la preuve OS/client/canal restent à faire. La révocation n’efface pas une copie déjà lue ou dupliquée par le client.

## Découpage des réalisations

- [#189 OCR local](https://github.com/jamon8888/hacienda-engine/issues/189)
- [#190 inventaire et traitement de dossier](https://github.com/jamon8888/hacienda-engine/issues/190)
- [#191 workspace tokenisé et raccordement clients](https://github.com/jamon8888/hacienda-engine/issues/191)
- [#192 revue commerciale/juridique Claude Code](https://github.com/jamon8888/hacienda-engine/issues/192)
- Dépendances transversales : coffre #145, clés #154, viewers #151, proxy/egress #143/#155, preuve des applications #133, édition/version #129, association conversation/RAG #134/#135.

## Sources externes (documentation éditeur consultée le 2026-11-27)

- [Claude Code Desktop](https://code.claude.com/docs/en/desktop) et [variables d’environnement](https://code.claude.com/docs/en/env-vars).
- [Claude Code legal and compliance](https://code.claude.com/docs/en/legal-and-compliance).
- [OpenAI ChatGPT Work and Codex](https://help.openai.com/en/articles/20001275-chatgpt-work-and-codex).
- [Codex advanced configuration](https://learn.chatgpt.com/docs/config-file/config-advanced) et [configuration de gateway](https://learn.chatgpt.com/docs/enterprise/connect-to-a-gateway).
