# Laufzeit-Models

Manche Tabellen kennt die App erst zur Laufzeit: eigene Entitäten pro
Mandant, Warehouse-Tabellen, eine Altdatenbank. `rustango::dynmodel`
(Feature `dyn_models`, Teil von `batteries`) gibt ihnen dasselbe ORM,
dieselbe Abfragesprache und dieselben REST-Endpunkte wie ein
`#[derive(Model)]`, ohne handgeschriebenes SQL.

## Eine Tabelle einlesen

```rust,ignore
use rustango::dynmodel::{DynIdent, DynModel, ReflectOptions};

let table = DynIdent::new("orders")?;
let orders = DynModel::reflect(&table, &pool).await?;

// Code-only options: hide, skip, freeze or retype columns.
let orders = DynModel::reflect_with(
    &table,
    ReflectOptions::default()
        .secret(&["card_token"])
        .read_only(&["created_at"])
        .soft_delete("deleted_at"),
    &pool,
).await?;
```

Ein Model entsteht in dieser Reihenfolge und stoppt bei der ersten Ablehnung:

1. **Namen, kein SQL.** Tabellen- und Spaltennamen müssen einfache
   Bezeichner mit höchstens 63 Bytes ohne `__` sein (`DynIdent`).
   Framework- (`rustango_*`), Temp- (`tmp_*`), SQLite- und
   Verknüpfungstabellen sowie Tabellen eines abgeleiteten Models werden
   abgelehnt (ASCII, ohne Groß-/Kleinschreibung).
2. **Der Live-Katalog.** Jeder Spaltentyp wird auf einen Feldtyp
   abgebildet, mit derselben Tabelle wie `inspectdb`. Typen, die das ORM
   nicht tragen kann (PostgreSQL-Enums, Domains, `inet`, MySQL `SET`, eine
   SQLite-Spalte ohne Typ), ergeben `UnsupportedType`, außer Sie
   überspringen die Spalte mit `skip`. PostgreSQL `timestamp` wird als UTC
   gelesen und ist schreibgeschützt; vorzeichenlose MySQL-Ganzzahlen
   werden im nächstgrößeren vorzeichenbehafteten Typ gelesen.
3. **Genau eine Primärschlüsselspalte**, sonst `NoSinglePrimaryKey`.
4. **Interning.** Jede eigene Form wird ein `&'static ModelSchema`, das alle
   Pools mit derselben Form teilen. Neue Formen stoppen bei einem Budget
   von 16 MiB (`InternLimit`); bekannte Formen laufen weiter.

## Aus einer Spec

Eine Spec sind Daten und darf aus den Zeilen eines Mandanten kommen. Sie
hat kein Feld für Schema, Soft-Delete oder "nicht geheim"; das entscheidet
der Code.

```rust,ignore
use rustango::dynmodel::{DynColumn, DynIdent, DynModelSpec, DynType};

let spec: DynModelSpec = serde_json::from_str(r#"{
  "table": "ud_notes",
  "columns": [
    {"name": "id", "ty": "i64", "nullable": false, "primary_key": true},
    {"name": "body", "ty": "string", "nullable": true, "primary_key": false}
  ]
}"#)?;
let notes = DynModel::from_spec(&spec, ReflectOptions::default(), &pool).await?;
```

Jede Spec-Spalte wird gegen die Live-Tabelle geprüft: Sie existiert, ihr
Live-Typ kann den deklarierten aufnehmen, die NULL-Fähigkeit stimmt, und
der deklarierte Schlüssel ist der Live-Schlüssel (oder eine eindeutige NOT
NULL-Spalte). `secret: true` verbirgt eine Spalte; eine Spec kann keine
wieder sichtbar machen. Live-Spalten, die die Spec nicht nennt, fehlen.

## Abfragen und schreiben

```rust,ignore
let rows = orders
    .objects()
    .filter("status", "open")
    .filter("data__customer__tier__gte", 2_i64) // JSON key path
    .search(&["note"], "50%")                   // `%` matches itself
    .order_by_desc("id")
    .limit(20)
    .fetch(&pool)
    .await?;

let row = orders.insert(&serde_json::json!({"status": "open"}).as_object().unwrap(), &pool).await?;
orders.update(row.get("id").unwrap().as_i64().unwrap(), &patch, &pool).await?;
orders.delete(7_i64, &pool).await?;
```

- Die Lookups sind die von `QuerySet::filter`. Ein einfacher Filter oder
  eine Sortierung auf einer JSON-, Binär- oder PostgreSQL-eigenen Spalte
  ist `NotFilterable`; JSON-Schlüsselpfade funktionieren.
- Zeilen sind `DynRow`s, streng dekodiert: Eine Zelle, die sich nicht
  dekodieren lässt, ist ein Fehler, nie `null`. Zugangsdaten-Spalten
  fehlen und sind weder filter-, such- noch sortierbar, außer Sie rufen
  `.with_secrets()`.
- Schreibvorgänge nehmen JSON-Werte wie typisiert (`""` bleibt ein leerer
  String). Schreibgeschützte, generierte, Zugangsdaten- und
  Auto-Schlüsselspalten werden nie geschrieben; wer eine nennt, bekommt
  einen Fehler. Eine Dezimalzahl mit Nachkommastellen kommt als String
  (`"12.50"`).
- Soft-gelöschte Zeilen sind verborgen. Nur `DynModel::delete(pk)` (und
  das REST-DELETE) setzt die Spalte; `DynQuerySet::delete` löscht die
  passenden Zeilen wirklich, auch auf einem Soft-Delete-Model.
- Jeder Aufruf prüft vor jedem SQL, dass der Pool der ist, aus dem das
  Model gelesen wurde (`WrongTarget`). Die `_on`-Formen nehmen eine
  Pool-Transaktion oder eine Mandantenverbindung.

## REST-Endpunkte

Für eine Tabelle, die Ihr Code nennt, liefert `viewset` ein `ViewSet`, das
nur auf dem Pool des Models läuft und eine fehlerhafte Zelle mit 500
beantwortet:

```rust,ignore
let api = orders.viewset(&["id", "status"])?.read_only().router("/api/orders", pool.clone());
```

Für Tabellen, die zur Laufzeit entstehen, löst ein `DynRouter` den Namen
pro Anfrage auf:

```rust,ignore
use rustango::dynmodel::{DynRouter, DynSpecs, DynTables};

// Listed tables and columns only; a column added later is not served.
let tables = DynTables::allow(&[("orders", &["id", "status"])])?;
let api = DynRouter::new(tables).tenant_router("/api/data");

// Tables declared by spec rows, under a required prefix.
let specs = DynSpecs::new::<TableSpec>("ud_")?;
let api = DynRouter::new(specs).tenant_router("/api/custom");
```

- Eine abgelehnte, unbekannte oder fehlende Tabelle antwortet mit
  demselben 404 wie ein Pfad, den nichts bedient. Ein Name, den die
  Erlaubnisliste ablehnt, liest keinen Katalog; eine fehlende Tabelle
  bleibt einige Sekunden gemerkt.
- Lesen und Schreiben brauchen die Codenamen `{table}.view` / `add` /
  `change` / `delete`, außer die View legt anderes fest
  (`DynView::permissions`, `public_reads`, `read_only`). Jede View lässt
  sich mit einem Hook formen: `DynTables::view(|v| v.filter_fields(&["status"]))`.
- Der Router prüft den Aufrufer, bevor der Resolver läuft; ein abgewiesener
  Aufrufer liest keinen Katalog. Standard ist der Codename der Aktion (401
  ohne Sitzung, 403 ohne Codename). Views mit anderen Codenamen nehmen
  `.access(DynAccess::SignedIn)`, `public_reads`-Views `.access(DynAccess::Public)`.
- Views werden pro Pool und Tabelle zwischengespeichert (`cache_cap`,
  Standard 1024). Rufen Sie nach einem `ALTER TABLE`
  `DynRouter::invalidate` auf oder erhöhen Sie die Version der Spec-Zeile;
  auch ein Fehler einer geänderten Tabelle (fehlende Spalte, nicht
  lesbare Zelle) verwirft den Eintrag.
- `TableSpec` ist Ihr eigenes Model mit den Feldern `name`, `spec` (JSON
  oder Text) und `version` sowie `impl DynSpecSource for TableSpec {}`.

## Mandanten

- **Datenbankmodus**: Der Mandanten-Pool ist die Datenbank des Mandanten.
- **Schemamodus** (PostgreSQL): Die Tabelle wird im Schema des Mandanten
  gelesen, und jede Anweisung nennt es (`"tenant"."orders"`), sodass eine
  gelöschte Mandantentabelle nie auf `public` durchfällt.
- **Schema-Aliase**: `ReflectOptions::in_schema("dw")` liest die Tabelle
  im logischen Schema `dw`. Ein geteilter Eintrag ist schreibgeschützt:
  Markieren Sie jede Spalte als schreibgeschützt, sonst
  `SharedSchemaWrite`. SQLite lehnt Aliase ab.

Nicht enthalten: DDL, Views, zusammengesetzte Schlüssel, Relationspfade,
`select_related` / `prefetch_related` und OpenAPI für Laufzeit-Tabellen.
Fremdschlüssel erscheinen als IDs.
