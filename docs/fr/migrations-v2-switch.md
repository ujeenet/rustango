# Passer du moteur v1 au v2

Le moteur v2 est le moteur recommandé ; voir [Pourquoi le moteur v2](migrations-v2.md#pourquoi-le-moteur-v2). Le moteur v1
(`manage migrate`, `makemigrations`) est gelé à 1.0 : corrections de bugs seulement, pas de nouvelles fonctions. Un projet
bascule une seule fois, avec `manage dbmigrate adopt`.

## Avant de commencer

- **Backend.** Le moteur v2 fonctionne sur PostgreSQL, SQLite et MySQL 8.0.16+. Un serveur MariaDB est refusé par chaque
  verbe, `adopt` compris, avant d'écrire quoi que ce soit. Un projet MariaDB reste sur le moteur v1.
- **Chaque base au head v1.** Lancez `manage migrate` avec la dernière version du moteur v1 que vous avez utilisée (avec
  tenancy, aussi `migrate-registry` et `migrate-tenants`). Cela ne change rien sur une base déjà à ce head. Cela répare aussi
  les FK du framework que les versions avant 0.61.4 ont créées sans `ON DELETE CASCADE` ; cela ne compte que pour une base
  dont la chaîne système a commencé avant 0.61.4.
- **Une seule feuille par app.** `adopt` refuse une app qui a deux migrations feuilles. Fusionnez-les d'abord.
- **Commitez votre travail.** `adopt` supprime les fichiers v1 ; git les garde.

Une base dont les fichiers du projet ou les tables du framework sont en retard sur le head est refusée avant que quoi que ce
soit ne soit écrit. Migrez-la avec `manage migrate` depuis le commit avant `adopt`, puis appliquez à nouveau.

## Étapes

1. Lancez `manage dbmigrate adopt` une fois et commitez le résultat. Il écrit un checkpoint par dossier d'app et par cible,
   à partir du dernier snapshot v1, et y supprime les fichiers v1.
2. Lisez ce qu'il liste. Les opérations de données et callbacks du moteur v1 sont abandonnés : ils ne s'exécutent pas sur
   une installation neuve après le changement. Déplacez ceux dont vous avez encore besoin dans une
   [étape de données Rust](migrations-v2-data-steps.md).
3. Lancez `manage dbmigrate check`, puis `manage dbmigrate apply` sur chaque base.
4. Déployez. En CI, lancez `manage dbmigrate check --offline` et `manage dbmigrate make --check`.

Si une base diffère du checkpoint, `apply` refuse. Corrigez la différence, ou enregistrez quand même le checkpoint avec
`apply --accept-drift <raison>`. `check --drift` montre d'abord la différence.

## Avec tenancy

Lancez `apply` une fois : il couvre le registre et chaque tenant, comme toute exécution de flotte (voir
[Avec tenancy](migrations-v2.md#avec-tenancy)). Les verbes du moteur v1 (`migrate`, `migrate-tenants`,
`migrate-registry`, `downgrade`) refusent ensuite le projet et nomment le verbe `dbmigrate`. Un tenant en retard sur le
head v1 est refusé avant toute écriture, comme ci-dessus.

Après une mise à niveau vers 0.95.0, l'exécution applique aussi l'étape système `rustango_tenancy_role_managed`. Marquez
ensuite chaque rôle que vos seeds et vos correspondances de rôles SSO nomment avec `manage adopt-role <tenant> <name>`. Voir
[Étapes système](migrations-v2.md#étapes-système).

## Limites

- Le changement est à sens unique. Un rollback v2 s'arrête au checkpoint adopt.
- Le dossier `system/migrations` et la table de ledger v1 restent tels quels. Le moteur v2 ne les lit pas.
- Mélanger les deux moteurs dans un projet est refusé.
- Les noms et valeurs par défaut du checkpoint sont écrits comme le moteur v1 les a rendus sur le backend connecté. Pour
  les autres backends, vérifiez-les avec `manage dbmigrate check --backends pg,mysql,sqlite`.

## Kubernetes

Remplacez l'ancienne étape de migration par `manage dbmigrate apply` et réglez `[migrate] boot = "wait"`. Voir
[Déployer sur Kubernetes](deploying-kubernetes.md).
