# Migrations et le moteur de migration

> **Moteur v1.** Cette page couvre le moteur de migrations v1, qu'utilisent les projets MariaDB et les projets
> pas encore basculés. Un projet créé par `cargo rustango new` démarre sur le [moteur v2](migrations-v2.md) (`manage dbmigrate`).

> **Passer au moteur v2 ?** Voir [Passer du moteur v1 au v2](migrations-v2-switch.md).

> **Gelé pour 1.x.** Le moteur v1 ne reçoit plus que des corrections de bugs. Les nouvelles fonctions arrivent dans le
> [moteur v2](migrations-v2.md). Les projets MariaDB restent sur le moteur v1, car le moteur v2 ne prend pas en charge MariaDB.

**Rustango** livre un moteur de migration piloté par les modèles : vous éditez vos modèles,
lancez `makemigrations` pour générer un fichier JSON versionné décrivant le
changement de schéma, et `migrate` pour l'appliquer. Depuis la **0.48**, le framework
migre même **ses propres** tables `rustango_*` via le même moteur —
sans DDL de bootstrap livré à la main. Cette page explique les rouages qui
rendent une mise à niveau sûre : les deux chaînes de migration, la réconciliation de squash,
et le fake-initial gardé qui permet à une base de données préexistante d'adopter le
moteur sans collisions.

> **Nouveau aux migrations ?** Les verbes CLI du quotidien — `makemigrations`,
> `migrate`, `migrate --squash`, `migrate --fake`, `downgrade`,
> `showmigrations` — sont couverts commande par commande dans le
> [guide manage](manage.md#migrations). Cette page est le modèle
> conceptuel qui les sous-tend.

> **Source :** `rustango::migrate` (`runner`, `make`, `file`), la CLI dans
> `rustango::manage::migrate` et `rustango::tenancy::migrate` — la réconciliation du runner vit dans
> `migrate::runner::reconcile`.

---

## Deux chaînes de migration

Une migration appartient à l'une de deux chaînes indépendantes, chacune avec sa propre
table de registre (la ligne des noms appliqués que le runner consulte pour sauter du travail) :

| Chaîne | Ce qu'elle gère | Table de registre |
|---|---|---|
| **Project** | vos tables `#[derive(Model)]`, dans `migrations/` | `__rustango_migrations__` |
| **System** | les propres tables `rustango_*` du framework (`Org`, `User`, rôles/permissions, agents, media, …), dans `system/migrations/` | `__rustango_system_migrations__` |

La **chaîne système** est ce qui rend le schéma du framework auto-descriptif.
Ses fichiers sont générés depuis les modèles compilés du framework — et ils sont
**conscients de `#[cfg(feature = …)]`** : une colonne ou une table protégée par feature est
retirée par le compilateur lorsque la feature est désactivée, si bien qu'activer une feature fait
émettre à `makemigrations` un `AddColumn` / `CreateTable` et la désactiver
émet un `DropColumn` / `DropTable`. Un projet MariaDB échafaudé (moteur v1) livre un
`system/migrations/` **vide** ; le premier `cargo run -- migrate`
le génère et l'applique (voir [scaffolding](scaffolding.md)). Sur le moteur v2, les tables du framework sont dans le binaire et ce dossier reste vide.

**Commitez `system/migrations/` et déployez-le avec le binaire**, comme le
fait le `Dockerfile` échafaudé. Les noms régénérés dépendent des features et
de la version : quand le dossier est vide, `migrate` ignore donc les noms du
registre. Il crée les tables et colonnes du framework qui manquent à la base,
puis enregistre la nouvelle chaîne. Il ne supprime jamais rien sur ce chemin.

`migrate` applique la chaîne système **avant** les migrations de votre projet.
En mode tenancy, les deux périmètres se chevauchent délibérément sur les tables partagées
du framework, si bien que c'est la chaîne à périmètre tenant qui s'exécute ; les
tables du seul registre (`rustango_orgs`, `rustango_operators`) ne signifient rien
sans tenancy. Les applications sans tenancy qui utilisent un sous-système du framework (par ex.
`media`) reçoivent la chaîne système appliquée elles aussi.

---

## Réconciliation de squash — `Migration.replaces`

> **Base unique seulement.** Le `migrate` multi-tenant (`Cli::tenancy()`) refuse
> `--squash`.

Un **squash** effondre une série de migrations en un seul fichier fraîchement
généré qui recrée le même état final — pratique quand une pile de
migrations à moitié terminées est plus facile à régénérer qu'à corriger.

**Il n'effondre jamais que des migrations *en attente*.** `migrate --squash` filtre
le répertoire sur les fichiers que le registre n'a pas appliqués : tout ce qui a déjà
tourné sur cette base reste intact, et sans migration en attente la commande ne fait rien.
Le mot « historique » serait trompeur ici — un squash est un outil d'itération en
développement, pour des migrations que vous n'avez pas encore livrées.

Le hic : les `CREATE TABLE` du fichier généré entreraient encore en collision sur toute
base de données ayant *déjà* appliqué les migrations qu'il a effondrées (le checkout
d'un collègue, la staging, la CI).

`migrate --squash` résout cela en estampillant la liste **`replaces`** du nouveau fichier
avec les noms qu'il a effondrés :

```jsonc
{
  "name": "0007_squashed_0001_0006",
  "replaces": ["0001_initial", "0002_add_status", "0003_add_slug", "…"],
  "forward": [ /* recreates the end state */ ]
}
```

Avec `replaces` défini, le runner **réconcilie** le squash face à l'état réel
de la base de données au lieu de l'exécuter aveuglément. La décision est
automatique et dépend entièrement de ce qui est déjà présent :

| État de la base de données | Ce que fait le runner |
|---|---|
| vierge — pas d'historique, pas de tables | exécute le squash pour de vrai |
| chaque migration remplacée est dans le registre | l'enregistre, met en tombstone les prédécesseurs, **pas de DDL** |
| les tables existent mais le registre n'a pas d'historique | l'enregistre, **pas de DDL** — le registre est aligné après coup sur les tables existantes |
| seulement *certaines* lignes / tables remplacées présentes | **refusé** — nomme ce qui manque, vous dit de résoudre à la main |

Le cas **partiel** est une erreur bloquante à dessein : aucun choix automatique n'y est
sûr, donc le runner s'arrête et rapporte ce qu'il a trouvé plutôt que de
deviner. Résolvez-le avec `migrate --fake` (ci-dessous).

Les migrations supplantées par un squash appliqué comptent comme appliquées, si bien que vous pouvez
laisser les fichiers effondrés sur le disque pendant une release ou deux — les déploiements qui
ne les ont jamais exécutés migrent quand même correctement vers l'avant. Les migrations ordinaires (hors squash)
ne sont pas affectées : une migration simple dont la table existe déjà
échoue quand même bruyamment, car c'est un vrai conflit, pas un
historique connu-équivalent.

---

## La réconciliation fake-initial gardée

C'est le mécanisme qui permet à une base de données **existante** d'adopter la chaîne
système en toute transparence. Avant la 0.51, le framework construisait certaines de ses tables via
un DDL brut paresseux `ensure_table` ; ces tables existent mais ne sont pas enregistrées dans
le registre `__rustango_system_migrations__`, si bien qu'un nouveau `CREATE TABLE`
issu de la nouvelle migration système entrerait en collision (`relation "rustango_media"
already exists`, MySQL 1050, …).

La chaîne système réconcilie cela elle-même. Une migration **système** en attente est
inspectée : les opérations qui composent *la création de ses tables* —
`CreateTable`, plus `CreateIndex` / `CreateM2MTable` ciblant une table que la
même migration crée — constituent l'ensemble accepté. Si **toutes** les tables qu'elle
crée existent déjà, la migration est **enregistrée dans le registre
sans exécuter aucun DDL**, et les données existantes sont laissées intactes. Si seulement
*certaines* de ses tables existent, la chaîne crée uniquement celles qui manquent
(sémantique `CREATE TABLE IF NOT EXISTS`) et laisse le reste tranquille.

Avant d'enregistrer une migration par-dessus des tables existantes (ici, et pour un squash), le runner lit les colonnes de chaque table et les compare au snapshot de la migration : chaque colonne doit être là, avec le même type et la même nullabilité. Sinon `migrate` s'arrête avec `MigrateError::DefinitionMismatch`, qui liste chaque différence. Alignez les tables, ou faites `migrate --fake` de la migration une fois que vous les avez vérifiées.

Le garde est délibérément étroit :

- **Restreint à la propre chaîne système du framework.** Les migrations utilisateur utilisent le
  runner simple et ne font jamais d'auto-fake — le faking par existence de table est réservé,
  par choix, au seul chemin système.
- **Tout ce qui n'est pas de la création de table disqualifie le faking** — un index
  sur une table préexistante, un alter / drop / opération de données / callback bascule
  vers une exécution réelle, si bien que du vrai travail n'est jamais sauté.
- **L'existence n'est interrogée que dans l'espace de noms courant** — Postgres
  `current_schema()`, MySQL `DATABASE()`, SQLite `sqlite_master` — et non
  via le `search_path`, si bien qu'en multi-tenancy en mode schéma, une table de même nom
  dans `public` ne peut pas tromper un tenant en lui faisant sauter ses propres tables.

L'état partiel d'un squash est toujours refusé (voir ci-dessus) ; seule la
chaîne système du framework effectue la réparation « créer celles qui manquent » au coup par coup.

---

## Réparer un dérive à la main — `migrate --fake`

> `--fake` et `--system` fonctionnent sur tout build. `--all-tenants` nécessite
> la feature `tenancy`.

Lorsque la base de données est déjà dans l'état cible mais que le registre ne le
sait pas (une BDD montée hors-bande, un registre supprimé, une migration partiellement
réussie, un squash partiel refusé), estampillez une migration comme appliquée
**sans exécuter son SQL** :

```bash
cargo run -- migrate --fake 0004_add_indexes
cargo run -- migrate --fake 0001_rustango_registry_initial --system       # framework's own chain
cargo run -- migrate --fake 0001_rustango_registry_initial --all-tenants  # every active tenant
```

- `--system` estampille la chaîne système du framework
  (`system/migrations/` → `__rustango_system_migrations__`) au lieu de
  celle de votre projet.
- `--all-tenants` diffuse l'estampille sur chaque tenant actif, rapportant
  chacun et poursuivant au-delà des échecs — les tables du framework vivent par
  tenant, donc les réparer est un travail par tenant. Combinez avec `--system`
  pour les tables du framework sur tous les tenants.

Le nom est validé contre le répertoire de migrations d'abord, si bien qu'une faute de frappe
ne peut pas faire atterrir une ligne bidon ; l'estampillage est idempotent, et le flag peut être
répété pour réparer une série de lignes en une seule commande.

---

## Migrations appliquées en partie

Une migration peut échouer après qu'une partie a été validée : un fichier
`"atomic": false` valide chaque opération séparément sur chaque backend, et
MySQL valide à chaque instruction DDL. L'erreur est
`MigrateError::PartiallyApplied`. Le runner marque la migration comme
inachevée (table `__rustango_migrations_unfinished`), et le `migrate` suivant
la refuse avec `MigrateError::Unfinished` au lieu de rejouer ses premières
opérations. Pour réparer, terminez le reste à la main (`sqlmigrate <name>` le
montre), puis `migrate --fake <name>`, qui l'enregistre et efface la marque.
Pour la relancer depuis le début, annulez ce qu'elle a fait et supprimez sa
ligne de cette table.

## Annuler une suppression

`downgrade` et `migrate <target>` annulent un `DropTable` ou un `DropColumn` en
recréant la table ou la colonne, **vide** : ses données sont perdues. Ils
refusent donc avec `MigrateError::DataLoss`, en nommant chaque table et colonne,
et n'exécutent rien. Passez `--accept-data-loss` (`downgrade
--accept-data-loss`, `migrate <target> --accept-data-loss`) ou, dans le code,
`Builder::new().accept_data_loss(true)` pour annuler quand même.

## Supprimer une table référencée par d'autres

Sur PostgreSQL, le moteur v1 supprime une table avec `CASCADE`. Une clé étrangère d'une de vos tables vers la table supprimée est retirée sans avertissement, et aucune migration ultérieure ne la recrée. Sur MySQL, la suppression échoue avec une erreur. Utilisez le [moteur v2](migrations-v2.md), qui refuse la suppression et nomme la clé étrangère, ou supprimez d'abord cette clé étrangère dans une migration antérieure.

## Signaux de migration

Les receivers `rustango::orm::signals::migrate::connect_pre_migrate` et
`connect_post_migrate` s'exécutent avant et après un passage de `migrate`. Leur
contexte porte le `pool` du passage et son slug `tenant` (`None` pour le registre ou un passage
sur une seule base). Un passage par tenant envoie le signal une fois par
tenant avec le pool de ce tenant, sur chaque backend, donc un receiver
`post_migrate` peut initialiser les données de chaque tenant.

Les signaux sont ceux du moteur v1, et un receiver ne peut pas faire échouer
l'exécution. Pour un travail que chaque tenant doit recevoir, avec les deux moteurs,
prenez [`Cli::on_tenant_migrated`](tenancy.md#faire-quelque-chose-après-la-migration-dun-tenant).

## Lancer depuis le code

`migrate(&pool, dir)` applique un dossier depuis le code. `rustango::migrate::Builder` lance les mêmes verbes avec des options.

- `Builder::new().ledger("__myapp_migrations__")` garde les noms appliqués d'une app dans sa propre table, pour que deux
  apps dans une même base ne se heurtent pas.
- `.fake_initial(true)` enregistre sans l'exécuter une migration en attente qui ne fait que créer des tables dont
  chacune existe déjà. C'est pour un sous-système dont les tables ont été créées par une version plus ancienne hors des
  migrations. Toute autre migration en attente s'exécute comme d'habitude.
- `.accept_data_loss(true)` laisse `downgrade`, `migrate_to` et `unapply` recréer vides les tables et colonnes supprimées.
- `Builder::migrate_with_progress(&pool, dir, &observer)` appelle l'observateur avec un `MigrationEvent` : `Planned`,
  puis `Started` et `Finished` par migration, ou `Failed`. `Finished` porte un `Outcome` (`Ran`, `RanPartial`, `Faked`)
  et la durée. L'observateur est toute `Fn(MigrationEvent)` ou un `MigrationObserver`. Il s'exécute pendant que le
  verrou de migration est tenu, donc il ne doit pas bloquer : envoyez vers un canal borné qui jette quand il est plein.
  Il ne change jamais ce que l'exécution applique.

Les erreurs du moteur v2 sont dans [Erreurs dans le code](migrations-v2.md#erreurs-dans-le-code).

## Délai de verrou

Chaque instruction d'une migration attend au plus `[migrate] table_lock_timeout_secs` (5 s) un verrou tenu par une autre session, par exemple une transaction ouverte qui a lu la table. La migration échoue alors avec `MigrateError::TableLocked`, qui nomme la table ; une migration atomique est annulée. Relancez-la quand cette session se termine, ou augmentez le délai : `manage migrate --table-lock-timeout 30`, ou dans le code `rustango::migrate::with_table_lock_timeout(TableLockTimeout::from_secs(30)?, migrate(&pool, dir))`. PostgreSQL utilise `lock_timeout`, MySQL `lock_wait_timeout` et `innodb_lock_wait_timeout` ; SQLite attend le busy timeout de son pool. Une opération de données d'une migration `"atomic": false` s'exécute sans délai de verrou sur PostgreSQL : un tel fichier sert à `CREATE INDEX CONCURRENTLY`, qu'un délai laisserait INVALID. Le réglage accepte de 1 à 2147483 secondes.

## Noms d'index, de CHECK et d'EXCLUDE

Deux modèles ne peuvent pas déclarer un même nom d'index, de CHECK ou d'EXCLUDE avec des définitions différentes : `makemigrations` et `check` le refusent avec `MigrateError::NameClash`, en nommant les deux modèles. Donnez un autre `name` à l'un d'eux.

## Une nouvelle clé unique sur des lignes en double

Avant qu'une migration n'ajoute un index unique ou une colonne unique à une table existante, `migrate` vérifie qu'aucune paire de lignes ne partage la clé (les lignes ayant un NULL dedans sont ignorées). Si c'est le cas, il s'arrête avant tout DDL et affiche un `SELECT … GROUP BY … HAVING COUNT(*) > 1` qui les liste. La vérification parcourt la table une fois par nouvelle clé : sur une grande table, elle coûte donc un parcours complet. Elle est sautée après une étape de données dans la même migration, qui peut être celle qui supprime les doublons, et pour les tables ou colonnes que la migration crée ou renomme elle-même.

---

## Tables dans une autre base de données

Un modèle géré avec `#[rustango(schema = "data_warehouse")]` et une règle
`[tenancy.schema_aliases]` (voir [Modèles](models.md#noms-par-tenant-avec-tenancyschema_aliases)) est migré comme
n'importe quel autre modèle. Le fichier garde le nom **logique**
(`"schema": "data_warehouse"` sur la table), si bien qu'un seul fichier sert
chaque tenant ; le runner le résout pour la base qu'il migre.

- **Les exécutions par tenant créent les bases sœurs.** Avant l'exécution
  d'un tenant (`migrate`, `migrate-tenants`, `create-tenant`), le runner
  revendique les noms du tenant dans le registry, crée ses sœurs avec
  `CREATE DATABASE IF NOT EXISTS` (Postgres : `CREATE SCHEMA IF NOT EXISTS`),
  hors de toute transaction, puis accorde les droits (voir
  [bases de tenant](tenant-databases.md#notes-mysql)). Une exécution hors
  tenancy ne crée rien : créez la base vous-même.
- **Le DDL est qualifié** avec les noms physiques : `CREATE TABLE`,
  `ALTER`, index, `DROP` et FK dans les deux sens. Sur MySQL, une FK
  depuis une table sœur nomme sa table parente dans la base du tenant, car
  MySQL chercherait sinon dans la sœur. Les FK sont ajoutées une fois toutes
  les tables créées, comme toujours.
- **Une table ne se déplace pas.** Changer `schema` sur un modèle dont la
  table figure dans une migration antérieure est refusé par `makemigrations`
  avec `MigrateError::MovedTable`, qui nomme les deux emplacements. Le moteur
  v1 ne déplace jamais une table entre bases. Gardez le `schema`, ou passez
  le projet au [moteur v2](migrations-v2.md) (`manage dbmigrate adopt`), dont
  l'opération `move_table` le fait.
- **L'annulation** (`downgrade`, `migrate <target>`) qualifie son DDL
  inverse avec les mêmes noms. Elle supprime des tables, jamais une base
  sœur : une sœur vidée reste jusqu'à la purge du tenant.
- **Les plans montrent les deux noms.** `migrate --dry-run` et
  `downgrade --plan` (aussi `downgrade --tenant <slug> --plan` sous tenancy)
  commencent une migration à tables placées par
  `-- places: data_warehouse = app_0123456789ab_dw` ; `sqlmigrate`, qui n'a
  pas de base, affiche `-- places: logical`.
- **Les migrations à moitié exécutées ne reprennent pas.** MySQL valide
  chaque instruction DDL séparément, donc une migration sur deux bases peut
  échouer en route. Comme pour toute migration du moteur v1 sur MySQL,
  l'échec est `MigrateError::PartiallyApplied` : alignez la base sur la
  migration à la main, puis `migrate --fake`. Le moteur v2 reprend, lui.
- **Pas de noms par tenant, pas d'exécution.** Une exécution de tenant sans
  règle installée, ou sous `no_tenant = "logical"`, est refusée avant tout
  DDL : tous les tenants partageraient une base littérale. Configurez la
  règle, ou marquez le modèle `managed = false`. Même chose pour `apply_all`
  (l'amorçage par parcours des modèles), qui refuse dans tous les cas un
  modèle géré avec `schema`.
- **Une règle modifiée est refusée.** Le registry enregistre les noms avec
  lesquels chaque tenant a été migré, et une exécution dont les noms
  diffèrent s'arrête avant de rien créer. On ne change jamais la règle une
  fois les tenants créés (voir
  [bases de tenant](tenant-databases.md#changer-la-règle)).
- **Idempotent** : `create-tenant --resume` et `migrate` sur les tenants
  peuvent être relancés à tout moment. Un tenant en échec n'arrête jamais
  les autres ; le rapport nomme le tenant et ses bases :
  `✗ acme [app_0123456789ab_web, app_0123456789ab_dw]: …`.
- Les sœurs partagées (une entrée de map sans capture) ne contiennent que
  des modèles non gérés : aucune migration ne les crée.

## Mise à niveau vers 0.51.2

> **Les 0.51.0 et 0.51.1 ont été retirées (yanked)** — la réconciliation qu'elles promettaient ne s'est jamais
> réellement déclenchée face à de vraies bases de données 0.46–0.50 (la 0.51.0 a déplacé les tables
> media sur les migrations système et est entrée en collision ; le garde de la 0.51.1 exigeait qu'une
> migration soit *purement* `CreateTable`, ce qu'aucune migration générée n'est).
> **Mettez à niveau directement vers la 0.51.2**, qui corrige les deux.

Pour un déploiement existant, la mise à niveau est un simple déploiement — pas de
reprovisionnement, pas de DDL manuel :

```bash
cargo run -- migrate
```

Le fake-initial gardé gère les tables du framework préexistantes : le
premier `migrate` enregistre la migration système dont les tables existent déjà
dans le registre sans y toucher, crée uniquement ce qui manque réellement,
et laisse vos données tranquilles. Si une base de données est dans un état partiel véritablement
incohérent, le runner s'arrête et vous dit ce qu'il a trouvé ;
résolvez-le avec `migrate --fake` plutôt que de forcer.

---

## Voir aussi

- [`manage` guide](manage.md#migrations) — chaque verbe CLI de migration, avec
  des exemples.
- [Scaffolding](scaffolding.md) — d'où viennent `migrations/` et
  `system/migrations/`.
- [Models](models.md) — le derive à partir duquel les migrations sont générées.
