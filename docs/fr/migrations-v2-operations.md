# Moteur de migrations v2 : toutes les opérations

Une migration v2 est un fichier JSON dans `<app>/migrations/` (ou `migrations/`). `make` écrit les opérations de schéma pour vous.
Les opérations de données, de SQL brut, d'adopt et de rename-table, vous les écrivez à la main dans un nouveau fichier, puis vous lancez `check`. Cette page liste
chaque opération qu'un fichier peut contenir, avec ses champs et un exemple. Pour les verbes, voir [le moteur v2](migrations-v2.md).

## Le fichier et l'enveloppe d'opération

```json
{"engine": 2, "format": 1, "id": "0003_add_slug", "app": "blog", "target": "tenant",
 "parents": ["0002_fields"], "phase": "expand",
 "operations": [ ... ]}
```

| Champ | Signification |
|---|---|
| `engine`, `format` | `2` et `1` ; `format` vaut `2` pour un fichier avec un `move_table` ou un checkpoint placé. Un `format` supérieur est refusé avec « upgrade rustango ». |
| `id` | `<NNNN>_<slug>` : quatre chiffres ou plus, puis un slug en minuscules d'au plus 50 octets. Il doit être égal au nom du fichier sans `.json`. Le slug n'est jamais `auto`. |
| `app` | Le label de l'app : un par dossier, et chaque label dans un seul dossier. |
| `target` | `tenant` (par défaut), `registry`, `every_database` ou `database`. Voir [le moteur v2](migrations-v2.md). Un fichier `database` nomme aussi `"database"`. |
| `parents` | Le fichier précédent de cette app. Un leaf par app : deux leaves, c'est `MV2-E007` (`make --merge`). |
| `depends_on` | Fichiers d'autres apps dont celui-ci a besoin d'abord, sous la forme `"app:id"`. |
| `phase` | `expand` (par défaut) ou `contract`. Les fichiers contract contiennent les drops. |
| `offline` | `true` permet à une opération de données par lots et à une opération contract de partager un fichier. |
| `requires` | Sous tenancy : `"registry:<app>:<id>"` sur un fichier tenant, `"tenants:<app>:<id>"` sur un fichier registre (un `<id>` seul marche aussi). Le fichier attend que cette migration ait tourné là-bas. |
| `tx` | `"none"` exécute chaque opération dans sa propre transaction ; par défaut PostgreSQL et SQLite regroupent les opérations de schéma consécutives. |
| `allow` | Comme le `allow` d'une opération, pour toutes les opérations du fichier. |
| `operations` | Les opérations, dans l'ordre. |

Les nombres d'un fichier sont des entiers. Écrivez un décimal sous forme de chaîne.

Chaque opération porte `"op"` et `"v"`, 1 sauf si elle place une table (`schema`, `move_table`) : alors 2. Un `v` supérieur est refusé avec « upgrade rustango ». Deux clés facultatives vont avec n'importe quelle
opération. `allow` vaut `[{"code": "MV2-E028", "reason": "..."}]` et fait taire cette vérification pour l'opération ; `MV2-W010` (un
déplacement par lots s'exécute en ligne) l'accepte aussi. `tx` : `"autocommit"` (seulement sur `raw_sql`) exécute l'opération hors transaction ;
`"own"` la sort de la transaction qu'elle partagerait avec ses voisines. Les opérations de données s'exécutent toujours
dans une transaction. Le `restore` d'une suppression vaut `"shape_only"` (par défaut) ou `"archive"`.

Les noms font au plus 63 octets. Le `{"scope": ...}` d'une table doit être égal au `target` du fichier.

Une colonne est un objet avec `column`, `ty` et `nullable`, et éventuellement les clés du tableau ci-dessous. Les jetons
de type sont `i16`, `i32`, `i64`, `f32`, `f64`, `bool`, `string`, `datetime`, `date`, `time`, `uuid`, `json`,
`decimal` (ou `decimal(P,S)`, depuis `max_digits` / `decimal_places`) et `binary`, plus ceux propres à PostgreSQL.

| Clé de colonne | Signification |
|---|---|
| `max_length` | Longueur `VARCHAR(n)` pour `string`. |
| `primary_key`, `auto` | La clé primaire ; `auto` est la clé entière générée. Seule la clé primaire peut être `auto`. |
| `default` | Texte SQL après `DEFAULT`, écrit tel quel sur chaque backend. |
| `portable_default` | `now`, `true`, `false`, `empty_object` ou `empty_array` : chaque backend l'écrit à sa façon. Jamais à côté de `default`. |
| `generated_as`, `comment` | Une expression de colonne générée ; un commentaire de colonne. |
| `case_insensitive`, `sealed` | Texte insensible à la casse ; une colonne scellée (sealed), que les étapes de données n'écrivent jamais en brut. |
| `fk` | Seulement dans les champs de `create_table` : `{"name", "to", "on", "on_delete", "to_ty"}`, voir clés étrangères plus bas. |

## Tables

### create_table

```json
{"op": "create_table", "v": 1,
 "table": {"name": "gift_card", "scope": "tenant", "comment": "Prepaid cards",
  "fields": [
   {"column": "id", "ty": "i64", "nullable": false, "primary_key": true, "auto": true},
   {"column": "code", "ty": "string", "max_length": 40, "nullable": false},
   {"column": "balance_cents", "ty": "i64", "nullable": false, "default": "0"},
   {"column": "customer", "ty": "i64", "nullable": true,
    "fk": {"name": "gift_card_customer_fkey", "to": "customer", "on": "id", "on_delete": "set_null"}}]},
 "indexes": [{"name": "gift_card_code_key", "columns": ["code"], "unique": true},
             {"name": "gift_card_customer_idx", "columns": ["customer"]}],
 "checks": [{"name": "gift_card_balance_ok", "column": "balance_cents", "min": 0}]}
```

`"schema": "data_warehouse"` à côté de `name` met la table dans une autre base (Postgres : un schéma) par son nom logique ; voir [tables dans une autre base de données](migrations-v2.md#tables-dans-une-autre-base-de-données). `indexes` et `checks` ont les mêmes formes que `add_index` et `add_check` plus bas. Une FK demande un index dont les
premières colonnes sont celles de la FK (`MV2-E012`). L'annulation supprime la table avec ses lignes.

### drop_table

```json
{"op": "drop_table", "v": 1, "table": "product_image",
 "was": {"name": "product_image", "scope": "tenant",
  "columns": [{"column": "id", "ty": "i64", "nullable": false, "primary_key": true, "auto": true},
              {"column": "product", "ty": "i64", "nullable": false},
              {"column": "url", "ty": "string", "max_length": 255, "nullable": false}],
  "fks": [{"name": "product_image_product_fkey", "columns": ["product"], "to": "product", "on": ["id"]}],
  "pg_pkey": "product_image_pkey", "pg_sequence": "product_image_id_seq"}}
```

`was` doit être égal à la table telle que les fichiers précédents l'ont construite, jusqu'aux noms de clé et de séquence PostgreSQL ; laissez donc
`make` écrire cette opération (supprimez le modèle, lancez `make`) et ne copiez rien à la main. Aucune FK ne doit encore pointer vers la table
(supprimez-la d'abord). L'annulation la recrée vide et demande `--accept-data-loss`.

### rename_table

```json
{"op": "rename_table", "v": 1, "from": "coupon", "to": "discount"}
```

Quand une table part et qu'une autre partageant une colonne arrive, `make` refuse tant que vous ne dites pas laquelle
des deux : `make --rename coupon:discount` écrit cette opération et garde les lignes, `--no-rename` écrit `drop_table` et
`create_table`. Les FK qui pointent vers la table la suivent. Sur PostgreSQL, la séquence associée est renommée ; les
contraintes de clé primaire, unique, check et FK gardent leurs anciens noms, et `make` les garde aussi.

### move_table

```json
{"op": "move_table", "v": 2, "table": "facts", "from": null, "to": "data_warehouse"}
```

Déplace une table entre schémas logiques ; `null` est la base propre du tenant. `from` doit être l'endroit où se trouve la table. Les lignes, clés, index et FK suivent. MySQL exécute `RENAME TABLE` (sa propre unité, donc une exécution interrompue reprend par sonde) ; Postgres exécute `ALTER TABLE … SET SCHEMA`. SQLite la refuse (`MV2-E035`). C'est une opération contract, comme un renommage, et l'annulation échange `from` et `to`. Avant son exécution, le schéma cible est vérifié pour les noms que la table apporte (`MV2-E037`), et une table MySQL avec triggers est refusée : supprimez-les, déplacez, recréez-les.

### alter_table_comment

```json
{"op": "alter_table_comment", "v": 1, "table": "gift_card", "from": "Prepaid cards", "to": null}
```

`from` doit être le commentaire actuel (`null` s'il n'y en a pas).

## Colonnes

### add_column

```json
{"op": "add_column", "v": 1, "table": "product",
 "column": {"column": "price_cents", "ty": "i64", "nullable": false}, "fill": "0"}
```

Une colonne NOT NULL sur une table existante demande un `default` ou un `fill` (`MV2-E011`). `fill` est une valeur SQL écrite
dans les lignes existantes, et aucune valeur par défaut n'est laissée derrière. La colonne ne peut être ni clé primaire ni `auto`, et ne peut pas
porter de `fk` : ajoutez la colonne, un index dessus, puis `add_fk`.

### drop_column

```json
{"op": "drop_column", "v": 1, "table": "customer", "column": "full_name",
 "was": {"column": "full_name", "ty": "string", "max_length": 200, "nullable": false},
 "restore": "archive"}
```

`was` doit être égal à la colonne dans l'état. Supprimez d'abord sa FK. Une colonne de clé primaire ne peut pas être supprimée. `restore`
vaut `"archive"` ou est omis. Avec `"archive"`, l'exécution vers l'avant copie la clé et les valeurs dans une table nommée
`__rustango_archive_<hash>`, et l'annulation rajoute la colonne et la remplit, même pour une colonne NOT NULL sans
valeur par défaut. Une archive de plus de 256 Mio demande `apply --accept-archive-size`. L'archive demande une clé primaire d'une seule colonne.
`make` n'écrit pas `restore` : ajoutez-le à la main.

### rename_column

```json
{"op": "rename_column", "v": 1, "table": "product", "from": "title", "to": "name"}
```

`make` l'écrit quand vous passez `--rename product.title:name`. Un CHECK qui nomme la colonne le bloque
(`MV2-E3959`) : écrivez `drop_check` avant et `add_check` avec le nouveau texte après.

### alter_column

```json
{"op": "alter_column", "v": 1, "table": "orders", "column": "total",
 "changes": {"ty": {"from": "f64", "to": "decimal"}}}
```

`changes` contient n'importe lesquels de `ty`, `nullable`, `default`, `portable_default`, `max_length`, `comment`,
`case_insensitive` et `sealed`, chacun sous la forme `{"from": ..., "to": ...}`. Chaque `from` doit correspondre à l'état. Changer
`primary_key`, `auto` ou `generated_as` n'est pas pris en charge, et un changement de type sous une FK est refusé
(`MV2-E3780`) : supprimez la FK avant et ajoutez-la après. `using` et `using_down` ne sont pas activés.

## Index et checks

### add_index

```json
{"op": "add_index", "v": 1, "table": "post", "name": "post_title_trgm", "columns": ["title"],
 "method": "gin", "skipped_on": ["mysql", "sqlite"]}
```

Les clés de l'index se placent à côté de `op` et `table` : `name`, `columns`, et éventuellement `unique`, `method` (par défaut
`btree`), `where` (un index partiel), `include`, `constraint` (une contrainte UNIQUE, pas seulement un index),
`skipped_on` et `concurrently`. `skipped_on` liste les backends qui ne savent pas construire l'index ; le rendu, la sonde et le drift
l'ignorent là, et un backend qui ne peut pas le construire sans être listé est une erreur. Sur PostgreSQL, un index sur une
table existante est construit `CONCURRENTLY` sauf si vous écrivez `"concurrently": false`.

### drop_index

```json
{"op": "drop_index", "v": 1, "table": "product_image", "name": "product_image_product_idx",
 "was": {"name": "product_image_product_idx", "columns": ["product"]}}
```

`was` est l'index tel qu'il est. Un index qui est le seul à couvrir une FK ne peut pas être supprimé : supprimez d'abord la
FK. `concurrently` fonctionne comme pour `add_index`.

### rename_index

```json
{"op": "rename_index", "v": 1, "table": "post", "from": "post_title_idx", "to": "post_name_idx"}
```

### add_check

```json
{"op": "add_check", "v": 1, "table": "stock_level", "name": "stock_qty_nonneg", "expr": "qty >= 0"}
```

Soit `expr` (du SQL, exécuté tel quel sur chaque backend), soit `column` avec `min` et/ou `max` (entiers, entre guillemets selon le
backend). Sur SQLite, un check est ajouté en reconstruisant la table.

### drop_check

```json
{"op": "drop_check", "v": 1, "table": "stock_level", "name": "stock_qty_nonneg", "was": "qty >= 0"}
```

`was` est la chaîne SQL, ou `{"column": "qty", "min": 0}` pour une plage.

## Clés étrangères

Une FK est `{"name", "to", "on", "on_delete", "to_ty"}` : `to` et `on` sont la table cible et sa colonne primaire ou unique ;
`on_delete` vaut `no_action` (par défaut), `restrict`, `cascade`, `set_null` ou `set_default` ; `to_ty` est
le type de la colonne cible, nécessaire seulement pour une cible qui est une table du framework. Une table de tenant ne peut pas pointer vers une
table du registre (`MV2-E030`). Sur PostgreSQL, ajouter une FK à une table existante s'exécute d'abord en `NOT VALID`, puis la
valide dans sa propre étape ; sur SQLite, la table est reconstruite.

### add_fk

```json
{"op": "add_fk", "v": 1, "table": "product", "column": "supplier",
 "fk": {"name": "product_supplier_fkey", "to": "supplier", "on": "id"}}
```

La colonne et un index commençant par elle doivent exister. La cible de la FK doit être une clé primaire ou unique du même
type.

### drop_fk

```json
{"op": "drop_fk", "v": 1, "table": "product", "column": "supplier",
 "was": {"name": "product_supplier_fkey", "to": "supplier", "on": "id"}}
```

### add_composite_fk et drop_composite_fk

```json
{"op": "add_composite_fk", "v": 1, "table": "line",
 "fk": {"name": "line_parent_fkey", "columns": ["pa", "pb"], "to": "parent", "on": ["a", "b"]}}
```

`drop_composite_fk` prend `table` et `was`, le même objet. L'annulation d'un `drop_table` d'une table avec une FK
composite n'est pas activée.

## Opérations SQL

### raw_sql

```json
{"op": "raw_sql", "v": 1, "id": "stock_totals_view",
 "up":   {"any": "CREATE VIEW stock_totals AS SELECT product, SUM(qty) AS total_qty FROM stock_level GROUP BY product"},
 "down": {"any": "DROP VIEW stock_totals"},
 "state": [],
 "tx": "autocommit",
 "probe": {"sql": {
   "postgres": "SELECT 1 FROM pg_views WHERE viewname = 'stock_totals'",
   "mysql": "SELECT 1 FROM information_schema.views WHERE table_schema = DATABASE() AND table_name = 'stock_totals'",
   "sqlite": "SELECT 1 FROM sqlite_master WHERE type = 'view' AND name = 'stock_totals'"}}}
```

| Clé | Signification |
|---|---|
| `id` | Un nom pour l'opération. |
| `up`, `down` | Une instruction par backend : `postgres`, `mysql`, `sqlite`, ou `any`. Un texte est une chaîne, ou une liste de lignes jointes par des retours à la ligne. Un backend avec `null` ou sans entrée n'exécute rien. L'annulation exécute `down` ; sans `down` pour chaque backend où `up` a tourné, l'annulation est bloquée. |
| `state` | Obligatoire. Les opérations de schéma que le SQL réalise (`add_index`, `create_table`, ...), pour que le replay et `check --drift` les connaissent. `[]` quand le SQL ne change aucune table, colonne, index, check ni FK. L'annulation les inverse. |
| `tx` | `"autocommit"` exécute l'instruction hors de la transaction de la migration. |
| `probe` | Obligatoire avec `tx: "autocommit"`. Voir plus bas. |

Chaque opération est une instruction : un `;` dans des guillemets, des commentaires, des corps `$$` et le corps
`BEGIN ... END` d'un trigger (SQLite, MySQL) ne compte pas. `PRAGMA` est refusé, sauf le `PRAGMA defer_foreign_keys` de
SQLite dans une transaction. Dans une transaction, `BEGIN`, `COMMIT`, `ROLLBACK`, `SET` et `USE` sont refusés ; ce qui
se termine avec l'unité est permis : `SET LOCAL`, `SET CONSTRAINTS` et `SET TRANSACTION` de PostgreSQL, variables
utilisateur MySQL (`SET @x`) et tables temporaires. Sur MySQL, tout le reste que MySQL valide de lui-même (`CREATE`,
`ALTER`, `DROP`, ...) est refusé : marquez-les `autocommit`. Le SQL d'un fichier de tenant ne peut pas nommer un autre schéma (`MV2-E031`).

**Ce que signifie une sonde.** Une instruction autocommit valide d'elle-même, donc une exécution qui meurt à ce moment laisse la
base dans un état inconnu. À l'exécution suivante, le moteur demande à la sonde si l'effet de l'instruction est présent :

- `{"sql": {...}}` : votre requête, une par backend. **Une ligne en retour signifie fait** ; pas de ligne signifie que l'instruction n'a pas
  eu lieu, donc elle s'exécute de nouveau. (Le moteur compte les lignes de votre requête comme une sous-requête.)
- `{"idempotent": true}` : l'instruction peut s'exécuter deux fois sans danger, donc elle s'exécute simplement de nouveau.
- `"state"` : compare la base aux opérations de `state`. Toutes présentes signifie fait, aucune présente signifie réexécuter,
  un mélange est refusé avec la liste des différences. Demande un `state` non vide.

`tx: "autocommit"` appartient à l'opération, pas à un backend, donc il s'applique sur chaque backend pour lequel l'opération a du SQL, et
chacun a besoin d'une sonde : écrivez la sonde `sql` pour tous, ou utilisez `idempotent` ou `state`. Sans elle,
l'opération ne peut pas être rendue, avec `MV2-E019`.

### state_only

```json
{"op": "state_only", "v": 1, "reason": "the index was built by hand on every server",
 "ops": [{"op": "add_index", "v": 1, "table": "post", "name": "post_slug_idx", "columns": ["slug"]}]}
```

Enregistre des opérations de schéma dans l'état et n'exécute aucun SQL. Les `ops` ne sont que des opérations de schéma (ni `raw_sql`, ni `state_only`).
La base doit déjà correspondre, sinon `check --drift` le signale. L'annulation n'exécute rien non plus.

## Opérations de données

### data_sql

```json
{"op": "data_sql", "v": 1, "id": "fill_slug_v1",
 "tables": {"read": ["post"], "write": ["post.slug"]},
 "up": {"any": "UPDATE {{t:post}} SET {{c:slug}} = LOWER({{c:title}}) WHERE {{c:slug}} IS NULL AND {{batch_range}}"},
 "down": {"any": "UPDATE {{t:post}} SET {{c:slug}} = NULL"},
 "batch": {"table": "post", "key": "id", "size": 1000}}
```

| Clé | Signification |
|---|---|
| `id` | Le nom de l'étape. |
| `tables` | `read` et `write` (`table` ou `table.column`). Le SQL ne peut nommer que celles-ci. |
| `up` | Une instruction par backend, ou `any`. `{{t:table}}` et `{{c:column}}` sont des noms entre guillemets vérifiés par rapport à `tables` ; `{{?}}` est la valeur suivante de `binds`. |
| `binds`, `down_binds` | `[{"ty": "string", "value": "x"}]` : les valeurs de `{{?}}`, typées par un jeton de type de colonne. |
| `down` | SQL comme `up`, `{"noop": "<why>"}` ou `{"irreversible": "<why>"}`. Un `noop` passe `check` seulement quand le même fichier crée la table ou la colonne que l'opération écrit ; sinon `MV2-E028`. |
| `batch` | `{"table", "key", "size"}`, plus `sleep_ms` et `max_batches_per_run` facultatifs. L'instruction doit contenir `{{batch_range}}` là où les lignes sont choisies. Les règles de `key` sont sur la page [étapes de données](migrations-v2-data-steps.md). |
| `restores` | Entrées (`table`, `table.column`) que `down` remet, de sorte qu'un drop ultérieur de celles-ci s'annule sans `--accept-data-loss`. |
| `on_fresh` | `"run"` (par défaut) ou `"skip"`. |

### data_rust

```json
{"op": "data_rust", "v": 1, "id": "recompute_totals_v1",
 "tables": {"read": ["orders", "order_line"], "write": ["orders.total"]},
 "down": "rust",
 "batch": {"table": "orders", "key": "id", "size": 10},
 "undo": true}
```

Les mêmes clés que `data_sql` sans `up`, `binds` ni `down_binds` : le code est le `#[data_step]` portant cet `id`,
`down` vaut `"rust"`, `{"noop": ...}` ou `{"irreversible": ...}`, et `undo` enregistre les changements pour l'annulation. Voir
[étapes de données en Rust](migrations-v2-data-steps.md).

## Opérations d'adopt

### adopt_table

```json
{"op": "adopt_table", "v": 1,
 "table": {"name": "gift_card", "scope": "tenant",
  "fields": [{"column": "id", "ty": "i64", "nullable": false, "primary_key": true, "auto": true},
             {"column": "code", "ty": "string", "max_length": 40, "nullable": false}]},
 "indexes": [{"name": "gift_card_code_key", "columns": ["code"], "unique": true, "constraint": true}]}
```

Les mêmes clés que `create_table`. Si la table existe, elle est vérifiée par rapport à cette définition et aucun DDL ne s'exécute ; si
elle n'existe pas, elle est créée. Voir [adopter une table créée à la main](migrations-v2-adopt.md).

### adopt_column

```json
{"op": "adopt_column", "v": 1, "table": "customer",
 "column": {"column": "phone", "ty": "string", "max_length": 30, "nullable": true},
 "indexes": [{"name": "customer_phone_idx", "columns": ["phone"]}]}
```

Pareil pour une colonne et les index qui la portent : chacun est vérifié s'il existe et créé s'il manque. La colonne
ne peut pas porter de `fk` ; ajoutez-en une avec `add_fk`.

## Opérations du framework et d'extension

### create_extension

```json
{"op": "create_extension", "v": 1, "name": "citext", "skipped_on": ["mysql", "sqlite"]}
```

PostgreSQL seulement : sur un autre backend, il faut `skipped_on`, sinon ce backend échoue avec `MV2-E010`. Elle exécute
`CREATE EXTENSION IF NOT EXISTS`. Avec tenancy, l'extension vit dans le schéma `extensions`, donc n'écrivez pas
`schema`. Une annulation au-delà d'elle est bloquée. `make` en écrit une pour `citext` dans un fichier
`every_database` quand une colonne insensible à la casse en a besoin pour la première fois. `check --drift` signale une
extension de l'état absente de PostgreSQL. Avec des tenants en mode schéma, un `create_extension` dans un fichier
`tenant` installerait l'extension dans le schéma du premier tenant : `migrate` et la création d'un tenant le refusent
tant que l'extension n'est pas déjà dans `extensions`. Déclarez-la dans un fichier `every_database`.

### extern_table

```json
{"op": "extern_table", "v": 1, "table": "rustango_user", "owner": "system",
 "columns": [{"name": "id", "ty": "i64", "unique": true}]}
```

Déclare une table que cette chaîne ne possède pas, pour qu'une FK puisse pointer vers elle et que `data_sql` puisse la nommer. `columns` liste les
colonnes que vous utilisez (`unique: true` quand une FK la vise) et `unique_sets` liste les clés uniques sur plusieurs colonnes. `owner` vaut
`system` pour les tables du framework, que `make` déclare pour vous. Un fichier peut écrire des lignes d'une telle table mais pas la
créer, la modifier, la supprimer ni la renommer (`MV2-E034`).

Besoin plus tard d'une autre colonne de la même table ? Écrivez un second `extern_table` avec cette seule colonne ; `make` fait de même.
Il ne fait qu'ajouter. S'il donne un autre type à une colonne connue, ou un autre `schema` ou `owner` à la table, le fichier est refusé.

## Opérations non activées

`alter_check`, `rename_constraint`, `add_exclusion`, `drop_exclusion`, `create_m2m`, `drop_m2m` et `verify` sont
nommées dans le format mais refusées aujourd'hui (`MV2-E004`), de même que `verify` sur une opération de données. Une table de jonction plusieurs-à-plusieurs est un
`create_table` ordinaire. Un checkpoint de squash ou d'adopt est écrit par `squash` et `adopt` ; n'en écrivez pas à la main.
