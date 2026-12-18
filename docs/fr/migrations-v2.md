# Moteur de migrations v2 : `manage dbmigrate`

Le moteur v2 est le moteur de migrations à utiliser. Chaque commande de migration passe par `manage dbmigrate <verb>`.
Un projet créé par `cargo rustango new` démarre sur le moteur v2 (son `migrations/0001_initial.json` est le premier fichier v2).
Un projet plus ancien bascule une seule fois avec `adopt` ; ensuite, les verbes du moteur v1 le refusent.

Le moteur v1 (`manage migrate`, `makemigrations`) est gelé à 1.0 : corrections de bugs seulement. Les nouvelles
fonctions arrivent uniquement dans le moteur v2.

Le moteur v2 fonctionne sur PostgreSQL, SQLite et MySQL 8.0.16+. Il ne prend pas en charge MariaDB : chaque verbe, `adopt`
compris, refuse un serveur MariaDB avant d'écrire quoi que ce soit. Un projet MariaDB reste sur le moteur v1.

Le moteur v2 a été conçu sous la direction de [Aleksandr Pastukhanov](https://github.com/apastukhanov). Merci, Aleksandr.

## Pourquoi le moteur v2

- **Exécutions reprenables.** Une exécution note chaque unité terminée. Un plantage, un SIGTERM ou `--max-duration`
  l'arrête proprement (code 75) et la suivante reprend là où elle s'est arrêtée.
- **Expand et contract.** `make` met les suppressions, renommages, déplacements et NOT NULL sur une colonne existante dans
  un second fichier `phase: contract`, pour que l'ancien et le nouveau code tournent côte à côte pendant un déploiement progressif.
- **Étapes de données en Rust.** Un changement de données est une fonction `#[data_step]` avec lots, undo, reprise et test.
  Voir [Étapes de données Rust](migrations-v2-data-steps.md).
- **Rollbacks planifiés.** `down` planifie tout le rollback avant d'exécuter quoi que ce soit, `--plan` l'affiche, et les
  sondes de reprise vérifient où chaque unité a vraiment écrit. Voir [Revenir en arrière](migrations-v2-rollback.md).
- **Contrôle de dérive.** `check --drift` compare la base à l'état de ses fichiers appliqués.
- **Trois backends.** PostgreSQL, MySQL 8.0.16+ et SQLite, avec des valeurs par défaut qui doivent se lire pareil sur tous
  (`--backends`, [valeurs par défaut portables](#valeurs-par-défaut-portables)).
- **Exécutions de flotte avec tenancy.** Un `apply` migre le registre, puis chaque tenant, avec canaris, parallélisme et
  budget d'échecs. Voir [Avec tenancy](#avec-tenancy).
- **Alias de schéma.** Un modèle peut vivre dans un autre schéma ou une autre base que chaque tenant résout par son nom.
  Voir [Tables dans une autre base de données](#tables-dans-une-autre-base-de-données).
- **Jobs Kubernetes.** Un code de sortie par résultat, des modes de démarrage et des sondes. Voir [Déployer sur Kubernetes](deploying-kubernetes.md).

Vous venez du moteur v1 ? Voir [Passer du moteur v1 au v2](migrations-v2-switch.md).


- [Toutes les opérations](migrations-v2-operations.md) : chaque opération qu'un fichier peut contenir, avec ses champs et un exemple.
- [Étapes de données en Rust](migrations-v2-data-steps.md) : `#[data_step]`, lots, undo, reprise et tests.
- [Passer du moteur v1](migrations-v2-switch.md) : `adopt`, les contrôles préalables, la tenancy et les limites du rollback.
- [Une table créée à la main](migrations-v2-adopt.md) : `adopt_table` et `adopt_column`, le remplaçant de `--fake`.
- [Annuler](migrations-v2-rollback.md) : `down N`, `down --to`, revenir à zéro, `--cascade`.
- Tests de version : la [matrice de tests](https://github.com/ujeenet/rustango/blob/main/docs/migrations-v2-test-matrix.md) et le [guide pratique](https://github.com/ujeenet/rustango/blob/main/docs/migrations-v2-test-runbook.md) (en anglais).

## Verbes

| Verbe | Ce qu'il fait |
|---|---|
| `make [name]` | Écrit le fichier suivant à partir de vos modèles. Les opérations contract (drops, renommages, déplacements, NOT NULL sur une colonne existante) vont dans un second fichier `phase: contract`. |
| `apply [<id>]` | Applique les fichiers en attente et reprend une exécution interrompue. Avec un id, applique seulement ce fichier et ses ancêtres (parents, `depends_on`). `--plan` affiche le SQL et n'exécute rien. `<app>:<id>` nomme l'app ; voir [Apply ciblé](#apply-ciblé). |
| `down [N]` / `down --to <id>` | Annule les N derniers fichiers, ou les descendants de `<id>`. Planifié en entier avant que rien ne s'exécute ; `--plan` affiche ce plan et n'exécute rien. |
| `status` | Liste les fichiers appliqués, en attente et partiels. |
| `check` | Vérifie les fichiers, les valeurs par défaut et les étapes de données ; en ligne, il avertit aussi des déplacements longs et d'un fichier contract livré avec son fichier expand (`MV2-W012`). |
| `check --drift` | Compare la base de données à l'état de ses fichiers appliqués. |
| `sql <id>` | Affiche le SQL qu'un fichier exécute sur le backend de cette base (avec tenancy, sur chaque backend utilisé) ; `--dialect pg\|mysql\|sqlite\|all` en choisit d'autres. |
| `adopt` | Fait basculer un projet du moteur v1 : un checkpoint par app et target, puis les fichiers v1 disparaissent. |
| `squash <app> <from>..<to>` | Remplace la chaîne d'une app, depuis sa racine, par un checkpoint. |
| `squash --prune <checkpoint>` | Supprime les fichiers remplacés quand chaque base (chaque tenant, avec tenancy) a exécuté le checkpoint. |

Un `<id>` s'écrit `<app>:<id>` (`orders:0002_fields`) ou seul. Un id seul que plusieurs apps ont est refusé, en nommant chaque `<app>:<id>`.

## Options

| Option | Verbe | Signification |
|---|---|---|
| `--app <app>` | `make`, `squash --prune` | Travailler dans le dossier de cette app. |
| `--rename t.old:new` / `--no-rename` | `make` | Un drop et un add du même type : garder les données, ou supprimer et ajouter. |
| `--rename old_table:new_table` | `make` | Une table part et une autre qui partage une colonne arrive : `rename_table` garde les lignes (la table garde les noms de ses contraintes). Sans lui, ou avec `--no-rename`, `make` refuse. |
| `--fill t.c=<sql>` | `make` | Valeur écrite dans les lignes existantes par une nouvelle colonne NOT NULL. Un `--fill` pour une colonne qui existe déjà est refusé. |
| `--no-split` | `make` | Garder les opérations contract dans un seul fichier. |
| `--merge` | `make` | Écrit un fichier de fusion au-dessus de deux leaves. Les branches qui ne commutent pas sont refusées (`MV2-E033`). |
| `--rebase <id> [--force]` | `make` | Déplace un leaf au-dessus de l'autre. Refusé dès qu'une base l'a exécuté ou qu'une branche distante l'a. |
| `--data-rust <name> [--tables a,b] [--write a,b]` | `make` | Écrit une opération `data_rust`, le squelette de son étape et un test. `--tables` est la liste de lecture, `--write` celle d'écriture. Voir [Étapes de données en Rust](migrations-v2-data-steps.md). |
| `--check` | `make` | Échoue quand les modèles ont des changements qu'aucun fichier ne contient. |
| `--backends pg,mysql,sqlite` | `make`, `check` | Les backends sur lesquels tourne le projet ; chaque valeur par défaut doit être la même chaîne sur tous. Par défaut : celui qui est connecté. |
| `--plan` / `--dry-run` | `apply`, `down` | Affiche ce qui s'exécuterait ; n'écrit rien. |
| `--allow-rollback` | `apply` | Autorise `apply <earlier id>` à annuler. |
| `--resume-forward` | `apply` | Reprend vers l'avant un fichier à moitié annulé. |
| `--accept-drift <reason>` | `apply` | Enregistre un checkpoint d'adopt sur une base qui en diffère. |
| `--accept-step-change <step id> --reason <why>` | `apply` | Reprend une étape `data_rust` partielle ou échouée dont le code a changé. |
| `--accept-archive-size` | `apply` | Autorise un drop avec `"restore": "archive"` à archiver plus de 256 Mio. |
| `--accept-failover <reason>` | `apply` | Reprend après un failover MySQL sans terminer la session DDL enregistrée. |
| `--accept-data-loss` | `down` | Autorise une annulation qui recrée vides des tables ou colonnes supprimées. |
| `--cascade` | `down --to` | Annule aussi les dépendants dans d'autres apps. |
| `--max-duration <secs>` | `apply` | S'arrête entre deux lots après cette durée ; la prochaine exécution reprend. |
| `--offline` | `check` | Saute les vérifications qui demandent une base. |
| `--assume-all-applied` | `squash --prune` | Supprime sans vérifier les bases. |
| `--database <alias>` | `apply`, `down`, `status` | Travaille sur la chaîne `database` de cette base configurée. |
| `--registry`, `--tenant <slug>`, `--all-tenants` | `down` (tenancy) | Ce qu'il faut annuler ; l'un des trois est obligatoire. Les tenants sont annulés avant le registre. |
| `--abandon-fleet-run` | `apply`, `down` (tenancy) | Remplace une exécution de flotte inachevée au lieu de refuser. |
| `--table-lock-timeout <secs>` | tout verbe qui migre | Combien de temps une instruction attend un verrou ; l'emporte sur `[migrate] table_lock_timeout_secs` (5 s). |

Une option qu'un verbe ne connaît pas est refusée ; rien ne s'exécute.

SIGTERM ou Ctrl-C pendant `apply` ou `down` (ou un démarrage avec le moteur v2) termine l'unité en cours, enregistre un
événement `stopped` et sort avec 75 ; la prochaine exécution reprend (un `down` arrêté laisse sa ligne en `rolling_back`).
`--max-duration` et `max_batches_per_run` s'arrêtent de la même façon, aussi avec 75, jamais 0. Les codes de sortie sont
dans [manage.md](manage.md#codes-de-sortie) : 0 terminé, 65 refusé, 69 verrou perdu ou attente expirée, 75 reprenable,
1 toute autre erreur. Un rollback renouvelle son battement de cœur comme un `apply`. Une réplique qui démarre attend le verrou de migration tant que
le battement de cœur du détenteur est récent (renouvelé toutes les 30 s) et ne sort avec un code non nul que s'il est plus ancien que
`[migrate] boot_stale_after_secs` (120 s) ; `[server] migrate_lock_timeout_secs` ne s'applique qu'au moteur v1. Sous SQLite une unité longue tient l'unique verrou d'écriture, donc le détenteur bat
aussi dans un fichier à côté de la base (`<fichier de la base>-rgo-beat`, supprimé à la fin de l'exécution) ; l'attente lit celui-là.

L'exécution vérifie la session de son verrou toutes les 2 s ; une vérification sans réponse en 10 s (un chemin réseau devenu muet) compte comme un verrou perdu, l'exécution s'arrête et la suivante reprend. Sous PostgreSQL, la vérification demande à `pg_locks` si le backend propre du verrou le tient encore, et le serveur ferme une session de verrou muette après environ une minute (keepalive TCP). Sous MySQL, le `wait_timeout` de la session du verrou est de 60 s : le serveur termine la session d'un client muet, et libère le verrou, environ une minute plus tard. Le verrou de migration est un verrou de session, donc le migrateur a besoin d'une session à lui : derrière PgBouncer en mode transaction (ou un autre pooler en mode transaction), l'exécution est refusée avec `MigrateError::TransactionPooler` avant de prendre le verrou.

Donnez au migrateur sa propre URL avec `[migrate] database_url` (ou `RUSTANGO__MIGRATE__DATABASE_URL`), qui pointe vers le serveur lui-même ou un pool en mode session ; l'application garde son URL poolée. La migration au démarrage, la vérification de tête du mode wait et les verbes de migration (`migrate`, `downgrade`, `forget-pending`, `dbmigrate`, `migrate-tenants`, `migrate-registry`) se connectent par elle. Sous tenancy, c'est l'URL du registre pour les migrations : le registre et les tenants en mode schéma, qui partagent le serveur du registre, migrent par elle. Un tenant en mode database migre par son propre `database_url` stocké ; pointez-le vers son serveur ou un pool en mode session, car derrière un pooler en mode transaction ce tenant est refusé et les autres continuent. Les migrations qu'un serveur en marche lance (provisionnement de tenant, console opérateur) utilisent les pools de l'application.

### Timeouts des requêtes

Une unité de schéma tourne sans timeout de requête (PostgreSQL `statement_timeout = 0`, MySQL `max_execution_time = 0`),
pour qu'une valeur par défaut du rôle ou de la base ne tue pas une longue DDL ou la construction d'un index. La requête
d'une unité de données tourne au plus 300 s.

### Modes de démarrage

`[migrate] boot = "migrate"` (par défaut) applique au démarrage ; `"wait"` ne migre jamais et garde `/ready` à 503
jusqu'à ce que la base, chaque base configurée qu'un fichier `database` vise et, sous tenancy, le registre et chaque
tenant aient toutes les migrations de ce binaire (les lignes d'une version plus récente ne le retiennent pas) ; `"off"`
ne fait ni l'un ni l'autre. Avec `"wait"`, lancez `manage dbmigrate apply` dans un Job ou un initContainer.
`[migrate] engine = "v2"` fait refuser au démarrage un dossier de migrations manquant ou des fichiers du moteur v1 ; sans
lui, un dossier manquant refuse quand même si la base a un ledger moteur v2. Voir [manage.md](manage.md#runserver--run-server)
et [Déployer sur Kubernetes](deploying-kubernetes.md) pour les Jobs, les sondes et les codes de sortie dans un cluster.

### Apply ciblé

`apply <app>:<id>` (ou un id seul qu'aucune autre app n'a) n'applique que ce fichier et ses ancêtres ; une faute de
frappe est refusée et rien ne s'exécute. Pour un fichier avec un alias `database`, l'exécution va sur la base propre de
cet alias, avec ou sans `--database` ; les autres chaînes n'exécutent rien. Deux refus :

- La cible est déjà appliquée et d'autres fichiers la suivent : `apply` les annulerait, donc il demande
  `--allow-rollback` (ou utilisez `down`).
- `--database <alias>` avec un fichier d'une autre base : refusé, rien ne s'exécute.

### Délai de verrou

Chaque unité attend au plus `[migrate] table_lock_timeout_secs` (5 s) un verrou tenu par une autre session, par exemple
une transaction ouverte qui a lu la table ; `--table-lock-timeout <secs>` le remplace pour une exécution. L'exécution
s'arrête alors avec `MigrateError::TableLocked`, qui nomme la table, et la suivante reprend. PostgreSQL utilise
`lock_timeout`, MySQL `lock_wait_timeout` et `innodb_lock_wait_timeout`. Sur SQLite, les étapes de données règlent
`busy_timeout` à partir de lui ; les unités de schéma attendent le busy timeout du pool. Deux modèles qui déclarent un
même nom d'index, de CHECK ou d'EXCLUDE avec des définitions différentes sont refusés par `make` et `check`
(`MigrateError::NameClash`).

### Déploiements progressifs

Pendant un déploiement progressif, un pod plus ancien peut rencontrer des lignes du ledger écrites par une version plus récente de rustango.

- Une ligne dont le plan a été écrit par une version plus récente : le démarrage, `status` et un `down` simple continuent
  de fonctionner. Reprendre cette ligne, ou terminer son rollback, est refusé.
- Une ligne dans un état qu'une version plus récente a ajouté : le démarrage laisse la ligne tranquille avec un avertissement,
  mais refuse (et n'exécute rien) quand les fichiers de cette version passeraient au-delà. `status` la marque `[?]`.
  `down` dessus, `squash --prune` dessus et `check --drift` sont refusés.

Chaque refus nomme la ligne et la version qui l'a écrite, et dit de mettre rustango à jour.

## Targets

Le `target` d'un fichier choisit où il s'exécute. `tenant` s'exécute sur la base unique ou sur chaque tenant ; `registry` s'exécute une fois
sur le registre de tenancy. `every_database` s'exécute une fois par base physique, avant la chaîne des tenants : la base unique ou celle du
registre et chaque base de tenant en mode base (les tenants en mode schéma partagent celle du registre). Utilisez-le pour
les extensions dont un tenant en mode base a besoin. `database` s'exécute une fois sur la base configurée que nomme `"database"` :
enregistrez-la avec `rustango::orm::databases::register` avant de migrer ; les fichiers d'une app nomment une seule base.

Sous tenancy, `make` écrit les modèles `scope = "registry"` dans un fichier `registry` et les autres dans un fichier
`tenant`. Une table ne passe jamais de l'un à l'autre : `make` et `check` refusent une chaîne qui a une table dont le
modèle a maintenant l'autre scope, et nomment le fichier. Si aucune base ne l'a appliqué, supprimez le fichier et relancez
`make` ; sinon écrivez une migration qui supprime la table de la mauvaise chaîne après avoir déplacé ses lignes.

## Avec tenancy

Lancez `dbmigrate` depuis la CLI de tenancy (`Cli::tenancy()`). Un modèle placé (un alias de schéma) est migré dans l'exécution de chaque tenant ; voir [Tables dans une autre base de données](#tables-dans-une-autre-base-de-données). Là, `apply`, `down`, `status`, `check --drift` et `sql`
travaillent base par base : d'abord le registre, puis chaque tenant (les inactifs compris). Les verbes du moteur v1
(`migrate`, `migrate-tenants`, `migrate-registry`, `downgrade`) refusent un projet v2 et nomment le verbe `dbmigrate`.

- `apply` exécute la chaîne du registre une fois, puis celle de chaque tenant, sous un verrou de flotte. Options : `--max-failures N`,
  `--fail-fast`, `--parallel K`, `--canary a,b`, `--active-only`, `--phase expand`, `--allow-mixed-heads`,
  `--abandon-fleet-run`, `--plan`. Les fichiers contract ne s'exécutent qu'une fois que chaque tenant a atteint son head expand.
- `down` demande `--registry`, `--tenant <slug>` ou `--all-tenants`. Avec des tenants et `--registry` ensemble, les tenants
  sont annulés d'abord ; le premier échec l'arrête, donc le registre n'est jamais annulé plus loin qu'un tenant.
- `down N` compte N dans le ledger propre à chaque base, lu une fois au début de l'exécution. S'il échoue en cours de route, relancez
  la même commande : elle s'arrête aux mêmes cibles, donc les tenants déjà annulés ne perdent pas un fichier de plus.
  Un autre `down N` est refusé tant que cette exécution n'est pas terminée ; `--to <id>` ou `--abandon-fleet-run` la remplace, et
  `apply` l'abandonne.
- Annuler un `create_table` supprime la table avec ses lignes ; `--accept-data-loss` ne protège que la recréation à vide d'une
  table ou colonne supprimée.
- `status` et `check --drift` listent le registre, puis chaque tenant.
- Un tenant en échec est listé avec son erreur. Tout refus (l'exécution inachevée d'un autre plan, un bloquant dans un tenant,
  un `--canary` inconnu) arrive avant toute écriture ; `[migrate] fleet_canaries` au démarrage avertit d'un slug inconnu et l'ignore. Les canaries passent en premier, dans l'ordre donné.
- SIGTERM ou Ctrl-C pendant `apply` ou `down` : chaque tenant termine son unité en cours, aucune autre base ne démarre,
  et la commande sort avec 75. La prochaine exécution reprend.
- Les tenants en mode base sont atteints par des connexions de courte durée, jamais par les pools de tenant de l'app : environ trois
  par tenant en même temps, donc le pic suit `--parallel`.

Le registre garde une ligne par exécution de flotte dans `__rustango_fleet_runs__` (sens, état, battement de cœur ; les exécutions `down`
y stockent aussi leurs cibles) et une ligne par tenant dans `__rustango_tenant_migrations__` (état, head, classe d'erreur).
Interrogez-les pour suivre l'avancement d'une exécution ; le texte de l'erreur n'est que dans la sortie de la commande et dans le log.

### Démarrage avec tenancy

Le démarrage exécute la chaîne du registre, puis la flotte, avec `[migrate] fleet_parallel` tenants à la fois (1 par défaut ; augmentez-le
pour qu'un long déploiement tienne dans le timeout de votre deploy). Une autre réplique qui démarre entre-temps attend le verrou de flotte tant que
le battement de cœur de l'exécution est récent (renouvelé toutes les 30 s) ; elle ne sort avec un code non nul que si le battement est plus ancien que
`[migrate] boot_stale_after_secs` (120 s). `[server] migrate_lock_timeout_secs` ne s'applique pas ici. Un SIGTERM
pendant la flotte de démarrage l'arrête comme ci-dessus, et le serveur sort sans ouvrir `/ready`.

Une exécution de flotte tuée (un Job tué par SIGKILL) laisse son enregistrement en `running`. La prochaine exécution du
même plan la reprend. Une exécution d'un autre plan la reprend à son compte, en la marquant `taken_over`, une fois que son
battement de cœur est resté plus ancien que `[migrate] boot_stale_after_secs` (120 s pour la CLI) ; avant, elle refuse,
car l'exécution vit peut-être encore. `--abandon-fleet-run` la remplace aussitôt.

Un tenant en échec au démarrage répond 503 maintenance à chaque requête qui ouvre sa base (un handler qui
ne touche jamais la base du tenant répond toujours) jusqu'à ce qu'une exécution l'applique. Un serveur en marche relit le registre
toutes les 5 s : un tenant qu'une exécution CLI ultérieure laisse en échec ou annulé (`down --tenant`) y répond aussi 503.

### Droits

- Le login qui exécute la flotte sur le registre (Postgres) a besoin de `CREATE` sur la base, de `CREATE` sur le schéma
  `public` (PG 15+) et de `CREATEROLE` tant que les rôles de tenant par schéma sont actifs ; le propriétaire de la base exécute
  une fois `REVOKE TEMPORARY ON DATABASE <db> FROM PUBLIC`.
- Définissez `RUSTANGO_TENANT_MIGRATOR=user:password` pour migrer les tenants en mode base avec un login séparé ; le login du tenant
  ne peut alors plus écrire dans le ledger. Sur Postgres, le migrateur possède chaque objet de la base du tenant et le
  login du tenant ne garde que les lignes, y compris dans les tables ajoutées plus tard. Le login du tenant ne doit pas posséder sa base : faites du
  migrateur le propriétaire (`ALTER DATABASE <db> OWNER TO <migrator>`) ou exécutez en superutilisateur, sinon le tenant est refusé avec cette indication.
  Pour reprendre des objets créés par le login, le migrateur a besoin de ses droits (`GRANT <login> TO <migrator>`).
  Sur MySQL, le migrateur a besoin de `SELECT` sur le schéma `mysql` et de `GRANT OPTION`.

## Base unique : d'abord expand, puis contract

`apply` sur une base unique n'a pas de `--phase`. Déployez d'abord le fichier expand avec `apply <expand id>`, puis relancez `apply`
(tous les fichiers) quand le code n'a plus besoin de ce que supprime le fichier contract. `apply <id>` refuse un id qu'aucun fichier
n'a ; rien ne s'exécute.

Les bases configurées passent après la base par défaut, chacune avant toute base dont les fichiers la citent dans
`depends_on` ; des bases qui dépendent l'une de l'autre sont refusées au chargement du projet. Avec `--database`, un
fichier dont `depends_on` nomme un fichier encore en attente sur une autre base est refusé avant toute exécution.

## Ajouter une colonne obligatoire

`make --fill t.c=<valeur>` pour une nouvelle colonne NOT NULL écrit deux fichiers sur PostgreSQL et MySQL :

- le fichier expand ajoute la colonne avec `<valeur>` comme valeur par défaut : les lignes existantes la reçoivent
  et le code qui ne connaît pas encore la colonne continue d'insérer ;
- le fichier contract retire cette valeur par défaut (un `alter_column` seul dans son fichier). Ensuite un insert
  sans la colonne échoue : livrez-le seulement quand plus aucun ancien code ne tourne. Pour revenir en arrière,
  revenez sur l'app avant cette étape, pas après.

La valeur doit être un littéral du type de la colonne, lu de la même façon sur chaque backend configuré : un nombre,
`true`/`false`, ou une chaîne, une date ou une heure entre apostrophes sans barre oblique inverse. Sur MySQL, une
chaîne sans `max_length`, une valeur JSON ou `now()` sont refusées, car MySQL copierait toute la table pour
l'ajouter. Une valeur que `make` ne peut pas garder comme défaut (une expression, une autre colonne) est refusée
avec la correction : `--no-split` écrit à la place le `fill` en une étape, qui remplit chaque ligne sans laisser de
défaut ; l'ancien code échoue alors à insérer dès le fichier expand. Le même refus arrive quand les autres
changements du lancement ne peuvent pas se séparer en deux fichiers.

Sur SQLite seul (`--backends sqlite`), `make` écrit le `fill` en une étape : retirer un défaut y reconstruit la
table, et un projet SQLite tourne sur un seul nœud. Avec tenancy, un fichier contract attend la tête expand de
chaque tenant : un tenant en retard ou en échec retient tous les fichiers contract.

## Renommer une colonne sans interruption

`rename_column` est un renommage natif dans le fichier contract : l'ancien code qui lit l'ancien nom échoue dès
qu'il tourne. Pour que l'ancien et le nouveau code survivent tous les deux, suivez cinq étapes sur trois versions :

1. Ajouter la nouvelle colonne nullable (`make`) et la remplir depuis l'ancienne par lots (une op `data_sql` avec
   `batch`, ou une [étape de données Rust](migrations-v2-data-steps.md)).
2. Livrer du code qui écrit les deux colonnes et lit encore l'ancienne.
3. Quand ce code tourne partout, remplir à nouveau (lignes écrites par le plus ancien code), puis livrer du code qui
   lit et écrit seulement la nouvelle colonne.
4. Passer la nouvelle colonne en NOT NULL si besoin, dans un fichier contract.
5. Retirer l'ancien champ du modèle et lancer `make` : la suppression va dans un fichier contract.

## Écrire un fichier à la main

`make` écrit les opérations de schéma. Écrivez à la main les opérations de données et de SQL brut dans un nouveau fichier (le numéro suivant, `parents` réglé sur le
leaf actuel), puis lancez `check`.

```json
{"engine": 2, "format": 1, "id": "0012_fill_slug", "app": "project", "target": "tenant",
 "parents": ["0011_add_slug"],
 "operations": [
  {"op": "data_sql", "v": 1, "id": "fill_slug_v1",
   "tables": {"read": ["post"], "write": ["post.slug"]},
   "up": {"any": "UPDATE {{t:post}} SET {{c:slug}} = {{c:title}} WHERE {{c:slug}} IS NULL"},
   "down": {"any": "UPDATE {{t:post}} SET {{c:slug}} = NULL"},
   "batch": {"table": "post", "key": "id", "size": 1000}},
  {"op": "raw_sql", "v": 1, "id": "post_title_trgm",
   "up": {"postgres": "CREATE INDEX post_title_trgm ON post USING gin (title gin_trgm_ops)"},
   "down": {"postgres": "DROP INDEX post_title_trgm"},
   "state": [{"op": "add_index", "v": 1, "table": "post", "name": "post_title_trgm",
              "columns": ["title"], "method": "gin", "skipped_on": ["mysql", "sqlite"]}]}
 ]}
```

- `data_sql` : `up` et `down` associent un backend (`postgres`, `mysql`, `sqlite`) ou `any` à une instruction. Écrivez
  `{{t:table}}` et `{{c:column}}` pour les noms (entre guillemets selon le backend, vérifiés par rapport à `tables`) et `{{?}}` pour une
  valeur de `binds`. `down` est du SQL, `{"noop": "<why>"}` ou `{"irreversible": "<why>"}`. `on_fresh: "skip"` laisse
  l'étape hors d'une installation neuve, y compris à la reprise d'une installation interrompue ; un retour arrière laisse les données de cette étape intactes.
- `batch: {table, key, size}` exécute l'étape par lots de `size` lignes selon la `key` unique, chaque lot dans sa propre
  transaction ; l'instruction doit utiliser `{{batch_range}}` là où va la plage de clés. Une exécution interrompue reprend en plein déplacement.
- `raw_sql` : une instruction par backend ; un backend sans entrée n'exécute rien. `state` liste les opérations de schéma que le SQL
  réalise, pour que le replay et le drift les connaissent ; l'annulation exécute `down` et inverse `state`. Le DDL MySQL, et tout ce
  qui porte `"tx": "autocommit"`, demande `"probe": "state"` (ou un SQL de sonde) pour qu'une exécution interrompue puisse reprendre.
- `skipped_on: [backend]` sur un index (ou une extension) dit que ce backend ne l'a pas : le rendu, la sonde et le drift
  l'ignorent là. `make` l'écrit pour un index partiel, avec `INCLUDE` ou non btree sur les backends qui ne savent pas en construire.

## Murs d'annulation

- La suppression d'une colonne NOT NULL sans valeur par défaut ne peut pas être annulée, même avec `--accept-data-loss` : la colonne
  ne peut pas revenir vide. Donnez au drop `"restore": "archive"` : l'exécution vers l'avant copie les valeurs dans une table d'archive,
  et l'annulation rajoute la colonne et la remplit.
- `drop_table` et les autres `drop_column` ne s'annulent qu'avec `--accept-data-loss` (vides), ou avec une opération de données
  qui déclare `restores` et remet les valeurs.
- L'annulation sonde les lignes avant d'exécuter quoi que ce soit : des NULL là où NOT NULL revient, des doublons pour un index unique
  (partiel aussi), des orphelines pour une FK, des valeurs trop longues ou hors plage pour un type plus étroit, et des checks cassés.
  Chaque bloquant est affiché, avec la requête qui trouve les lignes.

## Squash

- `squash <app> <from>..<to>` part de la racine de l'app (le checkpoint d'adopt ou le premier fichier) ; un autre `from` est
  refusé (`MV2-E015`). Pour faire un squash plus loin plus tard, refaites-le depuis le checkpoint : `squash <app> 0023_squash..0030_x`.
  Le nouveau checkpoint remplace les fichiers que remplaçait l'ancien. Un squash depuis le checkpoint d'adopt remplace
  aussi ce fichier : basculez chaque base du moteur v1 avant le prune.
- Le checkpoint porte le numéro de `<to>` : `0023_squash.json`.
- Une base qui a exécuté chaque fichier remplacé enregistre le checkpoint sans SQL ; l'annulation et `check --drift` le traitent
  comme s'il se trouvait là où le dernier fichier remplacé a été exécuté, donc `down` et `down --to <checkpoint>` fonctionnent comme sur une installation neuve.
  Tant que les fichiers remplacés sont sur le disque, l'annulation en dessous du checkpoint les utilise ; après `--prune`, elle s'arrête là.
- Une base qui n'a exécuté qu'une partie des fichiers remplacés exécute le reste depuis les fichiers gardés sur le disque, puis enregistre le
  checkpoint. Après `--prune`, elle est refusée : migrez-la avec la dernière version de votre app d'avant le squash (elle
  les exécute un par un), puis déployez celle-ci.
- `irreversible_below` est posé quand une opération remplacée n'a pas pu être annulée (ou qu'un ancien checkpoint a été remplacé) :
  l'annulation s'arrête au checkpoint.
- Le checkpoint garde, dans l'ordre, ce que son état ne peut pas contenir : `create_extension`, `raw_sql` avec
  `"state": []` (triggers, fonctions, vues) et les opérations de données avec `on_fresh: "run"`. Une installation neuve
  crée d'abord les extensions, puis les tables, puis exécute le reste sur le schéma final. Un `raw_sql` qui déclare un
  état est fondu dans l'état. Si un fichier plus loin dans la plage change ce qu'un `raw_sql` gardé nomme, l'installation
  neuve échouerait : `squash` refuse donc (`MV2-E015`) une opération plus loin dans la plage qui renomme, supprime ou
  déplace une table ou une colonne, ou ajoute une expression (check, défaut non littéral, index partiel), après un
  `raw_sql` gardé : faites le squash avant ce changement.

## Champs plusieurs-à-plusieurs

Une table de jonction plusieurs-à-plusieurs est une table ordinaire dans les fichiers v2 : `make` écrit `create_table` (deux colonnes NOT NULL typées
comme la clé primaire de chaque bout, les deux formant la clé primaire, une FK `CASCADE` chacune) et `drop_table`.

## Valeurs par défaut portables

Le `default` d'une colonne est du texte SQL, écrit tel quel sur chaque backend. Pour une valeur que chaque backend écrit à sa façon,
écrivez plutôt `portable_default` : `now`, `true`, `false`, `empty_object` ou `empty_array`. `make` l'écrit quand la valeur
par défaut d'un modèle correspond à l'une d'elles. Une valeur par défaut JSON écrite `'{}'::jsonb` ou `'[]'::jsonb` y correspond quand plusieurs
backends sont configurés.

## Tables du framework

La chaîne système du framework possède chaque table `rustango_*`. Un fichier du projet peut en déclarer une avec `extern_table`
et écrire ses lignes, mais un fichier qui en crée, modifie, supprime ou renomme une est refusé (`MV2-E034`).
`adopt_table` reprend une table existante : il vérifie la définition complète et n'exécute aucun DDL, ou crée la table sur une base neuve. Voir [une table créée à la main](migrations-v2-adopt.md).
`adopt_column` reprend une colonne de la même façon, et sa liste `indexes` reprend les index qui la portent : chacun est vérifié s'il existe et créé s'il manque.
Les apps système s'exécutent avant votre projet, sur leur propre ledger `__rustango_system_v2`.

### Étapes système

Chaque table du framework appartient à une app système avec sa propre `0001_initial`. Une colonne ajoutée après la
table reçoit sa propre app, pour qu'un ledger déjà déployé garde ses ids. L'une d'elles est
`rustango_tenancy_role_managed` : elle ajoute `rustango_roles.managed`, à false sur les lignes existantes. Une exécution
après la mise à niveau vers 0.95.0 l'applique d'elle-même avant vos fichiers ; vous ne l'écrivez ni ne la modifiez. Les
rôles existants restent non gérés, et les seeds et les correspondances de rôles SSO refusent un rôle non géré. Après
l'exécution, marquez chaque rôle qu'ils nomment avec [`manage adopt-role <tenant> <name>`](manage.md#adopt-role-tenant-name)
(ou cochez Managed en superuser dans l'admin). `status` liste les étapes système avec les autres.


## Chaînes de bibliothèque

Une bibliothèque peut livrer sa propre chaîne. Elle garde les fichiers comme un dossier d'app ordinaire dans son
dépôt, les embarque et appelle `rustango::register_library!(FILES)`. Sa commande de synchronisation
(`manage cms sync` pour rustango-cms) appelle `migrate::library::Library::sync`, qui écrit les fichiers dans
`<project>/<app>/migrations/` avec un fichier `library.marker` (JSON, format 1 : crate, version, app, tables
possédées, ids et sommes de contrôle des fichiers ; pas `*.json`, donc aucun lecteur de migrations ne le prend pour
un fichier). Commitez les deux, et resynchronisez après chaque mise à jour de la crate. Les fichiers tournent comme
des fichiers du projet, sur le ledger du projet.

- **Le dossier appartient à la bibliothèque.** `make --app <app>`, `squash`, `make --rebase` et `make --merge` y sont
  refusés (`MV2-E016`), avec le nom de la crate.
- **Les fichiers doivent correspondre au marqueur.** Un fichier modifié est refusé (`MV2-E021`) ; un fichier manquant
  ou en trop aussi (`MV2-E001`). `sync` refuse un fichier modifié à la main, un fichier que la bibliothèque ne livre
  pas, et une version qui change un fichier déjà livré. `check` et `apply` avertissent quand le marqueur vient d'une
  autre version que la crate liée.
- **Projets sur le moteur v1.** Sur un projet avec des fichiers v1, `sync` écrit seulement le marqueur et liste les
  tables de la bibliothèque que la chaîne v1 contient. `adopt` laisse alors ces tables hors du checkpoint du projet
  et le relie par `depends_on` au fichier de la bibliothèque qui a chaque table en premier. Resynchronisez pour écrire
  les fichiers ; le premier fichier adopte les tables (`adopt_table`, sans DDL). Les tables doivent être à la
  dernière version v1 de la crate. Un projet sans fichier de migration reçoit les fichiers tout de suite.
- **Un projet qui possède une table de la bibliothèque** (dans un checkpoint ou ses propres ops) est refusé
  (`MV2-E034`). Gardez ces tables dans votre chaîne et laissez le dossier de la bibliothèque de côté.
- **Retirer une bibliothèque.** Tant que la crate est liée, les lignes de son app sans fichier dans ce build donnent
  seulement un avertissement. Une fois retirée, ses lignes comptent comme celles de toute app du projet : gardez les
  fichiers, ou gardez la crate liée.
- **Les fichiers registry** d'une bibliothèque tournent seulement sous tenancy ; un `apply` sur une seule base les
  refuse.
- **Les déploiements embarqués** (`migrate_embedded_v2`) embarquent `<app>/migrations` comme tout dossier d'app. Ils
  ne vérifient aucun marqueur : lancez `check` en CI avant le build.

## Tables dans une autre base de données

Un modèle avec `#[rustango(schema = "data_warehouse")]` et une règle
[`[tenancy.schema_aliases]`](models.md#noms-par-tenant-avec-tenancyschema_aliases) est placé : `make` écrit
`"schema": "data_warehouse"` sur son `create_table`, le nom **logique**, si
bien qu'un seul fichier sert chaque tenant. Changer le `schema` d'un modèle
écrit un [`move_table`](migrations-v2-operations.md#move_table).

- **Tampons de format.** Un fichier reste `format` 1 et ses opérations `v` 1
  sauf besoin contraire : une opération avec `schema` est `v` 2, et un
  fichier avec un `move_table` ou un checkpoint de squash placé est `format`
  2. Une version plus ancienne les refuse avec « upgrade rustango » ; tout
  autre fichier est inchangé.
- **L'exécution de chaque tenant** revendique ses noms dans
  `rustango_tenant_siblings`, crée ses sœurs, accorde les droits, puis
  s'exécute ; la première exécution de flotte revendique les noms de tous les
  tenants avant qu'un tenant ne tourne. Voir
  [multi-tenancy](tenancy.md#bases-sœurs-par-tenant).
- **Plans.** `apply --plan` et `down --plan` impriment
  `-- places: data_warehouse = app_0123456789ab_dw` par base, puis le SQL
  avec les noms physiques. Les sondes de reprise regardent là où chaque unité
  a écrit, même si la règle a changé depuis.
- **Une règle modifiée est refusée** avant toute écriture : les noms de
  l'exécution doivent égaler les noms revendiqués. Changer la règle pour des
  tenants existants n'est pas pris en charge : l'opérateur ne doit pas le
  faire, et aucun verbe n'accepte de nouveaux noms. Le rapport du tenant
  montre `MV2-E036`.
- **`adopt`** garde le `schema` d'une table depuis l'instantané du moteur v1.
- Refus :

| Code | Quand |
|---|---|
| `MV2-E035` | Un fichier qui place (ou déplace) une table, chargé pour une base SQLite, ou un fichier `every_database` qui le fait. |
| `MV2-E036` | Un modèle placé que la règle ne peut pas servir : un `schema` absent de sa map, un modèle géré sur un nom partagé, une FK vers un nom partagé, ou un projet tenancy sans règle. |
| `MV2-E037` | Un `create_table` ou `move_table` vers un schéma qui détient déjà un nom nécessaire (la table ; sur Postgres sa clé, sa séquence et ses index ; sur MySQL ses checks et FK), ou un déplacement MySQL d'une table avec triggers. Refusé avant toute instruction. |
| `MV2-E038` | MySQL seulement : un `raw_sql` en attente qui crée un trigger ou une fonction, lancé par un login sans `SUPER` alors que `@@log_bin` est actif et `log_bin_trust_function_creators` inactif (l'erreur 1419 du serveur). Rien ne s'exécute. Correction : `SET PERSIST log_bin_trust_function_creators = ON` (sur RDS ou Azure, le groupe de paramètres géré), ou lancer avec un login qui a `SUPER`. |

## Réglages `[migrate]`

| Clé | Défaut | Sens |
|---|---|---|
| `engine` | selon les fichiers | `"v1"` ou `"v2"` : le moteur que lance le démarrage. Un dossier de migrations manquant ou des fichiers de l'autre moteur refusent le démarrage. |
| `boot` | `"migrate"` | `"migrate"`, `"wait"` ou `"off"`. Voir [Modes de démarrage](#modes-de-démarrage). |
| `boot_stale_after_secs` | 120 | Un réplica en attente s'arrête quand le heartbeat du détenteur du verrou est plus ancien. |
| `fleet_parallel`, `fleet_canaries`, `fleet_max_failures`, `fleet_active_only` | un par un | La flotte au démarrage avec tenancy. |
| `table_lock_timeout_secs` | 5 | Combien de temps une instruction attend un verrou. Voir [Délai de verrou](#délai-de-verrou). |
| `database_url` | l'URL de l'app | L'URL que les migrations utilisent, pour un pooler en mode transaction. Aussi `RUSTANGO__MIGRATE__DATABASE_URL`. |

## Embarquer

`embed_migrations!` intègre un dossier dans le binaire. Embarquez chaque dossier d'app et appliquez-les ensemble ; l'exécution
est celle de `dbmigrate apply` : d'abord les apps système, puis chaque dossier, et elle renvoie un `EmbeddedReport`.

```rust
rustango::migrate::migrate_embedded_v2(&pool, &[
    rustango::embed_migrations!("migrations"),
    rustango::embed_migrations!("blog/migrations"),
]).await?;
```

Elle migre une seule base. Les fichiers du registre sont refusés : un projet avec tenancy migre avec `manage dbmigrate apply`.

### Erreurs dans le code

Une exécution depuis le code renvoie un `MigrateError`, qui est `#[non_exhaustive]` : terminez un `match` par `_ =>`.
Ces variantes comptent ici.

- `MigrateError::V2 { code, at, msg }` : un fichier ou le projet est refusé. `code` est un
  `rustango::migrate::v2::Code` (lui aussi `#[non_exhaustive]`) ; `code.as_str()` et son `Display` donnent l'id stable
  `MV2-E…`. `at` est le fichier et le pointeur JSON, ou `project`.
- `MigrateError::Stopped(why)` : un arrêt planifié (un signal d'arrêt, `--max-duration`, une limite de lot), une unité
  en échec ou un verrou perdu. La prochaine exécution reprend.
- `MigrateError::TableLocked` : voir [Délai de verrou](#délai-de-verrou).
- `MigrateError::DataStep(msg)` : le code ou une instruction d'une étape de données a échoué, ou une erreur réessayable a
  dépassé ses essais. Une exécution en échec, pas un refus : code 1.
- `MigrateError::LockLost` et `MigrateError::HungLockHolder` : le verrou de migration a été perdu, ou son détenteur ne
  bat plus. Code 69 ; réessayez.
- `MigrateError::MigrationsDirMissing` : le dossier de migrations manque. Un refus : code 65.
- `MigrateError::TenantsFailed { failed, total, skipped }` : des tenants d'une exécution de flotte ont échoué ; chacun
  figure dans le rapport. Code 1.

### Codes de sortie

`rustango::migrate::MigrateExit::of(&err)` classe un `MigrateError`, et `.code()` donne le code de sortie du processus.
`rustango::manage::exit_code(&*e)` fait les deux pour une exécution `manage`.

| `MigrateExit` | Code | Erreurs |
|---|---|---|
| `Done` | 0 | Tout est appliqué. |
| `Failed` | 1 | Toute autre erreur, `DataStep` et `TenantsFailed` compris. |
| `Refused` | 65 | Un refus ou une entrée invalide : `V2`, `Validation`, `MigrationsDirMissing`, `UnsupportedServer` et similaires. Relancer ne change rien. |
| `Lock` | 69 | `LockTimeout`, `LockLost`, `HungLockHolder`, `TableLocked`. Réessayer. |
| `Resumable` | 75 | `Stopped` : SIGTERM, `--max-duration`, une limite de lot. La prochaine exécution reprend. |

`MigrateExit` est `#[non_exhaustive]`. Voir aussi [Déployer sur Kubernetes](deploying-kubernetes.md#codes-de-sortie).

## Passer du moteur v1

Lancez `manage dbmigrate adopt` une fois. Les étapes complètes, les contrôles et les limites sont dans
[Passer du moteur v1 au v2](migrations-v2-switch.md).
