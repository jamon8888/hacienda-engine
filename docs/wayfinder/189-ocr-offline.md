# Wayfinder #189 — OCR local `fra+eng`

Statut : **le mécanisme d’empaquetage `eng+fra` est implémenté; le paquet Debian debug et une vraie extraction PNG hors réseau passent localement.** Le client pointe Xberg vers le dossier embarqué au démarrage et échoue explicitement si une langue manque. Les bundles macOS/Windows et l’ingestion complète de dossier restent à valider avant de clore l’issue.

## Implémentation

- `apps/hacienda-secrecy-client/scripts/prepare_tessdata.py` télécharge les fichiers depuis `tesseract-ocr/tessdata_fast`, révision immuable `87416418657359cb625c412a48b6e1d6d41c29bd`, et vérifie leur taille et SHA-256 avant publication atomique dans `src-tauri/resources/tessdata/`.
- Empreintes attendues : `eng.traineddata` (4 113 088 octets, `7d4322bd2a7749724879683fc3912cb542f19906c83bcc1a52132556427170b2`) et `fra.traineddata` (1 130 365 octets, `ced037562e8c80c13122dece28dd477d399af80911a28791a66a63ac1e3445ca`). Un `NOTICE.txt` indique la source et la licence Apache-2.0.
- `prepare:tessdata` utilise le même wrapper Python multiplateforme que la préparation ONNX. `tauri:dev`, `tauri:build` et la CI desktop exécutent cette préparation avant Tauri.
- `tauri.conf.json` inclut les ressources tessdata dans les paquets. Au setup, Rust résout `resource_dir/resources/tessdata`, valide la présence de `eng` et `fra`, puis définit `TESSDATA_PREFIX`. Le résolveur Xberg consulte cette variable avant son cache/téléchargement. Les données sont fournies comme ressources sur disque, pas dupliquées dans le binaire.
- La liste `bundle.resources` utilise le glob `resources/tessdata/**/*`; la [documentation Tauri sur les ressources](https://github.com/tauri-apps/tauri-docs/blob/v2/src/content/docs/develop/resources.mdx) indique que les globs conservent la structure relative sous `$RESOURCE`. Cela justifie le chemin attendu dans le bundle, mais l’extraction et le lancement des installateurs macOS/Windows restent à valider.
- Le moteur Tesseract reste statiquement lié par les features déjà activées. Aucun changement amont Xberg ni crate supplémentaire n’est requis.
- Le contrôle de frontière de données confirme que `HaciendaFacade::process` remplace les PII du contenu extrait avant de le retourner lorsque le PII est activé; `ingest_path` exige ce mode puis construit la projection depuis ce résultat. Le backend RAG et l’éditeur reçoivent donc le texte pseudonymisé/tokenisé, tandis que l’original est passé séparément au coffre local. Aucun appel de logging/tracing n’est présent dans `ingest_path`; l’audit des logs des dépendances et de l’exécution installée reste à faire.

## Vérifications effectuées

- `npm run prepare:tessdata` a téléchargé les deux fichiers et validé les empreintes attendues.
- Le test Rust du garde a passé; suite client complète après ajout du smoke OCR : **86 réussis, 1 ignoré**; `cargo check` du binaire et `cargo fmt --check` passent.
- Le paquet Debian debug local a été construit avec `npm run tauri:build -- --debug --bundles deb`. `dpkg-deb -c` confirme que `eng.traineddata`, `fra.traineddata` et `NOTICE.txt` sont à `usr/lib/Hacienda Secrecy Client/resources/tessdata/`, soit le chemin résolu par `resource_dir/resources/tessdata`.
- Un test Xberg extrait une image PNG synthétique (`Bonjour Hacienda 2457`) avec `TESSDATA_PREFIX` sur les modèles staged, un proxy local fermé et un cache Xberg temporaire vide. L’extraction réussit et aucun dossier de modèles n’est matérialisé dans le cache, preuve locale que la voie utilise les packs embarqués sans téléchargement.
- Le premier essai de bundle sans le sysroot GTK/GLib a échoué à `pkg-config`; le second, avec le préfixe de dépendances configuré, a réussi.
- À exécuter après tout changement :

```sh
cd apps/hacienda-secrecy-client
npm run prepare:tessdata
cd src-tauri
cargo test --locked --bin hacienda-secrecy-client bundled_tessdata_requires_both_configured_languages
cargo test --locked --bin hacienda-secrecy-client bundled_fra_eng_tessdata_ocr_works_without_runtime_download
cargo check --locked --bin hacienda-secrecy-client
npm run tauri:build -- --debug --bundles deb
```

Le contenu généré de `src-tauri/resources/tessdata/` est ignoré par Git; il est récupéré et validé par chaque build. Le paquet ajoute environ 5,2 MB de modèles OCR.

## Reste à valider pour #189

L’issue [#189](https://github.com/jamon8888/hacienda-engine/issues/189) reste ouverte. Le smoke test local ne prouve pas encore l’acceptation multiplateforme et dossier complet. Il reste à :

1. exécuter des tests OCR synthétiques sur les bundles installés macOS et Windows (PDF texte, PDF scanné, image et PDF mixte, français et anglais), avec réseau désactivé et cache Xberg vide;
2. confirmer sur ces installateurs que `resource_dir/resources/tessdata` correspond au layout produit par chaque cible Tauri et que l’extraction réussit depuis ce dossier;
3. vérifier en CI l’état visible par fichier (`En cours`, `Échec`) lors d’une indisponibilité modèle/backend/lecture OCR; les erreurs de traitement sont présentées sous un motif générique et ne propagent pas le message backend dans le renderer;
4. compléter l’audit de fuite en exécution pour les logs, viewer tokenisé et payloads fournisseurs. La revue du code confirme que le renderer reçoit la projection tokenisée et que l’interface n’affiche pas le message d’erreur brut; cela ne remplace pas une vérification runtime.

Le traitement de dossier met à jour le statut de chaque fichier pendant le lot et conserve un motif générique d’échec. Aucun nouveau test n’a été exécuté localement pour ces changements; la CI doit les valider. Le test OCR hors ligne est prouvé localement sur Linux; aucun build ou résultat OCR macOS/Windows n’est revendiqué. Les critères de sécurité et de parcours utilisateur du ticket demeurent à démontrer.
