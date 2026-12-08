# Wayfinder #189 — OCR local `fra+eng`

Statut : **le mécanisme d’empaquetage `eng+fra` est implémenté; le paquet Debian debug et une vraie extraction PNG hors réseau passent localement.** Un corpus OCR synthétique couvre maintenant les formats et langues annoncés; sa validation native et depuis les ressources des installateurs reste à obtenir. Le client pointe Xberg vers le dossier embarqué au démarrage et échoue explicitement si une langue manque. Les bundles macOS/Windows et l’ingestion complète de dossier restent à valider avant de clore l’issue.

## Implémentation

- `apps/hacienda-secrecy-client/scripts/prepare_tessdata.py` télécharge les fichiers depuis `tesseract-ocr/tessdata_fast`, révision immuable `87416418657359cb625c412a48b6e1d6d41c29bd`, et vérifie leur taille et SHA-256 avant publication atomique dans `src-tauri/resources/tessdata/`.
- Empreintes attendues : `eng.traineddata` (4 113 088 octets, `7d4322bd2a7749724879683fc3912cb542f19906c83bcc1a52132556427170b2`) et `fra.traineddata` (1 130 365 octets, `ced037562e8c80c13122dece28dd477d399af80911a28791a66a63ac1e3445ca`). Un `NOTICE.txt` indique la source et la licence Apache-2.0.
- `prepare:tessdata` utilise le même wrapper Python multiplateforme que la préparation ONNX. `tauri:dev`, `tauri:build` et la CI desktop exécutent cette préparation avant Tauri.
- `tauri.conf.json` inclut les ressources tessdata dans les paquets. Au setup, Rust résout `resource_dir/resources/tessdata`, valide la présence de `eng` et `fra`, puis définit `TESSDATA_PREFIX`. Le résolveur Xberg consulte cette variable avant son cache/téléchargement. Les données sont fournies comme ressources sur disque, pas dupliquées dans le binaire.
- La liste `bundle.resources` utilise le glob `resources/tessdata/**/*`; la [documentation Tauri sur les ressources](https://github.com/tauri-apps/tauri-docs/blob/v2/src/content/docs/develop/resources.mdx) indique que les globs conservent la structure relative sous `$RESOURCE`. Cela justifie le chemin attendu dans le bundle, mais l’extraction et le lancement des installateurs macOS/Windows restent à valider.
- Le moteur Tesseract reste statiquement lié par les features déjà activées. Aucun changement amont Xberg ni crate supplémentaire n’est requis.
- Le contrôle de frontière de données confirme que `HaciendaFacade::process` remplace les PII du contenu extrait avant de le retourner lorsque le PII est activé; `ingest_path` exige ce mode puis construit la projection depuis ce résultat. Le backend RAG et l’éditeur reçoivent donc le texte pseudonymisé/tokenisé, tandis que l’original est passé séparément au coffre local. Aucun appel de logging/tracing n’est présent dans `ingest_path`; l’audit des logs des dépendances et de l’exécution installée reste à faire.

## Corpus OCR synthétique

- `apps/hacienda-secrecy-client/scripts/generate_ocr_fixtures.py` génère cinq fichiers du corpus (`ocr-fra.png`, `ocr-eng.png`, `ocr-scanned.pdf`, `ocr-native.pdf`, `ocr-mixed.pdf`) dans `apps/hacienda-secrecy-client/src-tauri/tests/fixtures/`. Les fichiers sont commités en binaire parce que les runners natifs n’ont pas Pillow; le script documente la source de chaque fixture et ne contient que du texte synthétique.
- `ocr-fra-eng.png` n’est **pas** généré par ce script: c’est une image bilingue de 1500×300 portant le texte `Bonjour Hacienda 2457`, ajoutée séparément au corpus. Pour la régénérer, rendre ce texte en noir sur fond blanc avec une police TrueType grasse et Pillow, puis committer le PNG obtenu dans le même dossier (le test attend `bonjour` et `hacienda`; une image équivalente suffit, sans correspondance octet pour octet). Depuis la racine du dépôt, par exemple:

```sh
python3 - <<'PY'
from PIL import Image, ImageDraw, ImageFont

font = ImageFont.truetype("/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf", 88)
image = Image.new("RGB", (1500, 300), "white")
ImageDraw.Draw(image).text((45, 80), "Bonjour Hacienda 2457", font=font, fill="black")
image.save("apps/hacienda-secrecy-client/src-tauri/tests/fixtures/ocr-fra-eng.png", optimize=True)
PY
```

Adapter le chemin de la police si elle n’est pas installée (Le de Vues: DejaVu Sans Bold, Liberation Sans Bold).
- Le corpus couvre les formats annoncés par le ticket: image française (`ocr-fra.png`), image anglaise (`ocr-eng.png`), image français+anglais (`ocr-fra-eng.png`), PDF avec couche texte (`ocr-native.pdf`), PDF scanné image-only (`ocr-scanned.pdf`) et PDF mixte (`ocr-mixed.pdf`, page texte + page image).
- Chaque cas est lu avec les langues annoncées: `fra` seul, `eng` seul, puis `fra+eng`. Le test exige un résultat unique, aucune erreur d’extraction, aucune page OCR non récupérée et la présence des mots attendus dans le texte extrait. Le texte OCR brut ne figure dans aucun message d’assertion: le client ne doit pas copier le texte extrait dans les logs.
- Le test enfant tourne dans un processus séparé, avec `TESSDATA_PREFIX` pointant sur les packs embarqués, un cache Xberg isolé et des points de terminaison proxy injoignables (`127.0.0.1:9`) : le test ne désactive pas le réseau au niveau du système, il rend les téléchargements impossibles. Le test parent vérifie qu'aucun pack de langue n'a été matérialisé dans le cache.
- `HACIENDA_OCR_TESSDATA_DIR` permet de rejouer le même corpus contre un autre dossier de packs. La CI desktop l'utilise pour rejouer le corpus contre les ressources réellement livrées par le bundle.

## Vérifications effectuées

- `npm run prepare:tessdata` a téléchargé les deux fichiers et validé les empreintes attendues.
- Le test Rust du garde a passé; suite client complète après ajout du smoke OCR : **86 réussis, 1 ignoré**; `cargo check` du binaire et `cargo fmt --check` passent.
- Le paquet Debian debug local a été construit avec `npm run tauri:build -- --debug --bundles deb`. `dpkg-deb -c` confirme que `eng.traineddata`, `fra.traineddata` et `NOTICE.txt` sont à `usr/lib/Hacienda Secrecy Client/resources/tessdata/`, soit le chemin résolu par `resource_dir/resources/tessdata`.
- Un test Xberg extrait une image PNG synthétique (`Bonjour Hacienda 2457`) avec `TESSDATA_PREFIX` sur les modèles staged, un cache Xberg temporaire vide et des points de terminaison proxy injoignables (`127.0.0.1:9`). L’extraction réussit et aucun dossier de modèles n’est matérialisé dans le cache, preuve locale que la voie utilise les packs embarqués sans téléchargement.
- Le premier essai de bundle sans le sysroot GTK/GLib a échoué à `pkg-config`; le second, avec le préfixe de dépendances configuré, a réussi.
- À exécuter après tout changement :

```sh
cd apps/hacienda-secrecy-client
npm run prepare:tessdata
cd src-tauri
cargo test --locked --bin hacienda-secrecy-client bundled_tessdata_requires_both_configured_languages
cargo test --locked --bin hacienda-secrecy-client bundled_tessdata_ocr_corpus_reads_without_runtime_download
cargo test --locked --bin hacienda-secrecy-client rejects_unrecovered_ocr_page_failures
cargo check --locked --bin hacienda-secrecy-client
npm run tauri:build -- --debug --bundles deb
```

Le contenu généré de `src-tauri/resources/tessdata/` est ignoré par Git; il est récupéré et validé par chaque build. Le paquet ajoute environ 5,2 MB de modèles OCR.

## CI desktop

- La CI desktop exécute la suite du binaire `hacienda-secrecy-client` sur les runners natifs `macos-arm64` et `windows-x86_64`. Cette suite inclut le corpus OCR ci-dessus, lu depuis les packs staged.
- Deux étapes supplémentaires vérifient le layout livré et rejouent le corpus contre lui: sur macOS, le dossier `resources/tessdata` dans `Hacienda Secrecy Client.app/Contents/Resources`; sur Windows, l'application installée par le MSI (`C:\Program Files\Hacienda Secrecy Client\resources\tessdata`). Dans les deux cas le corpus est relu avec `HACIENDA_OCR_TESSDATA_DIR` pointant sur ces ressources.
- Les cibles `macos-universal` et `windows-arm64` sont cross-compilées: elles prouvent l'empaquetage, pas l'exécution du binaire. Le run du head fusionné de [PR #194](https://github.com/jamon8888/hacienda-engine/pull/194) a échoué sur Windows x86_64 (`zlibstatic.lib` absent), Windows ARM64 (configuration du compilateur CMake) et la tranche x86_64 de macOS universal (symboles SIMD Tesseract non résolus). Ces résultats sont historiques: le dernier run desktop disponible, sur le head non fusionné `12bd0af` de [PR #196](https://github.com/jamon8888/hacienda-engine/pull/196), a réussi les quatre jobs de build le 2026-12-04. Il ne valide ni ce corpus ni l'exécution des paquets installés.
- À la date de cet audit (2026-12-05), le dernier run `CI - Build All` sur `main` (`0bebb33`) a sauté le job desktop; aucun run desktop courant de `main` ne permet donc d'attribuer ces anciennes erreurs à `main`. Le run natif qui ajoute ce corpus est en attente dans [PR #211](https://github.com/jamon8888/hacienda-engine/pull/211).

## Reste à valider pour #189

L’issue [#189](https://github.com/jamon8888/hacienda-engine/issues/189) reste ouverte. Le smoke test local ne prouve pas encore l’acceptation multiplateforme et dossier complet. Il reste à :

1. exécuter les tests OCR synthétiques sur les runners natifs macOS et Windows (PDF texte, PDF scanné, image et PDF mixte, français et anglais), avec réseau désactivé et cache Xberg vide, puis rejouer le corpus contre les ressources installées;
2. confirmer sur l'application installée que `resource_dir/resources/tessdata` correspond au layout produit par chaque cible Tauri et que l’extraction réussit depuis ce dossier;
3. vérifier en CI l’état visible par fichier (`En cours`, `Échec`) lors d’une indisponibilité modèle/backend/lecture OCR; les erreurs de traitement sont présentées sous un motif générique et ne propagent pas le message backend dans le renderer;
4. compléter l’audit de fuite en exécution pour les logs, viewer tokenisé et payloads fournisseurs. La revue du code confirme que le renderer reçoit la projection tokenisée et que l’interface n’affiche pas le message d’erreur brut; cela ne remplace pas une vérification runtime.

Le traitement de dossier met à jour le statut de chaque fichier pendant le lot et conserve un motif générique d’échec. Aucun test n’a été exécuté localement pour ces changements; la CI doit les valider. Le test OCR hors ligne est prouvé localement sur Linux; aucun build ni résultat OCR macOS/Windows n’est revendiqué. Les critères de sécurité et de parcours utilisateur du ticket demeurent à démontrer.
