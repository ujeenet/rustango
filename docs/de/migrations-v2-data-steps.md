# Migrations-Engine v2: Rust-Datenschritte

Ein Datenschritt verschiebt oder korrigiert Zeilen innerhalb einer Migration. Nutze `data_sql`, wenn eine SQL-Anweisung reicht. Nutze einen Rust-Schritt
(`data_rust`), wenn du Code brauchst: einen Namen aufteilen, eine Funktion aufrufen, eine Tabelle lesen, um eine andere zu schreiben.

Ein Schritt läuft in der eigenen Transaktion der Migration, auf den Tabellendefinitionen, wie sie an dieser Datei waren, nicht auf deinen
aktuellen Modellen. Siehe [Engine v2](migrations-v2.md) für die Verben und
[die Operationsreferenz](migrations-v2-operations.md) für die übrigen Operationen.

## Einen Schritt schreiben

```sh
manage dbmigrate make --app customers --data-rust split_full_name \
  --tables customer --write customer.first_name,customer.last_name
```

`--tables` ist die Leseliste und `--write` die Schreibliste (`table` oder `table.column`). `make` schreibt drei
Dinge:

- die Migrationsdatei `NNNN_split_full_name.json` mit einer `data_rust`-Operation;
- den Schritt-Stub `data_steps/split_full_name.rs` mit einem Test und `pub mod split_full_name;` in
  `data_steps/mod.rs`. Der Ordner `data_steps/` liegt im Projektstamm, neben den App-Ordnern;
- die Aufforderung, einmal pro Projekt diesen Ordner vom Crate-Root aus einzubinden: `mod data_steps;`
  (oder `#[path = "../data_steps/mod.rs"] mod data_steps;`, wenn der Ordner neben `src/` liegt).
  Es gibt diese Zeile jedes Mal aus, auch wenn du sie schon eingetragen hast.

Die Operation in der Datei:

```json
{"op": "data_rust", "v": 1, "id": "split_full_name_v1",
 "tables": {"read": ["customer"], "write": ["customer.first_name", "customer.last_name"]},
 "down": "rust"}
```

| Feld | Bedeutung |
|---|---|
| `id` | Der Name des Schritts, dem unten stehenden `#[data_step]` zugeordnet. Eindeutig pro App. Ändere ihn (`_v2`) bei neuem Verhalten. |
| `tables` | `read` und `write`. Ein Schritt darf nur hier gelistete Tabellen berühren; ein Schreibeintrag ist auch ein Lesezugriff. |
| `down` | `"rust"` führt das `down` des Schritts aus; oder `{"noop": "<why>"}`; oder `{"irreversible": "<why>"}`. |
| `batch` | In Batches ausführen, siehe unten. |
| `undo` | `true` zeichnet auf, was der Schritt ändert, damit der Rollback es zurücksetzen kann, siehe unten. |
| `restores` | Einträge `table` oder `table.column`, die das `down` dieses Schritts zurückschreibt, sodass das Zurückrollen eines späteren Drops davon kein `--accept-data-loss` braucht. |
| `on_fresh` | `"run"` (Standard) oder `"skip"`: den Schritt bei einer Installation auf einer leeren Datenbank weglassen. |

Auf einer leeren Datenbank baut die Engine das endgültige Schema in einem Zug und führt danach die Schritte mit `on_fresh: "run"` aus.
Ändert eine spätere Datei eine Tabelle, die der Schritt nutzt, oder enthält die Kette eine `raw_sql`- oder `create_extension`-Operation, führt sie
stattdessen die Dateien einzeln aus.

Ein `{"noop": ...}`-down besteht `check` nur, wenn die Datei auch anlegt, was der Schritt schreibt (die Umkehrung
droppt es); sonst gib ein echtes `down`, oder unterdrücke `MV2-E028` mit einem `allow`-Eintrag samt Begründung.

## Der Schritt

```rust
use rustango::core::SqlValue;
use rustango::migrate::v2::{Batch, StepCtx, StepResult};

#[rustango::data_step(app = "customers", id = "split_full_name_v1")]
impl SplitFullName {
    async fn up(ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        let rows = ctx.table("customer")?.query().order_by("id", false).fetch(ctx).await?;
        for row in rows {
            let id = row.key("id").expect("id");
            let full = match row.get("full_name") {
                Some(SqlValue::String(s)) => s.clone(),
                _ => String::new(),
            };
            let (first, last) = match full.trim().split_once(' ') {
                Some((f, l)) => (f.to_owned(), l.trim().to_owned()),
                None => (full.trim().to_owned(), String::new()),
            };
            ctx.table("customer")?
                .query()
                .filter_eq("id", id)
                .update(ctx, &[("first_name", first.into()), ("last_name", last.into())])
                .await?;
        }
        Ok(batch.done())
    }

    async fn down(ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        ctx.table("customer")?
            .query()
            .update(ctx, &[("first_name", String::new().into()), ("last_name", String::new().into())])
            .await?;
        Ok(batch.done())
    }
}
```

`#[data_step(app, id)]` steht auf `impl Name`, deklariert `pub struct Name;` für dich und registriert den Schritt. `up` ist
Pflicht, `down` optional. Der Schritt muss in das Binary einkompiliert sein, das `dbmigrate` ausführt; ist er es nicht,
stoppen `apply` und `check` mit `MV2-E029` und nennen ähnliche IDs. Zwei Schritte mit demselben `(app, id)` werden abgelehnt.

Wissenswertes:

- **`ctx.table("name")`** liefert die Tabelle, wie sie an dieser Operation war. Es lehnt eine Tabelle außerhalb von `tables` ab, und eine,
  die an dieser Operation nicht im Zustand ist (`check` meldet einen solchen `tables`-Eintrag als `MV2-E027`).
- **Spaltennamen sind die echten Spaltennamen.** Ein Feld `ForeignKey<Customer>` namens `customer` ist die Spalte
  `customer`, nicht `customer_id`.
- **Lesen:** `.query()`, dann `filter_eq`, `filter_ne`, `filter_gt`, `filter_lt`, `filter_lte`, `filter_in`,
  `filter_is_null`, `order_by(column, desc)`, `limit(n)` (Filter werden mit AND verknüpft), dann `fetch(ctx)`,
  `count(ctx)` oder `exists(ctx)`. `fetch` liefert `HistRow`s: `get(column)`, `key(column)`, `iter()`. Eine Zelle, die
  sich nicht als Typ ihrer Spalte lesen lässt, ist ein Fehler, nie `NULL`.
- **Schreiben:** `update(ctx, &[(column, value)])` und `delete(ctx)` auf einer Abfrage; `insert`, `insert_ignore`,
  `upsert(ctx, &[conflict columns], row)` und `insert_many` auf der Tabelle. Ein `update` von `table.column` braucht diesen
  Eintrag (oder die ganze `table`) in `write`; `insert` und `delete` brauchen die ganze Tabelle. Generierte und versiegelte (sealed)
  Spalten lehnen Schreibzugriffe ab.
- **Werte sind `SqlValue`s und werden nur erweitert:** `I16` in eine `i32`- oder `i64`-Spalte, `F32` in `f64` und `Null`
  in eine nullable Spalte. Alles andere (ein `F64` in ein `decimal`, ein `I64` in ein `i32`) wird abgelehnt:
  konvertiere vorher (zum Beispiel mit `Decimal::from_f64`).
- **Auto-Schlüssel:** Lass einen automatischen Integer-Schlüssel bei einem Insert weg. Um einen zu schreiben, rufe `.reset_sequence()` auf der Tabelle auf;
  unter PostgreSQL rückt die Sequenz dann am Ende der Einheit hinter ihn. Ein automatischer UUID-Schlüssel bekommt eine v7-UUID.
- **Keine Pools.** Jeder Aufruf, der den `Pool` deiner App nimmt (ein `save()` eines Modells, ein Queryset), schlägt in einem Schritt mit
  „a migration data step cannot use a pool“ fehl; der Schritt liest und schreibt nur über `ctx`.
- **Eine fehlgeschlagene Anweisung vergiftet die Einheit.** Schlägt eine Anweisung fehl und der Schritt macht weiter, wird die Einheit trotzdem
  zurückgerollt. Um bewusst weiterzumachen, führe die riskante Anweisung in `ctx.savepoint(...)` aus, das einen Closure nimmt,
  der ein geboxtes Future liefert: Ein Fehler darin rollt auf den Savepoint zurück, und die Einheit läuft weiter.
- **Ein Panic** rollt die Einheit zurück und lässt die Migration fortsetzbar.

### `ctx.raw`

`ctx.raw(template, binds, columns)` führt eine SQL-Anweisung mit denselben Platzhaltern wie `data_sql` aus: `{{t:table}}`,
`{{c:column}}` (oder `{{c:table.column}}`) und `{{?}}` für den nächsten Wert aus `binds`. Mit `columns:
Some(("table", &["a", "b"]))` liefert es die Zeilen, dekodiert als diese Spalten dieser Tabelle; mit `None` liefert es
nichts. Es lehnt ab:

- einen Namen außerhalb von `tables`, und eine Anweisung, die (nach `UPDATE`, `INTO` oder `DELETE FROM`) eine Tabelle beschreibt, die
  `write` nicht hat;
- mehr als eine Anweisung, und `PRAGMA` (außer SQLites `PRAGMA defer_foreign_keys`);
- `BEGIN`, `COMMIT`, `ROLLBACK`, `START TRANSACTION`, `USE` und jedes `SET`, das die Einheit überdauern oder sie unter
  MySQL committen würde. Was mit der Einheit endet, läuft: PostgreSQLs `SET LOCAL`, `SET CONSTRAINTS` und
  `SET TRANSACTION`, MySQL-Benutzervariablen (`SET @x`) und temporäre Tabellen;
- unter MySQL eine Anweisung, die wie DDL beginnt (`CREATE`, `ALTER`, `DROP`, `RENAME`, `TRUNCATE`, `GRANT`, ...),
  weil MySQL sie von selbst committet. Schreibe sie als `raw_sql`-Operation mit `"tx": "autocommit"` und einer Probe.

## Batches

Ohne `batch` läuft `up` einmal auf der ganzen Tabelle, in einer Transaktion, und liefert `batch.done()`. Eine lange Verschiebung
braucht Batches: Füge der Operation ein `batch` hinzu.

```json
{"op": "data_rust", "v": 1, "id": "restock_v1",
 "tables": {"read": ["stock_level"], "write": ["stock_level.qty"]},
 "down": "rust",
 "batch": {"table": "stock_level", "key": "id", "size": 10}}
```

Eine gebatchte Verschiebung läuft, während `apply` läuft (oder der Server bootet), und die App wartet, bis sie fertig ist:
`check` warnt dafür mit `MV2-W010`, und mit `MV2-W011` oberhalb der Zeilengrenze für lange Verschiebungen. Unterdrücke W010 mit einem `allow`-Eintrag
an der Operation, wenn das so gewollt ist.

`key` ist eine Spalte einer Tabelle aus `tables`: NOT NULL, für sich allein eindeutig (der Primärschlüssel oder ein nicht partieller Unique-
Index), vom Typ `i16`, `i32`, `i64`, `string` oder `uuid`. `size` ist mindestens 1. Ein zusammengesetzter Schlüssel wird abgelehnt. Zwei
optionale Stellschrauben ändern nichts am Ergebnis: `sleep_ms` pausiert zwischen Batches, und `max_batches_per_run` stoppt
ein `apply` auf der Kommandozeile nach so vielen Batches (der nächste Lauf setzt fort; Boot und eingebettete Läufe ignorieren es, damit
`/ready` nie bei einer halb fertigen Verschiebung öffnet). `apply --max-duration <secs>` stoppt ebenfalls zwischen Batches.

Jeder Batch ist eine eigene Transaktion, und der erreichte Schlüssel wird in derselben gespeichert. Der Runner ruft `up` immer wieder auf:
Lies die Zeilen oberhalb von `batch.lo()`, höchstens `batch.size()` davon, in Schlüsselreihenfolge; ändere sie; gib
`batch.advance_to(last_key)` zurück. `advance_to(None)` (keine Zeilen) bedeutet fertig. Ein Schlüssel, der nicht weiterrückt, ist ein Fehler.

```rust
#[rustango::data_step(app = "inventory", id = "restock_v1")]
impl Restock {
    async fn up(ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        let mut q = ctx.table("stock_level")?.query().order_by("id", false);
        if let Some(lo) = batch.lo() {
            q = q.filter_gt("id", lo.clone());
        }
        let rows = q.limit(i64::try_from(batch.size()).unwrap_or(i64::MAX)).fetch(ctx).await?;
        let mut last = None;
        for r in rows {
            let id = r.key("id").expect("id");
            let qty = match r.get("qty") { Some(SqlValue::I32(n)) => *n, _ => 0 };
            ctx.table("stock_level")?
                .query()
                .filter_eq("id", id.clone())
                .update(ctx, &[("qty", SqlValue::I32(qty + 5))])
                .await?;
            last = Some(id);
        }
        Ok(batch.advance_to(last))
    }

    async fn down(ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        // A down batch covers the keys above `lo` (all, if `None`) up to and including `hi`.
        let mut q = ctx.table("stock_level")?.query().order_by("id", false);
        if let Some(lo) = batch.lo() {
            q = q.filter_gt("id", lo.clone());
        }
        let rows = q.filter_lte("id", batch.hi().expect("a down batch has hi").clone()).fetch(ctx).await?;
        for r in rows {
            let id = r.key("id").expect("id");
            let qty = match r.get("qty") { Some(SqlValue::I32(n)) => *n, _ => 0 };
            ctx.table("stock_level")?
                .query()
                .filter_eq("id", id)
                .update(ctx, &[("qty", SqlValue::I32(qty - 5))])
                .await?;
        }
        Ok(batch.done())
    }
}
```

Beim Zurückrollen läuft der Runner den Schlüsselbereich, den der Vorwärtslauf abgedeckt hat, von oben ab, in Scheiben von `size`. Dein `down`
macht nur die Schlüssel in `(lo, hi]` rückgängig und liefert `batch.done()`; der Runner ruft es für die nächste Scheibe auf. Ein gebatchtes
`down`, das `hi` ignoriert, läuft für jede Scheibe über dieselben Zeilen.

## Undo

Setze `"undo": true`, und der Schritt kann aufzeichnen, was er ändert. Beim Rollback setzt der Runner die alten Werte zurück, und
das eigene `down` des Schritts läuft nicht (behalte `"down": "rust"` und lass `down` `batch.done()` liefern).

```rust
let old = o.get("total").cloned().unwrap_or(SqlValue::Null);
ctx.undo()?
    .update("orders", "id", id.clone(), "total", old, SqlValue::Decimal(total))
    .await?;
ctx.table("orders")?.query().filter_eq("id", id).update(ctx, &[("total", SqlValue::Decimal(total))]).await?;
```

`ctx.undo()` schlägt fehl, wenn die Operation `undo` nicht setzt.

- `undo.insert(table, key_column, key)`: Der Rollback löscht diese Zeile.
- `undo.update(table, key_column, key, column, old, new)`: Der Rollback setzt den alten Wert zurück, es sei denn, der Wert ist
  nicht mehr `new` (jemand hat ihn inzwischen bearbeitet); dann wird die Zeile übersprungen. Werte werden so verglichen,
  wie die Spalte sie speichert, bei jedem Typ: ein `Decimal` mit anderer Skala (MySQL, SQLite) oder eine auf
  Mikrosekunden gekürzte Zeit gilt weiter als `new`.
- `undo.delete(table, key_column, &row)`: Übergib die Zeile, die du vor dem Löschen gelesen hast; der Rollback fügt sie wieder ein, es sei denn,
  eine Zeile mit diesem Schlüssel ist schon wieder da.

`undo` gibt es nur für `data_rust`; eine `data_sql`-Operation mit `undo` wird abgelehnt.

## Abstürze, Wiederholungen und Wiederaufnahme

- Ein abgebrochener Lauf (Stromausfall, `kill -9`) lässt die Migration auf `running`; `status` zeigt `[~]`. Das nächste `apply`
  setzt fort. Ein gebatchter Schritt macht oberhalb des gespeicherten Schlüssels weiter, sodass kein Batch zweimal läuft. Ein ungebatchter Schritt lief in einer
  Transaktion, also blieb nichts von ihm erhalten, und er beginnt von vorn. Schreibe Schritte trotzdem so, dass das erneute Ausführen eines Batches
  sicher ist: Ein Lock-Timeout oder Deadlock (und unter SQLite eine belegte Datenbank) rollt den Batch zurück und führt ihn
  erneut aus, bis zu fünfmal mit wachsender Pause.
- Ein Schritt, der einen Fehler liefert, stoppt `apply` mit diesem Fehler und lässt die Migration in `status` als `[!]` oder `[~]` stehen.
  Korrigiere den Code und führe `apply` erneut aus.
- Das Ledger hält für jeden Schritt einen Hash des Quelltexts des `impl`-Blocks. Änderst du den Code eines Schritts, der
  angewendet ist, warnt `apply` nur. Änderst du einen, der teilweise ausgeführt oder fehlgeschlagen ist, lehnt `apply` ab (`MV2-E032`): Lies die
  Änderung und führe dann `apply --accept-step-change <step id> --reason "<why>"` aus. Hilfsfunktionen, die der Schritt aufruft, gehören nicht zum
  Hash.
- `apply --plan` gibt für einen Rust-Schritt nur den Namen der Migration aus: kein SQL, denn der Code entscheidet. Eine gebatchte
  Verschiebung bekommt außerdem eine Zeile mit Tabelle, Schlüssel, Batchgröße und einer Zeilenschätzung (mit `MV2-W011` markiert oberhalb der
  Grenze für lange Verschiebungen).

## Einen Schritt testen

`make --data-rust` schreibt diesen Test neben den Schritt:

```rust
#[tokio::test]
async fn down_restores_what_up_changed() {
    let Ok(url) = rustango::env::database_url_from_env() else { return };
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("./migrations");
    let step = rustango::migrate::v2::testing::at_url(&url, &dir, "customers", "split_full_name_v1")
        .await
        .unwrap();
    step.assert_prefix_down().await.unwrap();
}
```

`testing::at_url` legt auf dem Server von `DATABASE_URL` eine eigene Wegwerf-Datenbank für den Test an (unter SQLite
eine temporäre Datei; der Login braucht `CREATE DATABASE`), baut die Tabellen so, wie sie unmittelbar vor dem Schritt
sind, auch nach einem Squash, und bindet den registrierten Schritt. Die Datenbank verschwindet mit dem Testende, daher
teilen sich mehrere Tests eine URL, auch parallel. `testing::at(&pool, ...)` macht dasselbe auf einem übergebenen Pool,
der eine leere Datenbank sein muss.

| Methode | Was sie tut |
|---|---|
| `pool()` | Der Pool der Datenbank: Befülle sie damit vor dem Schritt mit Zeilen und lies sie danach. |
| `up()` / `down()` | Führt den Schritt einmal aus, als eine Transaktion, die committet, mit einem Ganze-Tabelle-Batch (siehe unten). |
| `dump()` | Jede Zeile der Tabellen aus `tables`, in Schlüsselreihenfolge. |
| `assert_prefix_down()` | `up` und danach `down` lässt die Tabellen aus `tables` so, wie sie waren. |
| `assert_resume_equals_full()` | Ein vor dem Commit abgebrochener und dann erneut ausgeführter Lauf endet dort, wo ein vollständiger Lauf endet. |

Der generierte Test beginnt auf leeren Tabellen, beweist also nichts, bis du vorher mit `step.pool()` Zeilen einfügst.

Ein ungebatchter Schritt, und jeder Schritt, den diese Hilfsfunktionen ausführen, bekommt einen Ganze-Tabelle-Batch: `lo()` ist `None` und `size()` ist
`u64::MAX`. Begrenze `size()`, bevor du es in ein `LIMIT` umwandelst, wie das Batch-Beispiel es tut; ein bloßes `size() as i64`
ist negativ.
