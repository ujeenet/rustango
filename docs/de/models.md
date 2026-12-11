# Modelle

Ein Modell ist ein Rust-Struct, das auf eine Datenbanktabelle abgebildet wird. Füge
`#[derive(Model)]` hinzu, annotiere die Felder, und **Rustango** generiert das Schema,
einen typsicheren Abfrage-Einstiegspunkt sowie `save`/`find`/`delete`-Methoden — ein
Active-Record-Modell, bei dem der Compiler deine Spalten prüft. Dies ist die
**Deklarations**-Referenz: jeder Feldtyp, jede Primärschlüssel-Option und jedes
`#[rustango(...)]`-Attribut. Für das *Abfragen* von Modellen, sobald sie deklariert sind,
siehe das [ORM-Kochbuch](orm.md).

[![Modelle in Rustango: ein #[derive(Model)]-Struct bildet Rust-Feldtypen auf dialektspezifische Spalten ab, der Primärschlüssel kann ein auto-inkrementierender Auto<i64> oder ein benutzerdefinierter, anwendungsseitig zugewiesener Schlüssel sein, und das Derive generiert SCHEMA + objects() + save/find](../img/models.png)](../img/models.png)

> **Ein Begriff hier ist neu für dich?** *model*, *primary key*, *foreign key*,
> *migration*, *nullable* — siehe das [Glossar](glossary.md).

> **Quelle:** `rustango::Model` (`#[derive(Model)]`), `rustango::core`
> (`Model`-Trait, `ModelSchema`, `FieldType`, `Auto`, `ForeignKey`) und die
> Dialekt-Typabbildungen in `rustango::sql::{dialect, mysql, sqlite}` — immer
> kompiliert (wähle ein Backend-Feature: `postgres` / `mysql` / `sqlite`).
>
> **Lauffähige Version:** die Feldtyp-Round-Trips, der benutzerdefinierte PK und die
> SCHEMA-Snippets sind aus
> [`models_doc.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/models_doc.rs) kopiert
> (`cargo test -p rustango --features sqlite --test models_doc`).

## Inhaltsverzeichnis

- [Anatomie eines Modells](#anatomie-eines-modells)
- [Feldtypen](#feldtypen) · [Nur-PostgreSQL-Typen](#nur-postgresql-typen)
- [Primärschlüssel](#primärschlüssel) — [benutzerdefinierte PKs](#benutzerdefinierte-primärschlüssel) · [zusammengesetzte](#zusammengesetzte-primärschlüssel)
- [Beziehungen](#beziehungen)
- [Übliche Feldattribute](#übliche-feldattribute)
- [Indizes & Constraints](#indizes-und-constraints)
- [Übliche Modellattribute](#übliche-modellattribute)
- [Die generierte API](#die-generierte-api) — [save vs insert](#save-vs-insert)
- [Vollständige Attributreferenz](#vollständige-attributreferenz)
- [Siehe auch](#siehe-auch)

---

## Anatomie eines Modells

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

Aus dieser einen Deklaration generiert das Derive:

- das **Schema** (`Post::SCHEMA` — Tabellenname, Spalten, Typen, den PK), das
  Migrationen und das Admin lesen;
- einen Abfrage-Einstiegspunkt, **`Post::objects()`**, der ein `QuerySet<Post>`
  zurückgibt;
- **typisierte Feldkonstanten** (`Post::title`, `Post::author_id`) für
  compilergeprüfte Filter — `Post::objects().where_(Post::author_id.eq(42))`;
- Zeilenmethoden — **`save`**, **`find`**, **`delete`** und mehr (siehe
  [die generierte API](#die-generierte-api)).

Der Tabellenname ist standardmäßig der Modellname, wenn du `table` weglässt;
Spaltennamen sind standardmäßig der snake_case-Feldname, sofern du nicht `column`
setzt.

---

## Feldtypen

Der Rust-Typ des Feldes bestimmt seinen Datenbank-Spaltentyp. Rustango bildet jeden Typ
pro Dialekt ab, sodass dasselbe Modell auf PostgreSQL, MySQL und SQLite funktioniert:

| Rust-Typ | PostgreSQL | MySQL | SQLite |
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

`Option<T>` ist die Art, eine Spalte **nullable** zu machen — ein Feld ohne `Option` ist
`NOT NULL`. All diese durchlaufen einen Round-Trip über `save` → `find`, durchgängig
verifiziert:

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

> **Dezimalpräzision.** PostgreSQL `NUMERIC` ist beliebig genau; MySQL verwendet
> `DECIMAL(65,28)` (jeder `rust_decimal`-Wert passt);
> SQLite verwendet `NUMERIC`-Affinität und behält etwa 15 signifikante Stellen: ein
> längerer Wert (`12345678901234567.89`) wird beim Schreiben ohne Fehler gerundet.
> Auch Nullen am Ende gehen verloren: `12.50` wird als `12.5` gelesen, `100.00` als `100`.
> MySQL liest genauso: Seine Spalte füllt auf 28 Stellen auf, die rustango kürzt.
> PostgreSQL behält die geschriebene Skala; formatiere mit `round_dp` oder `{:.2}`, wo die Stellen zählen.
> Für breitere Werte PostgreSQL oder MySQL nutzen. Verwende `rust_decimal::Decimal` für Geld,
> niemals `f64`.
>
> Ein `Decimal`-Feld braucht `rust_decimal` in deiner eigenen `Cargo.toml`
> (`rust_decimal = "1"`): rustango exportiert es nicht erneut.
>
> **Feste Skala.** `#[rustango(max_digits = 10, decimal_places = 2)]` ergibt die Spalte
> oben und liest jeden Wert auf jedem Backend mit 2 Nachkommastellen: `12.5` liest sich
> als `12.50` in `find`, `values`, `SUM`/`MIN`/`MAX` und JSON. Ein Schreibvorgang mit
> mehr als 2 Nachkommastellen oder mehr als 8 Vorkommastellen wird abgelehnt, nicht
> gerundet. Beide oder keins setzen; `max_digits` ist 1 bis 28. Eine Änderung ist eine Migration.

### Nur-PostgreSQL-Typen

Diese bilden auf native PostgreSQL-Spaltentypen ab und haben **kein MySQL/SQLite-
Äquivalent** — der Migrations-Writer gibt dort `TEXT` aus, um gültig zu bleiben, aber das
Lesen/Schreiben davon schlägt zur Laufzeit auf jenen Backends mit einem Fehler fehl.
Verwende sie nur in PostgreSQL-Deployments:

| Rust-Typ | PostgreSQL | Anmerkungen |
|---|---|---|
| `Array<T>` | `text[]` / `integer[]` / `bigint[]` | native Arrays |
| `Range<T>` | `int4range` / `int8range` / `numrange` / `daterange` / `tstzrange` | Range-Typen |
| `HStore` | `hstore` | flache String→String-Map (benötigt die Extension) |
| `Vector` + `#[rustango(vector(dims = N))]` | `vector(N)` | pgvector-Embeddings |
| `Point` + `#[rustango(geometry(srid = N))]` | `geometry(Point, N)` | PostGIS |

---

## Primärschlüssel

Markiere ein Feld mit `#[rustango(primary_key)]`. Ein Modell ohne Primärschlüssel
kompiliert trotzdem und lässt sich abfragen, aber das Derive lässt jede PK-basierte
Zeilenmethode weg (`save`, `find`, `delete`, `refresh_from_db`, …).

Der **Standard und häufigste** PK ist eine auto-inkrementierende 64-Bit-Ganzzahl,
deklariert als `Auto<i64>`:

```rust
#[rustango(primary_key)]
pub id: Auto<i64>,
```

**`Auto<T>`-Semantik.** Ein `Auto<T>`-Feld ist entweder `Unset` (der Wert, den die DB
zuweisen wird) oder `Set(v)`. Beim Einfügen wird ein `Unset`-PK aus der Spaltenliste
ausgelassen, sodass die Datenbank ihn generiert, dann wird der Wert zurückgelesen
(`RETURNING` auf PostgreSQL/SQLite, `LAST_INSERT_ID()` auf MySQL) und auf deinem Struct
gespeichert:

```rust
let mut g = Gadget { id: Auto::default(), /* … */ };   // Unset
g.save(&pool).await?;                              // DB assigns the id
let new_id = g.id.get().copied().unwrap();             // now populated
```

Unterstützte innere `Auto<T>`-Typen sind `i32`, `i64`, `Uuid` und
`DateTime<Utc>` (die Datenbank füllt es mit der aktuellen Zeit, wie beim
`auto_now_add`-Feld oben).

### Benutzerdefinierte Primärschlüssel

Der PK muss keine auto-inkrementierende Ganzzahl sein. Jeder Typ, der auf eine Spalte
abgebildet wird, kann der PK sein; du weist den Wert selbst zu:

| PK-Deklaration | Spaltentyp | Wer weist ihn zu |
|---|---|---|
| `Auto<i64>` *(Standard)* | `BIGSERIAL` / `BIGINT AUTO_INCREMENT` / `INTEGER … AUTOINCREMENT` | Datenbank |
| `Auto<i32>` | `SERIAL` / `INT AUTO_INCREMENT` / `INTEGER …` | Datenbank |
| `Auto<Uuid>` + `auto_uuid` | `UUID` | Rust-seitig (`uuid v4`) |
| `Auto<Uuid>` + `default_uuid_v7` | `UUID` | Rust-seitig (sortierbares `uuid v7`) |
| `String` + `primary_key` | `VARCHAR(N)` / `TEXT` | du (Anwendung) |
| `Uuid` + `primary_key` | `UUID` / `CHAR(36)` / `TEXT` | du (Anwendung) |
| `i64` / `i32` + `primary_key` | `BIGINT` / `INTEGER` | du (Anwendung) |

Ein **natürlicher String-Schlüssel** (z. B. ein Gutscheincode) — beachte, dass du den
Wert selbst bereitstellst und mit [`insert`](#save-vs-insert) einfügst, da es kein
`Auto::Unset` gibt, das `save` erkennen könnte:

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

**Benenne die PK-Spalte um** mit `column` (das Rust-Feld bleibt `number`, die SQL-Spalte
ist `account_no`):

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

**UUID-Primärschlüssel** generieren den Wert Rust-seitig: `auto_uuid` gibt ein zufälliges
v4, `default_uuid_v7` ein zeitlich sortierbares v7 (besser für Index-Lokalität):

```rust
#[rustango(primary_key, auto_uuid)]
pub id: Auto<uuid::Uuid>,
```

Ein rohes `INSERT` ohne eine `auto_uuid`-Spalte bekommt den DB-`DEFAULT`: ein v4 auf Postgres und SQLite,
aber MySQLs `UUID()` ist ein v1 (aus Zeit und Host). Ebenso die Werte, die eine MySQL-Migration
einträgt, wenn sie eine solche Spalte hinzufügt. `default_uuid_v7` erzeugt IDs in Rust, auf jedem Backend.

### Zusammengesetzte Primärschlüssel

Native mehrspaltige Primärschlüssel werden **nicht unterstützt** — genau ein Feld darf
`primary_key` sein. Das ausgelieferte Muster ist ein Surrogat-`Auto<i64>`-PK plus ein
deklarierter zusammengesetzter Unique-Constraint, was index-äquivalent ist:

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

Schlage Zeilen nach mit
`.where_(LineItem::invoice_id.eq(..)).where_(LineItem::line_no.eq(..))`.

---

## Beziehungen

Eine Fremdschlüsselspalte heißt wie ihr Feld, es wird kein Suffix angehängt. Ein einfaches
`author_id: i64` ergibt die Spalte `author_id`; ein typisiertes
`author: ForeignKey<Author>` ergibt die Spalte `author`:

```rust
use rustango::sql::ForeignKey; // not in the prelude

// Plain FK column — store the parent's id:
#[rustango(fk = "authors", on = "id")]
pub author_id: i64,

// Typed FK — lazy-loads the parent on demand. The column is `author`:
pub author: ForeignKey<Author>,
```

Verwende den Spaltennamen überall, wo du Spalten nennst, zum Beispiel
`unique_together = "author, slug"` für das typisierte Feld. Setze `column = "author_id"`
am Feld, wenn du das Suffix willst. Querysets nehmen den Feldnamen: `filter("author", 1)`,
`order_by`, `distinct_on` (siehe [Feldnamen und Spaltennamen](orm.md#feldnamen-und-spaltennamen)).

`ForeignKey<T>` setzt seinen Schlüsseltyp standardmäßig auf `i64`; wenn der PK des
Elternobjekts einen anderen Typ hat, benenne ihn: `ForeignKey<User, String>`.
Für eine Unique-Spalte statt des PK nenne sie als dritten Parameter, mit dem
Rust-Feldnamen: `ForeignKey<Country, String, rustango::col!(Country::code)>`.
Ein Model kann auf sich selbst zeigen: `parent: Option<ForeignKey<Self>>` (oder der eigene Name).
Eins-zu-eins verwendet `#[rustango(o2o = "parent_table")]`; viele-zu-viele ist eine separate Tabelle —
siehe [ORM-Kochbuch → Viele-zu-viele](orm.md#many-to-many). Lade verwandte Zeilen eager
mit `select_related` (ebenfalls im ORM-Leitfaden).

---

## Übliche Feldattribute

`#[rustango(...)]` auf einem Feld. Die, die du ständig verwenden wirst:

| Attribut | Beispiel | Wirkung |
|---|---|---|
| `primary_key` | `#[rustango(primary_key)]` | markiert den PK |
| `max_length = N` | `#[rustango(max_length = 200)]` | `VARCHAR(N)` + Längenprüfung beim Schreiben |
| `max_digits = P, decimal_places = S` | `#[rustango(max_digits = 10, decimal_places = 2)]` | `NUMERIC(P,S)` auf einem `Decimal`, mit Skala `S` gelesen, lehnt zusätzliche Stellen ab |
| `default = "…"` | `#[rustango(default = "'draft'")]` | DB-Spaltenstandard (rohes SQL: Text in Anführungszeichen wie `'draft'`; ein nacktes Wort oder eine Nicht-Zahl auf einem Zahlenfeld ist ein Compile-Fehler) |
| `unique` | `#[rustango(unique)]` | Unique-Constraint auf der Spalte |
| `choices = "…"` | `#[rustango(choices = "draft:Draft, published:Published")]` | aufgezählte Werte (`value:Label`); Admin-`<select>` + Validierung |
| `text_enum` | `#[rustango(text_enum, max_length = 16)]` | das Feld ist ein Rust-Enum, als Text gespeichert; siehe [Enum-Felder](#enum-felder-als-text-gespeichert) |
| `auto_now_add` | `#[rustango(auto_now_add)]` | beim **Einfügen** auf jetzt setzen (auf einem `Auto<DateTime<Utc>>`) |
| `auto_now` | `#[rustango(auto_now)]` | bei **jedem Speichern** auf jetzt setzen |
| `column = "…"` | `#[rustango(column = "account_no")]` | die SQL-Spalte umbenennen |
| `Option<T>` | `pub note: Option<String>` | nullable Spalte (es gibt kein `null`-Attribut) |
| `min` / `max` | `#[rustango(min = 0, max = 100)]` | Bereichsvalidierung beim Schreiben |
| `blank` / `editable` | `#[rustango(editable = false)]` | Formular-/Admin-Verhalten |
| `db_comment = "…"` | `#[rustango(db_comment = "cents")]` | Spalten-COMMENT |

INSERT und UPDATE prüfen diese Regeln bei literalen Werten. Ein `set_expr(F(..))`-Wert
wird von der Datenbank berechnet und daher nicht geprüft.

`choices`, `default`, `auto_now_add` und Soft-Delete zusammen (alle verifiziert):

```rust
#[rustango(max_length = 20, default = "'draft'", choices = "draft:Draft, published:Published")]
pub status: String,
#[rustango(auto_now_add)]
pub created_at: Auto<DateTime<Utc>>,
#[rustango(soft_delete)]
pub deleted_at: Option<DateTime<Utc>>,
```

### Enum-Felder als Text gespeichert

Wenn Code nach dem Wert verzweigt, nehmen Sie ein Enum statt `choices`. Leiten
Sie `TextEnum` auf einem Enum ohne Daten ab und markieren Sie das Feld mit `text_enum`:

```rust
use rustango::core::TextEnum as _; // für `.as_str()`

#[derive(rustango::TextEnum, Clone, Copy, Debug, PartialEq, Eq)]
#[text_enum(rename_all = "snake_case")] // auch lowercase, kebab-case, SCREAMING_SNAKE_CASE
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

- Die Spalte ist einfacher Text (`VARCHAR(max_length)`) auf jedem Backend.
  `max_length` ist Pflicht und muss den längsten gespeicherten Wert fassen; ein
  `default` ist ein gespeicherter Name in Hochkommas. Beides wird beim Kompilieren geprüft.
- Das Derive liefert auch `Display`, `FromStr` und serde als gespeicherten String.
  Leiten Sie serde nicht zusätzlich auf dem Enum ab.
- Admin-Formular, Formularvalidierung und das OpenAPI-`enum` bieten die
  gespeicherten Namen an (`choices` kommt aus den Varianten). `choices`, `blank`,
  `citext` und `validators` werden auf dem Feld abgelehnt.
- Ein Lesen lehnt einen gespeicherten Wert ab, den keine Variante nennt, exakt und
  mit Groß-/Kleinschreibung: die Zeile scheitert mit einem `ColumnDecode`-Fehler mit
  der Quelle `UnknownVariant`. Ein leerer String ist so ein Wert, nicht `None`. Ein
  `alias` wird als seine Variante gelesen; Speichern schreibt den gespeicherten Namen zurück.
- Die Standard-Collation von MySQL ignoriert Groß-/Kleinschreibung: ein Filter
  findet dort `Draft` für `draft`, und das Lesen dieser Zeile scheitert dann.
- Um einem laufenden System eine Variante hinzuzufügen, liefern Sie zuerst den
  lesenden Code aus und den schreibenden in einem späteren Release.

---

## Indizes und Constraints

Auf dem **Modell** deklariert:

```rust
#[rustango(
    table = "posts",
    index("status, published_at"),                 // composite btree index
    unique_together = "author_id, slug",           // multi-column unique
    check(name = "qty_nonneg", expr = "qty >= 0"), // CHECK constraint
)]
```

- **`index(...)`** — standardmäßig ein Btree-Index; wähle für PostgreSQL eine Methode
  mit `index("body", method = "gin")` (auch `gist`, `brin`, `hash`, `bloom`,
  `spgist`).
- **`unique_together` / `index_together`** — mehrspaltig unique / nicht-unique.
- **Partielle Indizes** — `unique_when(...)` / `index_when(...)` fügen eine `WHERE`-
  Bedingung hinzu.
- **`check(name, expr)`** — ein CHECK-Constraint; **`exclude(...)`** ist ein
  PostgreSQL-EXCLUDE-Constraint.

---

## Übliche Modellattribute

`#[rustango(...)]` auf dem Struct:

| Attribut | Beispiel | Wirkung |
|---|---|---|
| `table = "…"` | `table = "posts"` | Tabellenname (standardmäßig der Struct-Name) |
| `display = "…"` | `display = "title"` | das Feld, das angezeigt wird, wenn eine Zeile referenziert wird (FK-Labels, Admin) |
| `app = "…"` | `app = "blog"` | gruppiert das Modell unter einer App |
| `default_order = "…"` | `default_order = "-created_at"` | Standardsortierung für Abfragen |
| `default_permissions` | `default_permissions = "add, change"` | welche Auto-Berechtigungen erstellt werden |
| `soft_delete` *(Feld)* | `#[rustango(soft_delete)] deleted_at: Option<…>` | Soft-Delete aktivieren (markieren, nicht entfernen) |
| `audit(track = "…")` | `audit(track = "title, status")` | Änderungshistorie pro Zeile aufzeichnen |
| `scope = "…"` | `scope = "tenant"` | Multi-Tenancy-Scope (Registry vs. Mandant) |
| `admin(...)` | `admin(list_display = "…")` | Admin-UI-Konfiguration — siehe [das Admin](admin.md) |

---

## Die generierte API

`#[derive(Model)]` implementiert das `Model`-Trait (`Post::SCHEMA`) und generiert:

- **`Post::objects()`** → ein `QuerySet<Post>` zum Filtern,
  Ordnen und Abrufen (das [ORM-Kochbuch](orm.md) deckt die Abfrage-API ab).
- **Typisierte Feldkonstanten** — `Post::title`, `Post::author_id` — verwendet in
  `.where_(Post::author_id.eq(42))` für compilergeprüfte Filter.
- **Writer** — `save` (INSERT oder UPDATE), `insert` (explizites Einfügen),
  `save_if` und `delete`, mit `_on`- / `_tx`-Formen, alle mit
  `rustango::sql::Pool` auf jedem Backend. Das sind inhärente Methoden.
- **Shortcuts**, auf Traits in `rustango::prelude` (`use rustango::prelude::*;`):
  - `ModelShortcuts`, jedes Model: `all`, `count`, `exists`, `first`,
    `paginate`, `bulk_insert`, `bulk_upsert` …
  - `PkShortcuts`, Models mit Primärschlüssel: `find(pk, &pool)` → `Option<Self>`;
    `find_or_fail(pk, &pool)` → `Self` (Fehler, wenn nicht vorhanden);
    `find_many(pks, &pool)`; `find_or_insert(...)`; `refresh_from_db`;
    `save_partial(&["title"], &pool)` (nur einige Spalten aktualisieren) …
  - `SoftDeleteShortcuts`, wenn Soft-Delete aktiv ist: `soft_delete`, `restore`,
    `force_delete`; siehe auch `QuerySet::active()` / `with_trashed()` / `only_trashed()`.

  Ein Feld oder eine eigene Methode gleichen Namens gewinnt: mit einem Feld `count`
  ist `Post::count` die Spalte und `<Post as ModelShortcuts>::count(&pool)` der Shortcut.

### save vs insert

Das bringt Leute durcheinander, daher ist es die klare Aussage wert:

| Methode | Verhalten |
|---|---|
| `save(&mut self, &pool)` | **INSERT**, wenn der `Auto`-PK `Unset` ist, andernfalls **UPDATE** |
| `insert(&mut self, &pool)` (`&self` ohne `Auto`-Feld) | immer **INSERT** |

Für den Standard-`Auto<i64>`-PK macht `save` automatisch das Richtige. Für einen
**anwendungsseitig zugewiesenen PK** (ein `String`/`Uuid`, den du selbst setzt) gibt es
keinen `Unset`-Zustand — daher würde `save` eine (möglicherweise nicht existierende)
Zeile UPDATEn. Verwende **`insert`**, um eine brandneue Zeile mit einem
benutzerdefinierten PK einzufügen (im begleitenden Test verifiziert).

---

## Vollständige Attributreferenz

Jeder `#[rustango(...)]`-Schlüssel, den das Derive akzeptiert. Die üblichen sind oben
behandelt; dies ist die vollständige Liste, einschließlich fortgeschrittener/PostgreSQL-
spezifischer.

### Auf Modellebene (auf dem Struct)

| Attribut | Wert | Wirkung |
|---|---|---|
| `table` | `"name"` | Tabellenname |
| `display` | `"field"` | menschenlesbares Label für eine Zeile |
| `app` | `"name"` | App-Gruppierung |
| `default_order` | `"-field"` | Standardsortierung |
| `default_permissions` | `"add, change, delete, view"` | zu erstellende Auto-Berechtigungen |
| `default_related_name` | `"posts"` | Name des Rückwärts-Accessors auf dem Elternobjekt |
| `base_manager_name` | `"all_objects"` | Name des Basis- (ungefilterten) Managers |
| `manager_fn` | `"published"` | einen Manager-Accessor über `objects()` hinaus hinzufügen |
| `get_latest_by` | `"created_at"` | Standardspalte für `latest()`/`earliest()` |
| `order_with_respect_to` | `"parent"` | Ordnung der Kindzeilen relativ zum Elternobjekt |
| `index(...)` | `"cols"`, then `unique`, `name`, `method` | Sekundärindex (btree/gin/gist/brin/hash/bloom/spgist) |
| `unique_together` | `"a, b"` | zusammengesetzter Unique-Constraint |
| `index_together` | `"a, b"` | zusammengesetzter Nicht-Unique-Index |
| `unique_when(...)` / `index_when(...)` | Spalten + `condition` | partieller (bedingter) Index |
| `check(...)` | `name`, `expr` | CHECK-Constraint |
| `exclude(...)` | Operator-Spezifikation | PostgreSQL-EXCLUDE-Constraint |
| `audit(track = "…")` | Feldliste | Änderungshistorie pro Zeile |
| `scope` | `"tenant"` / `"registry"` | Multi-Tenancy-Scope |
| `proxy` | Flag | Proxy-Modell (teilt sich die Tabelle eines anderen) |
| `temporary` | Flag | eine temporäre Tabelle auf einer Verbindung; ihr `table` muss mit `tmp_` beginnen (siehe [temporäre Tabellen](orm.md#temporäre-tabellen)) |
| `access` | `"open"` / `"admin_only"` / `"never"` | welche generischen Oberflächen die Tabelle bedienen dürfen: alle (Admin, ViewSet, Template-View), nur der Admin oder keine |
| `global_scope(name, apply = fn)` | Name + fn | Filter, der automatisch auf alle Abfragen angewendet wird |
| `through(...)` | Relationsspezifikation | benutzerdefinierter Through-Relation-Accessor |
| `reverse_has(...)` / `generic_has(...)` | Relationsspezifikation | Rückwärts-has-many / Rückwärts-generischer-FK-Accessor |
| `required_db_features` / `required_db_vendor` | Liste / Vendor | Deployment-Validierungs-Constraints |
| `db_table_comment` | `"…"` | Tabellen-COMMENT (Postgres, MySQL; SQLite hat keinen) |
| `admin(...)` | Admin-Optionen | Admin-UI-Konfiguration (siehe [admin.md](admin.md)) |
| `fk_composite(...)` / `generic_fk(...)` | Spezifikation | zusammengesetzter FK / generischer (Content-Type-) FK |
| `m2m(...)` / `generic_m2m(...)` | Spezifikation | Viele-zu-viele- / generische Viele-zu-viele-Beziehung |
| `managed` | `true` / `false` | `false` = die Tabelle gehört dir; Migrationen überspringen sie |
| `schema` | `"other_db"` | die Tabelle liegt in einer anderen Datenbank (MySQL) oder einem Schema auf demselben Server; Abfragen nennen sie `other_db.table`. Mit `[tenancy.schema_aliases]` ist es ein logischer Name, den jeder Tenant auflöst; siehe [Tabellen in einer anderen Datenbank](#tabellen-in-einer-anderen-datenbank) |
| `view` | Flag | das Model liest eine Datenbank-View |
| `permissions` | Flag / `true` / `false` | generierte Berechtigungen ein- (oder aus-)schalten |
| `extra_permissions` | `"codename:Label, …"` | zusätzliche Berechtigungs-Codenamen |
| `verbose_name` / `verbose_name_plural` | `"Label"` | lesbarer Model-Name in Admin/Formularen |

### Tabellen in einer anderen Datenbank

Die Verbindung eines Tenants zeigt auf eine Datenbank. Liegen einige seiner
Tabellen in einer Geschwister-Datenbank auf demselben MySQL-Server, benenne sie
mit `schema`:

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

Jede Abfrage nennt die Tabelle `` `entity_config`.`metadata_entity_types` ``,
wo immer sie FROM-, JOIN- oder Schreibziel ist. So funktionieren Querysets,
Relationen (`select_related`, FKs aus deinen eigenen Tabellen), ViewSets, der
Admin und Berechtigungen darauf wie auf jedem anderen Modell. Spalten behalten
die schlichte Form `metadata_entity_types.column`; eine qualifizierte Tabelle
erscheint weiter unter ihrem eigenen Namen. Postgres liest `schema` als Schema
und SQLite als angehängte Datenbank, mit demselben SQL.

Ohne Regel ist der Name fest: Jeder Tenant liest dasselbe `entity_config`. Das
passt zu Deployments, in denen der Server jedes Tenants dieselben
Datenbanknamen hat.

#### Namen pro Tenant: `[tenancy.schema_aliases]`

Hat jeder Tenant seine eigenen Geschwister (`deep_<hex>_dw` neben
`deep_<hex>_web`), mach `schema` zu einem logischen Namen und gib die Regel an,
die den Datenbanknamen eines Tenants in den physischen Namen übersetzt:

```toml
[tenancy.schema_aliases]
pattern = '^(?P<prefix>deep_[0-9a-f]{12})_web$'
no_tenant = "error"            # oder "logical"
[tenancy.schema_aliases.map]
data_warehouse = "{prefix}_dw"
```

```rust
#[derive(Model)]
#[rustango(table = "facts", schema = "data_warehouse")]   // verwaltet: Migrationen legen sie an
pub struct Fact { /* … */ }
```

Die Regel wird gegen die Datenbank geprüft, in der die Verbindung der Abfrage
ist (Postgres-Schema-Modus: das Schema des Tenants). Tenant
`deep_0123456789ab_web` liest `deep_0123456789ab_dw`.`facts`; ein anderer
Tenant liest seine eigene. Querysets, `select_related`, Relationsfilter,
Inserts, Updates, Deletes, Bulk-Writes, ViewSets, der Admin und Berechtigungen
lösen den Namen auf, ebenso Transaktionen und Verbindungen aus einem
Tenant-Pool, `with_tenant` / `for_each_tenant`, Jobs und der Scheduler (der
Job-Kontext trägt den Tenant). Namen werden einmal pro Datenbankname aufgelöst
und gecacht.

- `no_tenant`: Eine Datenbank, auf die das Pattern nicht passt (die Registry,
  der eigene Pool eines Tools), bekommt bei jeder Alias-Abfrage mit `"error"`
  einen Fehler, mit `"logical"` den logischen Namen. Der Start verweigert eine
  Registry, deren Datenbankname auf das Pattern passt.
- Das Pattern passt auf den ganzen Namen: `deep_0123456789ab_web_old` passt
  nicht auf das Pattern oben, mit oder ohne `^` und `$`.
- Eine Vorlage mit Captures muss jede benannte Capture des Patterns nutzen,
  damit zwei Tenants nie einen Namen bekommen. Eine Vorlage ohne Capture ist
  ein Name, den alle Tenants teilen. Ein Tenant, dessen Name eine Capture leer
  lässt, wird verweigert.
- Kein geteilter Name und mit `no_tenant = "logical"` kein Map-Schlüssel darf
  auf das Pattern passen: Die eigene Datenbank eines Tenants könnte so heißen.
- Ein Tabellenname hat ein Schema: Zwei Modelle auf einer Tabelle mit
  verschiedenen `schema`-Werten werden beim Start und von den
  Migrationsbefehlen verweigert.
- Beim Start geprüft (`Cli::with_settings` oder
  `rustango::tenancy::install_schema_aliases` mit einer `SchemaAliasRule` im
  Code): Das Pattern kompiliert, jedes `{name}` ist eine benannte Capture, die
  Vorlagen und logischen Namen sind Bezeichner, und jeder logische Name, den
  ein Modell nutzt, steht in der Map. Gerenderte Namen werden pro Tenant
  geprüft.
- Die Regel wird einmal pro Prozess installiert; eine zweite Installation wird
  verweigert. Die Regel für bestehende Tenants zu ändern wird nicht
  unterstützt: Der Operator darf es nicht tun. Die Claims-Prüfung verweigert
  einen Lauf, dessen Namen von den beanspruchten abweichen (siehe
  [Tenant-Datenbanken](tenant-databases.md#die-regel-ändern)).
- Ohne `[tenancy.schema_aliases]` ändert sich nichts: `schema` ist der
  wörtliche Name.
- Rohes SQL und Code außerhalb eines Tenant-Scopes: siehe
  [Namen in deinem eigenen Code](#namen-in-deinem-eigenen-code).
- **Geteilte Namen** (ein Map-Eintrag ohne Capture) sind eine Datenbank für
  jeden Tenant: Nur `managed = false`-Modelle dürfen dort liegen, Tenants
  lesen dieselben Zeilen und bekommen nur `SELECT`.
- **Verwaltete Tabellen** brauchen die Regel: Migrationen legen sie in der
  physischen Datenbank an, ändern und löschen sie (siehe
  [Migrationen](migrations.md#tabellen-in-einer-anderen-datenbank)). Ohne
  Regel wird ein verwaltetes Modell mit `schema` verweigert, wenn Migrationen
  laufen; markiere es stattdessen mit `managed = false`.
- **SQLite** wird mit einer Regel nicht unterstützt: Eine Alias-Abfrage
  scheitert mit einem klaren Fehler.

#### Namen in deinem eigenen Code

- Rohes SQL: `rustango::sql::tenant_schema("data_warehouse", &pool)` gibt den
  physischen Namen für einen Pool, eine Transaktion, `PoolConn`, `Tenant`,
  `TenantScope` oder `SchemaNames`; `tenant_schema(…, &CurrentTask)` liest den
  Tenant der Task; `tenant_schema_on(…, &mut conn)` fragt die Verbindung.
  Eine rohe `&mut PgConnection` im Request eines anderen Tenants nimmt die
  Namen des Requests: Nutze `&mut TenantConn` oder den Pool des Tenants.
- Ein Name aus Daten: `rustango::sql::tenant_schema_strict(name, &pool)`
  nimmt einen Schlüssel der Map oder eine der eigenen Datenbanken des Tenants
  und lehnt jeden anderen ab; `tenant_databases(&pool)` listet sie auf (siehe
  [Namen aus gespeicherten Daten](tenant-databases.md#namen-aus-gespeicherten-daten)).
- Code, den kein Tenant-Scope umschließt (eine CLI-Task, ein Test, eine
  selbst geöffnete Verbindung): Führe ihn in
  `rustango::sql::with_schema_names(names, fut)` aus. Unter einer Regel nutzen
  schlichte Verbindungen und `CurrentTask` in `fut` dann `names`.
- `rustango::sql::compile_with_names(names, || dialect.compile_select(&q))`
  kompiliert eine Anweisung mit `names`, für SQL, das du selbst ausführst.
- `SchemaNames::mapped(tenant, [(logical, physical)])` baut Namen von Hand;
  `names.physical(logical)` liest einen.
- Eine Regel im Code: `SchemaAliasRule::new(pattern, NoTenant::Error, map)`,
  dann `rustango::tenancy::install_schema_aliases(rule)` vor der ersten
  Abfrage.
- Jede Verweigerung ist ein typisierter `SchemaAliasError`.

Grenzen:

- **Kein `truncate`.** `Model::truncate` und `truncate_cascade` geben
  `ExecError::QualifiedTableUnsupported` zurück, statt eine gleichnamige
  Tabelle in der Datenbank der Verbindung zu leeren. Das bleibt auch mit
  Regel so. Auf MySQL leert `truncate_cascade` auf einer Tenant-Tabelle auch
  ihre Kindtabellen in den Geschwister-Datenbanken.
- M2M-Verknüpfungstabellen liegen in der eigenen Datenbank des Tenants.
- Der Login der Verbindung braucht Rechte auf der anderen Datenbank (MySQL:
  zum Beispiel ``GRANT ALL ON `deep\_0123456789ab\_dw`.*``, auf genau diesen
  Namen).

### Auf Feldebene (auf einem Feld)

| Attribut | Wert | Wirkung |
|---|---|---|
| `primary_key` | Flag | markiert den PK |
| `column` | `"name"` | die SQL-Spalte umbenennen |
| `max_length` | `N` | `VARCHAR(N)` + Längenvalidierung |
| `max_digits` / `decimal_places` | `P` / `S` | `NUMERIC(P,S)` auf einem `Decimal`: mit Skala `S` gelesen, zusätzliche Stellen abgelehnt |
| `default` | `"sql literal"` | Spalten-DEFAULT |
| `unique` | Flag | Unique-Constraint |
| `index` / `index(...)` | Flag, oder `unique`, `name`, `method` | Einspaltiger Index auf diesem Feld |
| `choices` | `"v:Label, …"` | aufgezählte Werte |
| `text_enum` | Flag | der Feldtyp ist ein `TextEnum`, als Text gespeichert; braucht `max_length` |
| `min` / `max` | Zahl | Bereichsvalidierung |
| `blank` | Flag | Leereingabe in Formularen/Admin erlauben |
| `editable` | `true`/`false` | Bearbeitbarkeit in Formular/Admin |
| `secret` | Flag oder `= false` | Zugangsdaten: Template-Views zeigen das Feld nur, wenn eine View es auflistet, der Admin maskiert es immer; Namen wie `passwd`, `encryption_key`, `*_token` zählen auch; `secret = false` nimmt einen Namen aus |
| `verbose_name` | `"Label"` | Lesbare Feldbezeichnung in Formular/Admin |
| `help_text` | `"…"` | Hilfetext unter dem Formular-/Admin-Widget |
| `validators` | `"name, name"` | benannte Validatoren für dieses Feld |
| `related_name` | `"posts"` | Name des Reverse-Accessors am FK-Ziel; `"+"` für keinen (ein Ziel aus einem anderen Crate) |
| `auto_now` | Flag | bei jedem Speichern auf jetzt setzen |
| `auto_now_add` | Flag | beim Einfügen auf jetzt setzen |
| `soft_delete` | Flag | markiert den Soft-Delete-Zeitstempel (`Option<DateTime<Utc>>`) |
| `auto_uuid` | Flag | Rust-seitiges UUID v4 (auf `Auto<Uuid>`) |
| `default_uuid_v7` | Flag | Rust-seitiges sortierbares UUID v7 |
| `fk` + `on` | `"table"`, `"col"` | Fremdschlüsselspalte |
| `on_delete` | `"cascade"` / `"restrict"` / `"set_null"` / `"set_default"` / `"no_action"` | `ON DELETE`-Aktion des FK |
| `o2o` | `"table"` | Eins-zu-eins-FK auf diese Tabelle |
| `generated_as` | `"expr"` | DB-berechnete (generierte) Spalte |
| `citext` | Flag | case-insensitiver Text: `CITEXT` auf PostgreSQL, `TEXT COLLATE NOCASE` auf SQLite, eine case-insensitive Collation auf MySQL |
| `vector(dims = N)` | `N` | pgvector-Dimension |
| `geometry(srid = N)` | `N` | PostGIS-Raumbezugs-ID |
| `db_comment` | `"…"` | Spalten-COMMENT |

---

## Siehe auch

- [ORM-Kochbuch](orm.md) — Abfragen, Filter, Aggregationen, Joins, Transaktionen
  (was mit einem Modell zu tun ist, sobald es deklariert ist).
- [Serializer](serializers.md) — ein Modell für eine API in JSON formen.
- [Das Admin](admin.md) — der `admin(...)`-Block und die generierte UI.
- [Scaffolding](scaffolding.md) · [`manage`-CLI](manage.md) — ein Modell und seine
  Migration generieren.
