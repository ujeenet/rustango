# Laufzeit-Models

> **Diese Seite ist veraltet.** Der Code steht jetzt im Crate `rustango-dynmodels`, und die Beispiele
> unten bauen nicht mehr. Lies die [englische Seite](https://github.com/ujeenet/rustango/blob/main/docs/runtime-models.md).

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
  `Public` lässt den Resolver für jeden Aufrufer laufen; setzen Sie ein
  Rate Limit davor.
- Views werden pro Pool und Tabelle zwischengespeichert (`cache_cap`,
  Standard 1024). Rufen Sie nach einem `ALTER TABLE`
  `DynRouter::invalidate` auf oder erhöhen Sie die Version der Spec-Zeile;
  auch ein Fehler einer geänderten Tabelle (fehlende Spalte, nicht
  lesbare Zelle) verwirft den Eintrag. `invalidate` wirkt nur in diesem
  Prozess; andere Replikas sehen eine neue Tabelle nach höchstens 5 Sekunden.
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

## Referenz

**Features.** `dyn_models` (in `batteries`). `DynRouter`, `DynView`,
`DynTables`, `DynSpecs` und `DynModel::viewset` brauchen zusätzlich `admin` oder
`tenancy`; `DynRouter::tenant_router` und `DynView::owned_by` brauchen `tenancy`.

**`ReflectOptions`** (standardmäßig alle leer; nur Code, nie aus Anfrage- oder
Tenant-Daten):

| Methode | Was sie tut |
|---|---|
| `secret(&[..])` | Diese Spalten als Zugangsdaten verbergen. |
| `not_secret(&[..])` | Diese Spalten ausliefern, obwohl ihre Namen nach Zugangsdaten aussehen. |
| `skip(&[..])` | Diese Spalten weglassen. |
| `read_only(&[..])` | Diese Spalten nie schreiben. |
| `soft_delete(col)` | Zeilen mit gesetztem nullbarem Zeitstempel gelten als gelöscht. |
| `ty(col, FieldType)` | `col` als diesen Typ lesen, wenn sein Live-Typ ihn halten kann. |
| `in_schema(logical)` | Die Tabelle in einem logischen Schema lesen (Schema-Aliase). |

**Spec-Typen** (`DynType`, in JSON in snake case): `i16`, `i32`, `i64`, `f32`,
`f64`, `bool`, `string`, `date_time`, `date`, `time`, `uuid`, `json`, `decimal`,
`binary`. Eine `DynColumn` hat `nullable`, `primary_key`, `max_length` und `secret`.

**`DynQuerySet`**: `filter`, `exclude`, `filter_op`, `where_raw`, `search`,
`order_by_asc`, `order_by_desc`, `limit`, `offset`, `with_secrets`, dann
`fetch`, `first`, `count`, `exists` oder `delete` (jeweils mit einer `_on`-Form).
`DynModel` ergänzt `get`, `insert`, `update` und `delete` per Schlüssel.

**`DynView`** (gebaut mit `DynView::new(&model, &fields)`):

| Methode | Standard | Was sie tut |
|---|---|---|
| `filter_fields`, `search_fields`, `ordering_fields` | keine | Filter in der Query, `?search=`, `?ordering=`. |
| `filter_json_paths(&[(path, JsonAs)])` | keine | JSON-Schlüsselpfade, die die Query öffnen darf. |
| `permissions(ViewSetPerms)` | `{table}.view` / `add` / `change` / `delete` | Codenamen pro Aktion. |
| `read_only()` | Schreiben erlaubt | Nur GET. |
| `public_reads()` | Lesen braucht `view` | Lesen ohne Codenamen. Eine View mit einer Aktion ohne Codenamen lässt sich nicht einhängen (`Undecided`), außer sie ist `read_only()` mit `public_reads()`. |
| `owned_by(OwnedBy)` | keine | Zeilen auf ihren Besitzer begrenzen (`tenancy`). |
| `with_version(n)` | `0` | Eine neue Version hängt die View neu ein. |

**`DynRouter`**: `new(resolver)`, `access(DynAccess)` (Standard `Codenames`; `SignedIn`, `Public`), `cache_cap(n)` (Standard 1024 Views, die am
längsten unbenutzte fällt raus), `invalidate(&pool, table)`, `router(prefix, pool)`,
`tenant_router(prefix)`. Eine fehlende Tabelle wird 5 Sekunden gemerkt.
`DynTables::allow`, `all_columns` (jede Spalte außer Zugangsdaten, neue auch) und
`view(hook)`; `DynSpecs::new::<S>(prefix)`, `options(..)` und `view(hook)`.
`DynSpecSource` liest die Felder `name`, `spec` und `version`; überschreibe
`NAME_FIELD`, `SPEC_FIELD` oder `VERSION_FIELD` für andere Namen.

**Fehler** (`DynModelError`, `#[non_exhaustive]`):

| Variante | Wann |
|---|---|
| `InvalidName` | Ein Tabellen-, Spalten- oder Präfixname, der kein einfacher Bezeichner ist. |
| `NotFound` | Keine solche Tabelle auf diesem Pool. |
| `RegisteredTable` / `ReservedTable` | Eine Tabelle eines abgeleiteten Models, oder eine Framework-, temporäre oder SQLite-Tabelle. |
| `UnsupportedType` | Ein Spaltentyp, den kein Feldtyp trägt; `skip` die Spalte. |
| `NoSinglePrimaryKey` | Kein einspaltiger Primärschlüssel. |
| `SpecMismatch { column, why }` | Eine Spec-Spalte oder Option, die nicht zur Live-Spalte passt (`why` ist ein `SpecMismatchKind`: `Missing`, `Duplicate`, `Type`, `Nullable`, `PrimaryKey`, `MaxLength`, `Spec`, `SoftDelete`). |
| `UnknownField` | Ein Feld, das das Model nicht hat. |
| `InternLimit` | Das Budget von 16 MiB für neue Formen ist verbraucht. |
| `NotFilterable` | Ein einfacher Filter oder eine Sortierung auf einer JSON-, Binär- oder nur-PostgreSQL-Spalte. |
| `WrongTarget` | Der Pool ist nicht der, aus dem das Model gelesen wurde. |
| `UntaggedTenantPool` | Ein Tenant-Pool im Schema-Modus, der sein Schema nicht nennt. |
| `CredentialField` | Eine View oder ein Schreibvorgang, der eine Zugangsdaten-Spalte nennt. |
| `SharedSchemaWrite` | Ein schreibbares Model in einem geteilten Schema-Alias. |
| `JsonPath` | Ein ungültiger JSON-Schlüsselpfad. |
| `Undecided` | Eine View mit einer Aktion ohne Codenamen, die nicht öffentlich ist. |
| `SearchOnDelete` | `delete` auf einem Queryset, das `search` nutzt. |
| `Catalog`, `Form`, `SchemaAlias`, `Query`, `Exec` | Lesen des Katalogs, ein Schreibwert, die Alias-Map, die Abfrage oder das SQL ist gescheitert. |

Über REST ist eine abgelehnte oder unbekannte Tabelle derselbe 404 wie ein Pfad,
den nichts bedient, und eine Zelle, die sich nicht dekodieren lässt, ein 500,
beide im [Fehlerformat](api-conventions.md) der App.

**Backends.**

- PostgreSQL: Tenants im Schema-Modus; `timestamp` liest als UTC und ist
  schreibgeschützt; Enums, Domains und `inet` werden nicht unterstützt.
- MySQL: Tenants im Datenbank-Modus; vorzeichenlose Ganzzahlen werden im
  nächstbreiteren vorzeichenbehafteten Typ gelesen; `SET` wird nicht unterstützt.
- SQLite: eine untypisierte Spalte wird nicht unterstützt; Schema-Aliase werden abgelehnt.
