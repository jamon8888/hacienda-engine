# Contrat de l’audit local (T5 / #156)

## Contrat livré par le schéma actuel

`AuditEntry` est un enregistrement de détection/rédaction **par span**, pas un événement de dossier. Il persiste l’identifiant d’entrée, l’heure de création, la catégorie, l’action, le digest BLAKE3 du span, sa longueur, la confiance, la source du détecteur, les versions pipeline/configuration, et éventuellement le principal, le vertical et le modèle. `FileAuditStore` écrit ces entrées en JSONL par tenant et nœud; le défaut `EveryBatch` appelle `sync_data()` après chaque batch. Postgres implémente le même trait mais n’est pas équivalent sur tous les champs : `vertical` et `model` ne sont pas persistés actuellement.

La représentation ne contient pas de champ pour chemin source, texte clair, token ou justification libre. Les champs `category`, `action`, `principal`, provenance et configuration sont des chaînes et doivent donc être fournis par des appelants de confiance sans y copier du contenu de document. Le `span_hash` est un BLAKE3 non salé du texte : il n’expose pas le texte directement, mais peut confirmer une valeur candidate et permettre une recherche par dictionnaire pour des valeurs prévisibles. Ce digest n’est pas une référence sûre ou une preuve d’identité du document/token.

## Ce que `verify()` établit

Les entrées forment une chaîne BLAKE3 non signée. Le hash d’entrée couvre le hash précédent, la séquence, `id`, `category`, `action`, `span_hash`, `config_hash`, `principal`, `vertical` et `model` (ces deux derniers lorsqu’ils existent). Le chaînage et les seals de segment détectent une modification ou une suppression interne tant que le vérificateur dispose de la chaîne/seal attendue.

Il ne s’agit pas d’une signature ni d’un MAC : un acteur pouvant réécrire le stockage peut recalculer les hashes et seals. Sans ancre de tip conservée indépendamment, la suppression de fin/troncature n’est pas détectable. `timestamp`, `span_length`, `confidence`, `source` et `pipeline_version` sont sérialisés mais **exclus du hash d’entrée**; leur altération ne fait pas échouer la vérification actuelle. Le timestamp sert à l’ordre de lecture Postgres mais n’est pas une horloge attestée.

## Limite pour les opérations de dossier

Le code actuel ne persiste donc pas le contrat décidé dans #125 et #122 d’un événement de dossier attribué avec motif, document, référence de token et capacité. Il n’existe pas de preuve d’ouverture, d’import, d’édition, de publication, d’export ou de révélation au niveau dossier par ce schéma seul; `principal` et `Reveal` sur une entrée span ne suffisent pas à l’affirmer. T5 reste une décision de sécurité et un état des lieux, pas une preuve opposable ni une conformité juridique. Aucun champ métier supplémentaire n’est ajouté ici tant que leur identité, leur source et leur version de hash ne sont pas définies avec migration rétrocompatible.

L’ancre indépendante, la signature/MAC, la couverture hashée du timestamp et des attributs restants, les événements de cycle de vie dossier, l’identifiant opaque stable du dossier, le motif contrôlé, et la parité File/Postgres restent des travaux nécessaires avant toute revendication plus forte. Les tests avec valeurs synthétiques vérifient la chaîne et caractérisent les champs non couverts; ils ne simulent ni réécriture coordonnée, ni panne matérielle, ni adversaire disposant du stockage.
