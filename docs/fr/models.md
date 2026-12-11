# Modèles

Un modèle est une struct Rust qui correspond à une table de base de données. Ajoutez `#[derive(Model)]`,
annotez les champs, et **Rustango** génère le schéma, un point d'entrée de requête type-safe,
et les méthodes `save`/`find`/`delete` — un modèle façon Active Record,
avec le compilateur qui vérifie vos colonnes. Ceci est la référence de **déclaration** :
chaque type de champ, chaque option de clé primaire, et chaque
attribut `#[rustango(...)]`. Pour *interroger* les modèles une fois déclarés, voir
le [cookbook ORM](orm.md).

[![Models in Rustango: a #[derive(Model)] struct maps Rust field types to per-dialect columns, the primary key can be an auto-increment Auto<i64> or a custom application-assigned key, and the derive generates SCHEMA + objects() + save/find](../img/models.png)](../img/models.png)

> **Nouveau sur un terme ici ?** *modèle*, *clé primaire*, *clé étrangère*, *migration*,
> *nullable* — voir le [glossaire](glossary.md).

> **Source :** `rustango::Model` (`#[derive(Model)]`), `rustango::core`
> (le trait `Model`, `ModelSchema`, `FieldType`, `Auto`, `ForeignKey`), et les
> correspondances de types par dialecte dans `rustango::sql::{dialect, mysql, sqlite}` — toujours
> compilées (choisissez une feature de backend : `postgres` / `mysql` / `sqlite`).
>
> **Version exécutable :** les allers-retours de types de champs, la PK personnalisée, et les
> extraits SCHEMA sont copiés depuis
> [`models_doc.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/models_doc.rs)
> (`cargo test -p rustango --features sqlite --test models_doc`).

## Table des matières

- [Anatomie d'un modèle](#anatomie-dun-modèle)
- [Types de champs](#types-de-champs) · [Types spécifiques à PostgreSQL](#types-spécifiques-à-postgresql)
- [Clés primaires](#clés-primaires) — [PK personnalisées](#clés-primaires-personnalisées) · [composites](#clés-primaires-composites)
- [Relations](#relations)
- [Attributs de champ courants](#attributs-de-champ-courants)
- [Index et contraintes](#index-et-contraintes)
- [Attributs de modèle courants](#attributs-de-modèle-courants)
- [L'API générée](#lapi-générée) — [save vs insert](#save-vs-insert)
- [Référence complète des attributs](#référence-complète-des-attributs)
- [Voir aussi](#voir-aussi)

---

## Anatomie d'un modèle

```rust
use rustango::{Auto, Model};
use chrono::{DateTime, Utc};

#[derive(Model, Clone, Debug)]
#[rustango(table = "posts", display = "title")]   // model-level attributes
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,                            // field-level attributes

    #[rustango(max_length = 200)]
    pub title: String,

    pub body: String,

    #[rustango(fk = "authors", on = "id")]
    pub author_id: i64,

    #[rustango(auto_now_add)]
    pub created_at: Auto<DateTime<Utc>>,
}
```

À partir de cette seule déclaration, le derive génère :

- le **schéma** (`Post::SCHEMA` — nom de la table, colonnes, types, la PK) que
  les migrations et l'admin lisent ;
- un point d'entrée de requête, **`Post::objects()`**, retournant un `QuerySet<Post>` ;
- des **constantes de champ typées** (`Post::title`, `Post::author_id`) pour des
  filtres vérifiés à la compilation — `Post::objects().where_(Post::author_id.eq(42))` ;
- des méthodes de ligne — **`save`**, **`find`**, **`delete`**, et plus (voir
  [l'API générée](#lapi-générée)).

Le nom de la table prend par défaut le nom du modèle si vous omettez `table` ; les noms de colonnes
prennent par défaut le nom du champ en snake_case sauf si vous définissez `column`.

---

## Types de champs

Le type Rust du champ déterminele type de colonne en base de données. Rustango fait correspondre chaque
type par dialecte, si bien que le même modèle fonctionne sur PostgreSQL, MySQL et SQLite :

| Type Rust | PostgreSQL | MySQL | SQLite |
|---|---|---|---|
| `i16` | `SMALLINT` | `SMALLINT` | `INTEGER` |
| `i32` | `INTEGER` | `INT` | `INTEGER` |
| `i64` | `BIGINT` | `BIGINT` | `INTEGER` |
| `f32` | `REAL` | `FLOAT` | `REAL` |
| `f64` | `DOUBLE PRECISION` | `DOUBLE` | `REAL` |
| `bool` | `BOOLEAN` | `TINYINT(1)` | `INTEGER` (0/1) |
| `String` | `TEXT` | `LONGTEXT` | `TEXT` |
| `String` + `max_length = N` | `VARCHAR(N)` | `VARCHAR(N)` | `TEXT` |
| `chrono::DateTime<Utc>` | `TIMESTAMPTZ` | `DATETIME(6)` | `TEXT` (ISO-8601) |
| `chrono::NaiveDate` | `DATE` | `DATE` | `TEXT` |
| `chrono::NaiveTime` | `TIME` | `TIME(6)` | `TEXT` |
| `uuid::Uuid` | `UUID` | `CHAR(36)` | `TEXT` |
| `serde_json::Value` | `JSONB` | `JSON` | `TEXT` |
| `rust_decimal::Decimal` | `NUMERIC` | `DECIMAL(65,28)` | `NUMERIC` |
| `Decimal` + `max_digits = P, decimal_places = S` | `NUMERIC(P,S)` | `DECIMAL(P,S)` | `NUMERIC(P,S)` |
| `Vec<u8>` | `BYTEA` | `LONGBLOB` | `BLOB` |
| `Option<T>` | `T NULL` | `T NULL` | `T` (nullable) |

`Option<T>` est le moyen de rendre une colonne **nullable** — un champ non-`Option` est
`NOT NULL`. Tous ces types font l'aller-retour via `save` → `find`, vérifié de bout
en bout :

```rust
#[derive(Model, Debug, Clone)]
#[rustango(table = "gadget")]
pub struct Gadget {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 100)]
    pub name: String,
    pub qty: i64,
    pub active: bool,
    pub note: Option<String>,        // nullable
    pub made_at: DateTime<Utc>,
    pub meta: serde_json::Value,     // JSON
}
```

> **Précision décimale.** Le `NUMERIC` de PostgreSQL est à précision arbitraire ; MySQL utilise
> `DECIMAL(65,28)` (toute valeur `rust_decimal` y tient) ; SQLite
> utilise l'affinité `NUMERIC`, qui garde environ 15 chiffres significatifs : une valeur
> plus longue (`12345678901234567.89`) est arrondie à l'écriture, sans erreur. Les zéros
> finaux sont aussi perdus : `12.50` est relu comme `12.5`, `100.00` comme `100`. MySQL relit
> de même : sa colonne complète à 28 décimales, que rustango retire. PostgreSQL garde l'échelle
> écrite ; formatez avec `round_dp` ou `{:.2}` là où les chiffres comptent. Pour des
> valeurs plus larges, utilisez PostgreSQL ou MySQL. Utilisez `rust_decimal::Decimal` pour l'argent, jamais `f64`.
>
> Un champ `Decimal` demande `rust_decimal` dans votre propre `Cargo.toml`
> (`rust_decimal = "1"`) : rustango ne le réexporte pas.
>
> **Échelle fixe.** `#[rustango(max_digits = 10, decimal_places = 2)]` donne la colonne
> ci-dessus et lit chaque valeur avec 2 décimales sur chaque backend : `12.5` se lit
> `12.50` dans `find`, `values`, `SUM`/`MIN`/`MAX` et le JSON. Une écriture avec plus
> de 2 décimales ou plus de 8 chiffres entiers est refusée, pas arrondie. Mettez les
> deux ou aucun ; `max_digits` va de 1 à 28. Les changer est une migration.

### Types spécifiques à PostgreSQL

Ceux-ci correspondent à des types de colonnes natifs de PostgreSQL et n'ont **aucun équivalent
MySQL/SQLite** — le générateur de migrations émet `TEXT` sur ces backends pour rester valide, mais
lire/écrire ces types provoque une erreur à l'exécution sur ces backends. Ne les utilisez que dans
des déploiements PostgreSQL :

| Type Rust | PostgreSQL | Notes |
|---|---|---|
| `Array<T>` | `text[]` / `integer[]` / `bigint[]` | tableaux natifs |
| `Range<T>` | `int4range` / `int8range` / `numrange` / `daterange` / `tstzrange` | types de plage |
| `HStore` | `hstore` | map plate chaîne→chaîne (nécessite l'extension) |
| `Vector` + `#[rustango(vector(dims = N))]` | `vector(N)` | embeddings pgvector |
| `Point` + `#[rustango(geometry(srid = N))]` | `geometry(Point, N)` | PostGIS |

---

## Clés primaires

Marquez un champ `#[rustango(primary_key)]`. Un modèle sans clé primaire compile
quand même et peut être interrogé, mais le derive omet toutes les méthodes de ligne
basées sur la PK (`save`, `find`, `delete`, `refresh_from_db`, …).

La PK **par défaut et la plus courante** est un entier 64 bits auto-incrémenté,
déclaré comme `Auto<i64>` :

```rust
#[rustango(primary_key)]
pub id: Auto<i64>,
```

**Sémantique de `Auto<T>`.** Un champ `Auto<T>` est soit `Unset` (la valeur que la base de données
assignera) soit `Set(v)`. À l'insertion, une PK `Unset` est omise de la liste des colonnes
pour que la base de données la génère, puis la valeur est relue (`RETURNING` sur
PostgreSQL/SQLite, `LAST_INSERT_ID()` sur MySQL) et stockée sur votre struct :

```rust
let mut g = Gadget { id: Auto::default(), /* … */ };   // Unset
g.save(&pool).await?;                              // DB assigns the id
let new_id = g.id.get().copied().unwrap();             // now populated
```

Les types internes de `Auto<T>` pris en charge sont `i32`, `i64`, `Uuid` et
`DateTime<Utc>` (la base de données le remplit avec l'heure courante, comme pour le
champ `auto_now_add` ci-dessus).

### Clés primaires personnalisées

La PK n'a pas besoin d'être un entier auto-incrémenté. Tout type qui correspond à une
colonne peut être la PK ; vous assignez la valeur vous-même :

| Déclaration de PK | Type de colonne | Qui l'assigne |
|---|---|---|
| `Auto<i64>` *(par défaut)* | `BIGSERIAL` / `BIGINT AUTO_INCREMENT` / `INTEGER … AUTOINCREMENT` | la base de données |
| `Auto<i32>` | `SERIAL` / `INT AUTO_INCREMENT` / `INTEGER …` | la base de données |
| `Auto<Uuid>` + `auto_uuid` | `UUID` | côté Rust (`uuid v4`) |
| `Auto<Uuid>` + `default_uuid_v7` | `UUID` | côté Rust (`uuid v7` triable) |
| `String` + `primary_key` | `VARCHAR(N)` / `TEXT` | vous (l'application) |
| `Uuid` + `primary_key` | `UUID` / `CHAR(36)` / `TEXT` | vous (l'application) |
| `i64` / `i32` + `primary_key` | `BIGINT` / `INTEGER` | vous (l'application) |

Une **clé de chaîne naturelle** (par ex. un code de coupon) — notez que vous fournissez la valeur et
insérez avec [`insert`](#save-vs-insert), puisqu'il n'y a pas d'`Auto::Unset` pour que
`save` puisse le détecter :

```rust
#[derive(Model, Debug, Clone)]
#[rustango(table = "coupon")]
pub struct Coupon {
    #[rustango(primary_key, max_length = 32)]
    pub code: String,        // you assign this
    pub discount: i64,
}

let c = Coupon { code: "SAVE10".into(), discount: 10 };
c.insert(&pool).await?;                       // explicit INSERT
let back = Coupon::find_or_fail("SAVE10".to_string(), &pool).await?;   // look up by the string PK
```

**Renommer la colonne de la PK** avec `column` (le champ Rust reste `number`, la colonne
SQL est `account_no`) :

```rust
#[rustango(primary_key, column = "account_no")]
pub number: i64,
```

```rust
// Introspect it via the schema:
let pk = Account::SCHEMA.primary_key().unwrap();
assert_eq!(pk.name, "number");        // Rust field
assert_eq!(pk.column, "account_no");  // SQL column
```

**Les clés primaires UUID** génèrent la valeur côté Rust : `auto_uuid` donne un v4
aléatoire, `default_uuid_v7` un v7 triable dans le temps (meilleure localité d'index) :

```rust
#[rustango(primary_key, auto_uuid)]
pub id: Auto<uuid::Uuid>,
```

Un `INSERT` brut qui omet une colonne `auto_uuid` reçoit le `DEFAULT` de la base : un v4 sur Postgres et
SQLite, mais le `UUID()` de MySQL est un v1 (basé sur l'heure et l'hôte). Tout comme les valeurs qu'une
migration MySQL remplit en ajoutant une telle colonne. `default_uuid_v7` génère les ids en Rust, sur chaque backend.

### Clés primaires composites

Les clés primaires multi-colonnes natives ne sont **pas prises en charge** — exactement un champ peut être
`primary_key`. Le motif fourni est une PK `Auto<i64>` substitutive plus une
contrainte d'unicité composite déclarée, ce qui est équivalent à un index :

```rust
#[derive(Model)]
#[rustango(table = "line_item", unique_together = "invoice_id, line_no")]
pub struct LineItem {
    #[rustango(primary_key)]
    pub id: Auto<i64>,        // surrogate PK
    pub invoice_id: i64,
    pub line_no: i32,         // (invoice_id, line_no) is unique together
}
```

Recherchez les lignes avec `.where_(LineItem::invoice_id.eq(..)).where_(LineItem::line_no.eq(..))`.

---

## Relations

Une colonne de clé étrangère porte le nom de son champ, sans suffixe ajouté. Un champ simple
`author_id: i64` donne la colonne `author_id` ; un champ typé
`author: ForeignKey<Author>` donne la colonne `author` :

```rust
use rustango::sql::ForeignKey; // not in the prelude

// Plain FK column — store the parent's id:
#[rustango(fk = "authors", on = "id")]
pub author_id: i64,

// Typed FK — lazy-loads the parent on demand. The column is `author`:
pub author: ForeignKey<Author>,
```

Utilisez le nom de la colonne partout où vous nommez des colonnes, par exemple
`unique_together = "author, slug"` pour le champ typé. Mettez `column = "author_id"`
sur le champ si vous voulez le suffixe. Les querysets prennent le nom du champ : `filter("author", 1)`,
`order_by`, `distinct_on` (voir [Noms de champ et noms de colonne](orm.md#noms-de-champ-et-noms-de-colonne)).

`ForeignKey<T>` prend par défaut `i64` comme type de clé ; si la PK du parent est d'un
type différent, précisez-le : `ForeignKey<User, String>`. Pour pointer vers une
colonne unique autre que la PK, nommez-la en troisième paramètre, par son champ Rust :
`ForeignKey<Country, String, rustango::col!(Country::code)>`. Un modèle peut pointer vers lui-même :
`parent: Option<ForeignKey<Self>>` (ou son propre nom). Le un-à-un utilise
`#[rustango(o2o = "parent_table")]` ; le plusieurs-à-plusieurs est une table séparée — voir
[cookbook ORM → Plusieurs-à-plusieurs](orm.md#plusieurs-à-plusieurs). Chargez les lignes liées de manière anticipée avec
`select_related` (également dans le guide ORM).

---

## Attributs de champ courants

`#[rustango(...)]` sur un champ. Ceux que vous utiliserez constamment :

| Attribut | Exemple | Effet |
|---|---|---|
| `primary_key` | `#[rustango(primary_key)]` | marque la PK |
| `max_length = N` | `#[rustango(max_length = 200)]` | `VARCHAR(N)` + vérification de longueur à l'écriture |
| `max_digits = P, decimal_places = S` | `#[rustango(max_digits = 10, decimal_places = 2)]` | `NUMERIC(P,S)` sur un `Decimal`, lu à l'échelle `S`, refuse les chiffres en trop |
| `default = "…"` | `#[rustango(default = "'draft'")]` | valeur par défaut de la colonne en base (SQL brut : texte entre apostrophes, `'draft'` ; un mot nu ou une non-valeur numérique sur un champ numérique est une erreur de compilation) |
| `unique` | `#[rustango(unique)]` | contrainte d'unicité sur la colonne |
| `choices = "…"` | `#[rustango(choices = "draft:Draft, published:Published")]` | valeurs énumérées (`value:Label`) ; `<select>` de l'admin + validation |
| `text_enum` | `#[rustango(text_enum, max_length = 16)]` | le champ est une enum Rust stockée en texte ; voir [Champs enum](#champs-enum-stockés-en-texte) |
| `auto_now_add` | `#[rustango(auto_now_add)]` | réglé à l'heure actuelle à l'**insertion** (sur un `Auto<DateTime<Utc>>`) |
| `auto_now` | `#[rustango(auto_now)]` | réglé à l'heure actuelle à **chaque save** |
| `column = "…"` | `#[rustango(column = "account_no")]` | renomme la colonne SQL |
| `Option<T>` | `pub note: Option<String>` | colonne nullable (il n'y a pas d'attribut `null`) |
| `min` / `max` | `#[rustango(min = 0, max = 100)]` | validation de plage à l'écriture |
| `blank` / `editable` | `#[rustango(editable = false)]` | comportement formulaire/admin |
| `db_comment = "…"` | `#[rustango(db_comment = "cents")]` | COMMENT de colonne |

INSERT et UPDATE vérifient ces règles sur les valeurs littérales. Une valeur
`set_expr(F(..))` est calculée par la base, elle n'est donc pas vérifiée.

`choices`, `default`, `auto_now_add`, et la suppression logique ensemble (tous vérifiés) :

```rust
#[rustango(max_length = 20, default = "'draft'", choices = "draft:Draft, published:Published")]
pub status: String,
#[rustango(auto_now_add)]
pub created_at: Auto<DateTime<Utc>>,
#[rustango(soft_delete)]
pub deleted_at: Option<DateTime<Utc>>,
```

### Champs enum stockés en texte

Si le code se décide selon la valeur, utilisez une enum plutôt que `choices`.
Dérivez `TextEnum` sur une enum sans données et marquez le champ `text_enum` :

```rust
use rustango::core::TextEnum as _; // pour `.as_str()`

#[derive(rustango::TextEnum, Clone, Copy, Debug, PartialEq, Eq)]
#[text_enum(rename_all = "snake_case")] // aussi lowercase, kebab-case, SCREAMING_SNAKE_CASE
pub enum Status {
    Draft,
    #[text_enum(rename = "live", alias = "published", label = "Published")]
    Live,
}

#[derive(Model)]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(text_enum, max_length = 16, default = "'draft'")]
    pub status: Status,
    #[rustango(text_enum, max_length = 16)]
    pub review: Option<Status>,
}

let live = Post::objects().where_(Post::status.eq(Status::Live)).fetch(&pool).await?;
```

- La colonne est du texte simple (`VARCHAR(max_length)`) sur chaque backend.
  `max_length` est obligatoire et doit contenir la plus longue valeur stockée ;
  un `default` est un nom stocké entre apostrophes. Les deux sont vérifiés à la compilation.
- Le derive fournit aussi `Display`, `FromStr` et serde sous forme de la chaîne
  stockée. Ne dérivez pas serde en plus sur l'enum.
- Le formulaire admin, la validation des formulaires et l'`enum` OpenAPI proposent
  les noms stockés (`choices` vient des variantes). `choices`, `blank`, `citext` et
  `validators` sont refusés sur le champ.
- Une lecture refuse une valeur stockée qu'aucune variante ne nomme, exactement et
  en respectant la casse : la ligne échoue avec une erreur `ColumnDecode` dont la
  source est `UnknownVariant`. Une chaîne vide est une telle valeur, pas `None`. Un
  `alias` se lit comme sa variante ; un enregistrement réécrit le nom stocké.
- La collation par défaut de MySQL ignore la casse : un filtre y trouve `Draft`
  pour `draft`, puis la lecture de cette ligne échoue.
- Pour ajouter une variante à un système en production, livrez d'abord le code qui
  la lit, puis celui qui l'écrit dans une version suivante.

---

## Index et contraintes

Déclarés sur le **modèle** :

```rust
#[rustango(
    table = "posts",
    index("status, published_at"),                 // composite btree index
    unique_together = "author_id, slug",           // multi-column unique
    check(name = "qty_nonneg", expr = "qty >= 0"), // CHECK constraint
)]
```

- **`index(...)`** — un index btree par défaut ; choisissez une méthode pour PostgreSQL
  avec `index("body", method = "gin")` (aussi `gist`, `brin`, `hash`,
  `bloom`, `spgist`).
- **`unique_together` / `index_together`** — unicité / index non unique multi-colonnes.
- **Index partiels** — `unique_when(...)` / `index_when(...)` ajoutent une condition
  `WHERE`.
- **`check(name, expr)`** — une contrainte CHECK ; **`exclude(...)`** est une
  contrainte EXCLUDE de PostgreSQL.

---

## Attributs de modèle courants

`#[rustango(...)]` sur la struct :

| Attribut | Exemple | Effet |
|---|---|---|
| `table = "…"` | `table = "posts"` | nom de la table (par défaut le nom de la struct) |
| `display = "…"` | `display = "title"` | le champ affiché lorsqu'une ligne est référencée (libellés de FK, admin) |
| `app = "…"` | `app = "blog"` | regroupe le modèle sous une app |
| `default_order = "…"` | `default_order = "-created_at"` | tri par défaut pour les requêtes |
| `default_permissions` | `default_permissions = "add, change"` | quelles auto-permissions créer |
| `soft_delete` *(champ)* | `#[rustango(soft_delete)] deleted_at: Option<…>` | active la suppression logique (marquer, pas supprimer) |
| `audit(track = "…")` | `audit(track = "title, status")` | enregistre l'historique des modifications par ligne |
| `scope = "…"` | `scope = "tenant"` | portée multi-tenant (registre vs tenant) |
| `admin(...)` | `admin(list_display = "…")` | configuration de l'UI admin — voir [l'admin](admin.md) |

---

## L'API générée

`#[derive(Model)]` implémente le trait `Model` (`Post::SCHEMA`) et génère :

- **`Post::objects()`** → un `QuerySet<Post>` pour filtrer,
  ordonner et récupérer (le [cookbook ORM](orm.md) couvre l'API de requête).
- **Des constantes de champ typées** — `Post::title`, `Post::author_id` — utilisées dans
  `.where_(Post::author_id.eq(42))` pour des filtres vérifiés à la compilation.
- **Des écrivains (writers)** — `save` (INSERT ou UPDATE), `insert`
  (insertion explicite), `save_if` et `delete`, avec leurs formes `_on` / `_tx`,
  tous avec `rustango::sql::Pool` sur chaque backend. Ce sont des méthodes inhérentes.
- **Des raccourcis**, sur des traits de `rustango::prelude` (`use rustango::prelude::*;`) :
  - `ModelShortcuts`, chaque modèle : `all`, `count`, `exists`, `first`,
    `paginate`, `bulk_insert`, `bulk_upsert` …
  - `PkShortcuts`, les modèles avec une clé primaire : `find(pk, &pool)` → `Option<Self>` ;
    `find_or_fail(pk, &pool)` → `Self` (erreur si absent) ; `find_many(pks, &pool)` ;
    `find_or_insert(...)` ; `refresh_from_db` ; `save_partial(&["title"], &pool)`
    (met à jour seulement certaines colonnes) …
  - `SoftDeleteShortcuts`, si la suppression logique est activée : `soft_delete`,
    `restore`, `force_delete` ; voir aussi `QuerySet::active()` / `with_trashed()` / `only_trashed()`.

  Un champ ou votre propre méthode du même nom l'emporte : avec un champ `count`,
  `Post::count` est la colonne et `<Post as ModelShortcuts>::count(&pool)` le raccourci.

### save vs insert

Ceci embrouille souvent les gens, il vaut donc la peine de le dire clairement :

| Méthode | Comportement |
|---|---|
| `save(&mut self, &pool)` | **INSERT** si la PK `Auto` est `Unset`, sinon **UPDATE** |
| `insert(&mut self, &pool)` (`&self` sans champ `Auto`) | toujours **INSERT** |

Pour la PK `Auto<i64>` par défaut, `save` fait ce qu'il faut automatiquement.
Pour une **PK assignée par l'application** (un `String`/`Uuid` que vous définissez vous-même), il n'y a
pas d'état `Unset` — `save` ferait donc un UPDATE sur une ligne (peut-être inexistante).
Utilisez **`insert`** pour insérer une ligne toute neuve avec une PK personnalisée (vérifié dans le
test associé).

---

## Référence complète des attributs

Chaque clé `#[rustango(...)]` acceptée par le derive. Les plus courantes sont couvertes
ci-dessus ; voici la liste complète, y compris les avancées/spécifiques à PostgreSQL.

### Au niveau du modèle (sur la struct)

| Attribut | Valeur | Effet |
|---|---|---|
| `table` | `"name"` | nom de la table |
| `display` | `"field"` | libellé humain pour une ligne |
| `app` | `"name"` | regroupement par app |
| `default_order` | `"-field"` | tri par défaut |
| `default_permissions` | `"add, change, delete, view"` | auto-permissions à créer |
| `default_related_name` | `"posts"` | nom de l'accesseur inverse sur le parent |
| `base_manager_name` | `"all_objects"` | nom du manager de base (non filtré) |
| `manager_fn` | `"published"` | ajoute un accesseur de manager en plus de `objects()` |
| `get_latest_by` | `"created_at"` | colonne par défaut pour `latest()`/`earliest()` |
| `order_with_respect_to` | `"parent"` | ordre des lignes enfants relatif au parent |
| `index(...)` | `"cols"`, then `unique`, `name`, `method` | index secondaire (btree/gin/gist/brin/hash/bloom/spgist) |
| `unique_together` | `"a, b"` | contrainte d'unicité composite |
| `index_together` | `"a, b"` | index composite non unique |
| `unique_when(...)` / `index_when(...)` | colonnes + `condition` | index partiel (conditionnel) |
| `check(...)` | `name`, `expr` | contrainte CHECK |
| `exclude(...)` | spécification d'opérateur | contrainte EXCLUDE de PostgreSQL |
| `audit(track = "…")` | liste de champs | historique des modifications par ligne |
| `scope` | `"tenant"` / `"registry"` | portée multi-tenant |
| `proxy` | indicateur | modèle proxy (partage la table d'un autre) |
| `temporary` | indicateur | une table temporaire sur une connexion ; son `table` doit commencer par `tmp_` (voir [tables temporaires](orm.md#tables-temporaires)) |
| `access` | `"open"` / `"admin_only"` / `"never"` | quelles surfaces génériques peuvent servir la table : toutes (admin, ViewSet, vue de template), l'admin seul, ou aucune |
| `global_scope(name, apply = fn)` | nom + fonction | filtre appliqué automatiquement aux querysets et aux raccourcis, pas aux méthodes d'instance indexées par PK ni à `truncate` |
| `through(...)` | spécification de relation | accesseur de relation « through » personnalisé |
| `reverse_has(...)` / `generic_has(...)` | spécification de relation | accesseur has-many inverse / FK générique inverse |
| `required_db_features` / `required_db_vendor` | liste / fournisseur | contraintes de validation de déploiement |
| `db_table_comment` | `"…"` | COMMENT de table (Postgres, MySQL ; SQLite n'en a pas) |
| `admin(...)` | options admin | configuration de l'UI admin (voir [admin.md](admin.md)) |
| `fk_composite(...)` / `generic_fk(...)` | spécification | FK composite / FK générique (content-type) |
| `m2m(...)` / `generic_m2m(...)` | spécification | relation plusieurs-à-plusieurs / plusieurs-à-plusieurs générique |
| `managed` | `true` / `false` | `false` = la table vous appartient ; les migrations l'ignorent |
| `schema` | `"other_db"` | la table est dans une autre base (MySQL) ou un schéma sur le même serveur ; les requêtes la nomment `other_db.table`. Avec `[tenancy.schema_aliases]`, c'est un nom logique que chaque tenant résout ; voir [Tables dans une autre base de données](#tables-dans-une-autre-base-de-données) |
| `view` | indicateur | le modèle lit une vue de la base |
| `permissions` | indicateur / `true` / `false` | active (ou désactive) les permissions générées |
| `extra_permissions` | `"codename:Label, …"` | codenames de permission supplémentaires |
| `verbose_name` / `verbose_name_plural` | `"Label"` | nom lisible du modèle dans l'admin/les formulaires |

### Tables dans une autre base de données

La connexion d'un tenant pointe sur une base. Quand certaines de ses tables
vivent dans une base sœur sur le même serveur MySQL, nommez-la avec `schema` :

```rust
#[derive(Model)]
#[rustango(table = "metadata_entity_types", schema = "entity_config", managed = false)]
pub struct MetadataEntityType {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 255)]
    pub name: String,
}
```

Chaque requête nomme la table `` `entity_config`.`metadata_entity_types` ``
partout où elle est la cible du FROM, du JOIN ou de l'écriture : les querysets,
les relations (`select_related`, les FK depuis vos propres tables), les
ViewSets, l'admin et les permissions fonctionnent dessus comme sur tout autre
modèle. Les colonnes gardent la forme simple `metadata_entity_types.column` ;
une table qualifiée reste exposée sous son propre nom. Postgres lit `schema`
comme un schéma et SQLite comme une base attachée, avec le même SQL.

Sans règle, le nom est fixe : chaque tenant lit le même `entity_config`. Cela
convient aux déploiements où le serveur de chaque tenant a les mêmes noms de
base.

#### Noms par tenant avec `[tenancy.schema_aliases]`

Quand chaque tenant a ses propres sœurs (`deep_<hex>_web` à côté de
`deep_<hex>_dw`), faites de `schema` un nom logique et donnez la règle qui
transforme le nom de base d'un tenant en nom physique :

```toml
[tenancy.schema_aliases]
pattern = '^(?P<prefix>deep_[0-9a-f]{12})_web$'
no_tenant = "error"            # ou "logical"
[tenancy.schema_aliases.map]
data_warehouse = "{prefix}_dw"
```

```rust
#[derive(Model)]
#[rustango(table = "facts", schema = "data_warehouse")]   // géré : les migrations la créent
pub struct Fact { /* … */ }
```

La règle est comparée à la base dans laquelle se trouve la connexion de la
requête (mode schéma Postgres : le schéma du tenant). Le tenant
`deep_0123456789ab_web` lit `deep_0123456789ab_dw`.`facts` ; un autre tenant
lit la sienne. Les querysets, `select_related`, les filtres de relation, les
insertions, mises à jour, suppressions, écritures en masse, les ViewSets,
l'admin et les permissions le résolvent tous, tout comme les transactions et
les connexions prises d'un pool de tenant, `with_tenant` / `for_each_tenant`,
les jobs et le planificateur (le contexte du job porte le tenant). Les noms
sont résolus une fois par nom de base et mis en cache.

- `no_tenant` : une base que le pattern ne reconnaît pas (le registry, le pool
  propre d'un outil) reçoit une erreur sur toute requête aliasée avec
  `"error"`, le nom logique avec `"logical"`. Le démarrage refuse un registry
  dont le nom de base correspond au pattern.
- Le pattern porte sur le nom entier : `deep_0123456789ab_web_old` ne
  correspond pas au pattern ci-dessus, avec ou sans `^` et `$`.
- Un modèle de nom avec captures doit utiliser chaque capture nommée du
  pattern, pour que deux tenants n'obtiennent jamais un même nom. Un modèle
  sans capture est un nom que tous les tenants partagent. Un tenant dont le nom
  laisse une capture vide est refusé.
- Aucun nom partagé, et avec `no_tenant = "logical"` aucune clé de la map, ne
  peut correspondre au pattern : la base propre d'un tenant pourrait porter ce
  nom.
- Un nom de table prend un seul schéma : deux modèles sur une table avec des
  valeurs `schema` différentes sont refusés au démarrage et par les commandes
  de migration.
- Vérifié au démarrage (`Cli::with_settings`, ou
  `rustango::tenancy::install_schema_aliases` avec une `SchemaAliasRule` dans
  le code) : le pattern compile, chaque `{name}` est une capture nommée, les
  modèles de nom et les noms logiques sont des identifiants, et chaque nom
  logique utilisé par un modèle est dans la map. Les noms rendus sont vérifiés
  par tenant.
- La règle est installée une fois par processus ; une seconde installation est
  refusée. Changer la règle pour des tenants existants n'est pas pris en
  charge : l'opérateur ne doit pas le faire. La vérification des
  revendications refuse une exécution dont les noms diffèrent des noms
  revendiqués (voir [bases de tenant](tenant-databases.md#changer-la-règle)).
- Sans `[tenancy.schema_aliases]`, rien ne change : `schema` est le nom
  littéral.
- SQL brut et code hors d'un scope de tenant : voir
  [les noms dans votre propre code](#les-noms-dans-votre-propre-code).
- **Les noms partagés** (une entrée de map sans capture) sont une seule base
  pour chaque tenant : seuls les modèles `managed = false` peuvent s'y trouver,
  les tenants lisent les mêmes lignes et n'ont que `SELECT`.
- **Les tables gérées** ont besoin de la règle : les migrations les créent,
  les modifient et les suppriment dans la base physique (voir
  [migrations](migrations.md#tables-dans-une-autre-base-de-données)). Sans
  règle, un modèle géré avec `schema` est refusé quand les migrations
  s'exécutent ; marquez-le plutôt `managed = false`.
- **SQLite** n'est pas pris en charge avec une règle : une requête aliasée
  échoue avec une erreur claire.

#### Les noms dans votre propre code

- SQL brut : `rustango::sql::tenant_schema("data_warehouse", &pool)` donne le
  nom physique pour un pool, une transaction, `PoolConn`, `Tenant`,
  `TenantScope` ou `SchemaNames` ; `tenant_schema(…, &CurrentTask)` lit le
  tenant de la tâche ; `tenant_schema_on(…, &mut conn)` interroge la
  connexion. Un `&mut PgConnection` brut dans la requête d'un autre tenant
  prend les noms de cette requête : utilisez `&mut TenantConn` ou le pool du
  tenant.
- Un nom lu dans des données : `rustango::sql::tenant_schema_strict(name, &pool)`
  accepte une clé de la map ou une des bases propres du tenant et refuse tout
  autre nom ; `tenant_databases(&pool)` les liste (voir
  [noms lus dans les données](tenant-databases.md#noms-lus-dans-les-données)).
- Code qu'aucun scope de tenant n'englobe (une tâche CLI, un test, une
  connexion que vous avez ouverte) : exécutez-le dans
  `rustango::sql::with_schema_names(names, fut)`. Sous une règle, les
  connexions simples et `CurrentTask` dans `fut` utilisent `names`.
- `rustango::sql::compile_with_names(names, || dialect.compile_select(&q))`
  compile une instruction avec `names`, pour du SQL que vous exécutez
  vous-même.
- `SchemaNames::mapped(tenant, [(logical, physical)])` construit des noms à la
  main ; `names.physical(logical)` en lit un.
- Une règle construite dans le code :
  `SchemaAliasRule::new(pattern, NoTenant::Error, map)`, puis
  `rustango::tenancy::install_schema_aliases(rule)` avant la première requête.
- Chaque refus est un `SchemaAliasError` typé.

Limites :

- **Pas de `truncate`.** `Model::truncate` et `truncate_cascade` renvoient
  `ExecError::QualifiedTableUnsupported` au lieu de vider une table du même
  nom dans la base de la connexion. Cela reste vrai avec une règle. Sur MySQL,
  `truncate_cascade` sur une table de tenant vide aussi ses tables enfants dans
  les bases sœurs.
- Les tables de jonction M2M vivent dans la base propre du tenant.
- Le login de la connexion a besoin de droits sur l'autre base (MySQL : par
  exemple ``GRANT ALL ON `deep\_0123456789ab\_dw`.*``, sur ce nom exact).

### Au niveau du champ (sur un champ)

| Attribut | Valeur | Effet |
|---|---|---|
| `primary_key` | indicateur | marque la PK |
| `column` | `"name"` | renomme la colonne SQL |
| `max_length` | `N` | `VARCHAR(N)` + validation de longueur |
| `max_digits` / `decimal_places` | `P` / `S` | `NUMERIC(P,S)` sur un `Decimal` : lu à l'échelle `S`, chiffres en trop refusés |
| `default` | `"sql literal"` | DEFAULT de colonne |
| `unique` | indicateur | contrainte d'unicité |
| `index` / `index(...)` | indicateur, ou `unique`, `name`, `method` | index mono-colonne sur ce champ |
| `choices` | `"v:Label, …"` | valeurs énumérées |
| `text_enum` | drapeau | le type du champ est un `TextEnum`, stocké en texte ; exige `max_length` |
| `min` / `max` | nombre | validation de plage |
| `blank` | indicateur | autorise le vide dans les formulaires/admin |
| `editable` | `true`/`false` | éditabilité formulaire/admin |
| `secret` | flag ou `= false` | identifiant secret : les vues de template ne l'affichent que si une vue le liste, l'admin le masque toujours ; des noms comme `passwd`, `encryption_key`, `*_token` comptent aussi ; `secret = false` exclut un nom |
| `verbose_name` | `"Label"` | libellé lisible du champ dans les formulaires/admin |
| `help_text` | `"…"` | texte d'aide rendu sous le widget de formulaire/admin |
| `validators` | `"name, name"` | validateurs nommés à exécuter sur ce champ |
| `related_name` | `"posts"` | nom de l'accesseur inverse sur la cible de la FK ; `"+"` pour aucun (une cible d'un autre crate) |
| `auto_now` | indicateur | réglé à l'heure actuelle à chaque save |
| `auto_now_add` | indicateur | réglé à l'heure actuelle à l'insertion |
| `soft_delete` | indicateur | marque l'horodatage de suppression douce (`Option<DateTime<Utc>>`) |
| `auto_uuid` | indicateur | UUID v4 côté Rust (sur `Auto<Uuid>`) |
| `default_uuid_v7` | indicateur | UUID v7 triable côté Rust |
| `fk` + `on` | `"table"`, `"col"` | colonne de clé étrangère |
| `on_delete` | `"cascade"` / `"restrict"` / `"set_null"` / `"set_default"` / `"no_action"` | action `ON DELETE` de la FK |
| `o2o` | `"table"` | FK un-à-un vers cette table |
| `generated_as` | `"expr"` | colonne calculée (générée) par la base de données |
| `citext` | indicateur | texte insensible à la casse : `CITEXT` sur PostgreSQL, `TEXT COLLATE NOCASE` sur SQLite, une collation insensible à la casse sur MySQL |
| `vector(dims = N)` | `N` | dimension pgvector |
| `geometry(srid = N)` | `N` | identifiant de référence spatiale PostGIS |
| `db_comment` | `"…"` | COMMENT de colonne |

---

## Voir aussi

- [Cookbook ORM](orm.md) — requêtes, filtres, agrégations, jointures, transactions
  (que faire d'un modèle une fois qu'il est déclaré).
- [Sérialiseurs](serializers.md) — transformer un modèle en JSON pour une API.
- [L'admin](admin.md) — le bloc `admin(...)` et l'UI générée.
- [Scaffolding](scaffolding.md) · [CLI `manage`](manage.md) — générer un modèle
  et sa migration.
