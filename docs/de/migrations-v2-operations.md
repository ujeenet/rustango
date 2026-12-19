# Migrations-Engine v2: alle Operationen

Eine v2-Migration ist eine JSON-Datei in `<app>/migrations/` (oder `migrations/`). `make` schreibt die Schema-Operationen für dich.
Daten-, Raw-SQL-, Adopt- und rename-table-Operationen schreibst du von Hand in eine neue Datei und führst dann `check` aus. Diese Seite listet
jede Operation, die eine Datei enthalten kann, mit ihren Feldern und einem Beispiel. Die Verben stehen in [Engine v2](migrations-v2.md).

## Die Datei und der Operations-Umschlag

```json
{"engine": 2, "format": 1, "id": "0003_add_slug", "app": "blog", "target": "tenant",
 "parents": ["0002_fields"], "phase": "expand",
 "operations": [ ... ]}
```

| Feld | Bedeutung |
|---|---|
| `engine`, `format` | `2` und `1`; `format` ist `2` bei einer Datei mit `move_table` oder einem platzierten Checkpoint. Ein höheres `format` wird mit „upgrade rustango“ abgelehnt. |
| `id` | `<NNNN>_<slug>`: vier oder mehr Ziffern, dann ein Slug in Kleinbuchstaben mit höchstens 50 Bytes. Sie muss dem Dateinamen ohne `.json` entsprechen. Der Slug ist nie `auto`. |
| `app` | Das App-Label: eines pro Ordner, und jedes Label in einem Ordner. |
| `target` | `tenant` (Standard), `registry`, `every_database` oder `database`. Siehe [Engine v2](migrations-v2.md). Eine `database`-Datei nennt zusätzlich `"database"`. |
| `parents` | Die vorherige Datei dieser App. Ein Leaf pro App: Zwei Leaves sind `MV2-E007` (`make --merge`). |
| `depends_on` | Dateien anderer Apps, die zuerst laufen müssen, als `"app:id"`. |
| `phase` | `expand` (Standard) oder `contract`. Contract-Dateien enthalten die Drops. |
| `offline` | `true` erlaubt, dass eine gebatchte Datenoperation und eine Contract-Operation sich eine Datei teilen. |
| `requires` | Unter Tenancy: `"registry:<app>:<id>"` in einer Tenant-Datei, `"tenants:<app>:<id>"` in einer Registry-Datei (eine bloße `<id>` geht auch). Die Datei wartet, bis diese Migration dort gelaufen ist. |
| `tx` | `"none"` führt jede Operation in einer eigenen Transaktion aus; standardmäßig fassen PostgreSQL und SQLite aufeinanderfolgende Schemaoperationen zusammen. |
| `allow` | Wie das `allow` einer Operation, für jede Operation der Datei. |
| `operations` | Die Operationen, in Reihenfolge. |

Zahlen in einer Datei sind ganze Zahlen. Schreibe eine Dezimalzahl als String.

Jede Operation trägt `"op"` und `"v"`, 1, außer sie platziert eine Tabelle (`schema`, `move_table`): dann 2. Ein höheres `v` wird mit „upgrade rustango“ abgelehnt. Zwei optionale Schlüssel passen an jede
Operation. `allow` ist `[{"code": "MV2-E028", "reason": "..."}]` und unterdrückt diese Prüfung für die Operation; auch `MV2-W010` (eine
gebatchte Verschiebung läuft inline) nimmt es an. `tx`: `"autocommit"` (nur bei `raw_sql`) führt die Operation außerhalb einer Transaktion aus;
`"own"` hält sie aus der Transaktion heraus, die sie mit ihren Nachbarn teilen würde. Datenoperationen laufen immer in einer
Transaktion. Das `restore` eines Drops ist `"shape_only"` (Standard) oder `"archive"`.

Namen haben höchstens 63 Bytes. Das `{"scope": ...}` einer Tabelle muss dem `target` der Datei entsprechen.

Eine Spalte ist ein Objekt mit `column`, `ty` und `nullable` und optional den Schlüsseln aus der folgenden Tabelle. Die Typ-
Tokens sind `i16`, `i32`, `i64`, `f32`, `f64`, `bool`, `string`, `datetime`, `date`, `time`, `uuid`, `json`,
`decimal` (oder `decimal(P,S)`, aus `max_digits` / `decimal_places`) und `binary`, dazu die nur für PostgreSQL.

| Spaltenschlüssel | Bedeutung |
|---|---|
| `max_length` | `VARCHAR(n)`-Länge für `string`. |
| `primary_key`, `auto` | Der Primärschlüssel; `auto` ist der generierte Integer-Schlüssel. Nur der Primärschlüssel kann `auto` sein. |
| `default` | SQL-Text nach `DEFAULT`, auf jedem Backend unverändert geschrieben. |
| `portable_default` | `now`, `true`, `false`, `empty_object` oder `empty_array`: Jedes Backend schreibt es auf seine Weise. Nie neben `default`. |
| `generated_as`, `comment` | Ein Ausdruck für eine generierte Spalte; ein Spaltenkommentar. |
| `case_insensitive`, `sealed` | Text ohne Groß-/Kleinschreibung; eine versiegelte (sealed) Spalte, die Datenschritte nie roh schreiben. |
| `fk` | Nur in den Feldern von `create_table`: `{"name", "to", "on", "on_delete", "to_ty"}`, siehe Fremdschlüssel unten. |

## Tabellen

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

`"schema": "data_warehouse"` neben `name` legt die Tabelle über ihren logischen Namen in eine andere Datenbank (Postgres: ein Schema); siehe [Tabellen in einer anderen Datenbank](migrations-v2.md#tabellen-in-einer-anderen-datenbank). `indexes` und `checks` haben dieselben Formen wie `add_index` und `add_check` weiter unten. Ein FK braucht einen Index, dessen
erste Spalten die Spalten des FK sind (`MV2-E012`). Das Zurückrollen droppt die Tabelle samt Zeilen.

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

`was` muss der Tabelle entsprechen, wie die früheren Dateien sie gebaut haben, bis hin zu den PostgreSQL-Schlüssel- und Sequenznamen; lass daher
`make` diese Operation schreiben (Modell entfernen, `make` ausführen) und kopiere nichts von Hand. Kein FK darf noch auf die Tabelle zeigen
(droppe ihn zuerst). Das Zurückrollen legt sie leer neu an und braucht `--accept-data-loss`.

### rename_table

```json
{"op": "rename_table", "v": 1, "from": "coupon", "to": "discount"}
```

Geht eine Tabelle, während eine mit einer gemeinsamen Spalte kommt, lehnt `make` ab, bis du sagst, was gemeint ist:
`make --rename coupon:discount` schreibt diese Operation und behält die Zeilen, `--no-rename` schreibt `drop_table` und
`create_table`. FKs, die auf die Tabelle zeigen, folgen ihr. Unter PostgreSQL wird die zugehörige Sequenz umbenannt;
Primärschlüssel-, Unique-, Check- und FK-Constraints behalten ihre alten Namen, und `make` behält sie ebenfalls.

### move_table

```json
{"op": "move_table", "v": 2, "table": "facts", "from": null, "to": "data_warehouse"}
```

Verschiebt eine Tabelle zwischen logischen Schemas; `null` ist die eigene Datenbank des Tenants. `from` muss der aktuelle Ort der Tabelle sein. Zeilen, Schlüssel, Indizes und FKs ziehen mit. MySQL führt `RENAME TABLE` aus (als eigene Einheit, sodass ein abgebrochener Lauf per Probe fortsetzt); Postgres führt `ALTER TABLE … SET SCHEMA` aus. SQLite lehnt sie ab (`MV2-E035`). Sie ist eine Contract-Operation wie eine Umbenennung, und der Rollback tauscht `from` und `to`. Davor wird das Zielschema auf Namen geprüft, die die Tabelle mitbringt (`MV2-E037`), und eine MySQL-Tabelle mit Triggern wird abgelehnt: Lösch sie, verschieb, leg sie neu an.

### alter_table_comment

```json
{"op": "alter_table_comment", "v": 1, "table": "gift_card", "from": "Prepaid cards", "to": null}
```

`from` muss der aktuelle Kommentar sein (`null`, wenn keiner).

## Spalten

### add_column

```json
{"op": "add_column", "v": 1, "table": "product",
 "column": {"column": "price_cents", "ty": "i64", "nullable": false}, "fill": "0"}
```

Eine NOT-NULL-Spalte auf einer bestehenden Tabelle braucht einen `default` oder ein `fill` (`MV2-E011`). `fill` ist ein SQL-Wert, der
in die bestehenden Zeilen geschrieben wird; ein Default bleibt nicht zurück. Die Spalte darf kein Primärschlüssel oder `auto` sein und
keinen `fk` tragen: Füge die Spalte hinzu, dann einen Index darauf, dann `add_fk`.

### drop_column

```json
{"op": "drop_column", "v": 1, "table": "customer", "column": "full_name",
 "was": {"column": "full_name", "ty": "string", "max_length": 200, "nullable": false},
 "restore": "archive"}
```

`was` muss der Spalte im Zustand entsprechen. Droppe zuerst ihren FK. Eine Primärschlüsselspalte kann nicht gedroppt werden. `restore`
ist `"archive"` oder entfällt. Mit `"archive"` kopiert der Vorwärtslauf Schlüssel und Werte in eine Tabelle namens
`__rustango_archive_<hash>`, und der Rollback fügt die Spalte wieder hinzu und füllt sie neu, auch bei einer NOT-NULL-Spalte ohne
Default. Ein Archiv über 256 MiB braucht `apply --accept-archive-size`. Das Archiv braucht einen einspaltigen Primärschlüssel.
`make` schreibt `restore` nicht: Füge es von Hand hinzu.

### rename_column

```json
{"op": "rename_column", "v": 1, "table": "product", "from": "title", "to": "name"}
```

`make` schreibt das, wenn du `--rename product.title:name` übergibst. Eine CHECK-Constraint, die die Spalte nennt, blockiert es
(`MV2-E3959`): Schreibe `drop_check` davor und `add_check` mit dem neuen Text danach.

### alter_column

```json
{"op": "alter_column", "v": 1, "table": "orders", "column": "total",
 "changes": {"ty": {"from": "f64", "to": "decimal"}}}
```

`changes` enthält beliebige von `ty`, `nullable`, `default`, `portable_default`, `max_length`, `comment`,
`case_insensitive` und `sealed`, jeweils als `{"from": ..., "to": ...}`. Jedes `from` muss dem Zustand entsprechen. Änderungen an
`primary_key`, `auto` oder `generated_as` werden nicht unterstützt, und eine Typänderung unter einem FK wird abgelehnt
(`MV2-E3780`): Droppe den FK davor und füge ihn danach wieder hinzu. `using` und `using_down` sind nicht aktiviert.

## Indizes und Checks

### add_index

```json
{"op": "add_index", "v": 1, "table": "post", "name": "post_title_trgm", "columns": ["title"],
 "method": "gin", "skipped_on": ["mysql", "sqlite"]}
```

Die Index-Schlüssel stehen neben `op` und `table`: `name`, `columns` und optional `unique`, `method` (Standard
`btree`), `where` (ein partieller Index), `include`, `constraint` (eine UNIQUE-Constraint, nicht nur ein Index),
`skipped_on` und `concurrently`. `skipped_on` listet Backends, die den Index nicht bauen können; Render, Probe und Drift
überspringen ihn dort, und ein Backend, das ihn nicht bauen kann, ohne gelistet zu sein, ist ein Fehler. Unter PostgreSQL wird ein Index auf einer
bestehenden Tabelle `CONCURRENTLY` gebaut, außer du schreibst `"concurrently": false`.

### drop_index

```json
{"op": "drop_index", "v": 1, "table": "product_image", "name": "product_image_product_idx",
 "was": {"name": "product_image_product_idx", "columns": ["product"]}}
```

`was` ist der Index, wie er besteht. Ein Index, der als einziger einen FK abdeckt, kann nicht gedroppt werden: Droppe zuerst den
FK. `concurrently` funktioniert wie bei `add_index`.

### rename_index

```json
{"op": "rename_index", "v": 1, "table": "post", "from": "post_title_idx", "to": "post_name_idx"}
```

### add_check

```json
{"op": "add_check", "v": 1, "table": "stock_level", "name": "stock_qty_nonneg", "expr": "qty >= 0"}
```

Entweder `expr` (SQL, auf jedem Backend unverändert ausgeführt) oder `column` mit `min` und/oder `max` (ganze Zahlen, pro
Backend gequotet). Unter SQLite wird ein Check durch Neuaufbau der Tabelle hinzugefügt.

### drop_check

```json
{"op": "drop_check", "v": 1, "table": "stock_level", "name": "stock_qty_nonneg", "was": "qty >= 0"}
```

`was` ist der SQL-String, oder `{"column": "qty", "min": 0}` für einen Bereich.

## Fremdschlüssel

Ein FK ist `{"name", "to", "on", "on_delete", "to_ty"}`: `to` und `on` sind die Zieltabelle und ihre Primär- oder Unique-
Spalte; `on_delete` ist `no_action` (Standard), `restrict`, `cascade`, `set_null` oder `set_default`; `to_ty` ist
der Typ der Zielspalte, nur nötig bei einem Ziel, das eine Framework-Tabelle ist. Eine Tenant-Tabelle kann nicht auf eine
Registry-Tabelle zeigen (`MV2-E030`). Unter PostgreSQL läuft das Hinzufügen eines FK zu einer bestehenden Tabelle erst als `NOT VALID` und wird dann
in einem eigenen Schritt validiert; unter SQLite wird die Tabelle neu aufgebaut.

### add_fk

```json
{"op": "add_fk", "v": 1, "table": "product", "column": "supplier",
 "fk": {"name": "product_supplier_fkey", "to": "supplier", "on": "id"}}
```

Die Spalte und ein Index, der mit ihr beginnt, müssen existieren. Das Ziel des FK muss ein Primär- oder Unique-Schlüssel desselben
Typs sein.

### drop_fk

```json
{"op": "drop_fk", "v": 1, "table": "product", "column": "supplier",
 "was": {"name": "product_supplier_fkey", "to": "supplier", "on": "id"}}
```

### add_composite_fk und drop_composite_fk

```json
{"op": "add_composite_fk", "v": 1, "table": "line",
 "fk": {"name": "line_parent_fkey", "columns": ["pa", "pb"], "to": "parent", "on": ["a", "b"]}}
```

`drop_composite_fk` nimmt `table` und `was`, dasselbe Objekt. Das Zurückrollen eines `drop_table` einer Tabelle mit einem
zusammengesetzten FK ist nicht aktiviert.

## SQL-Operationen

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

| Schlüssel | Bedeutung |
|---|---|
| `id` | Ein Name für die Operation. |
| `up`, `down` | Eine Anweisung pro Backend: `postgres`, `mysql`, `sqlite` oder `any`. Ein Text ist ein String oder eine Liste von Zeilen, mit Zeilenumbrüchen verbunden. Ein Backend mit `null` oder ohne Eintrag führt nichts aus. Der Rollback führt `down` aus; fehlt ein `down` für ein Backend, auf dem `up` lief, ist der Rollback blockiert. |
| `state` | Pflicht. Die Schema-Operationen, die das SQL ausführt (`add_index`, `create_table`, ...), damit Replay und `check --drift` davon wissen. `[]`, wenn das SQL keine Tabelle, Spalte, keinen Index, Check oder FK ändert. Der Rollback kehrt sie um. |
| `tx` | `"autocommit"` führt die Anweisung außerhalb der Transaktion der Migration aus. |
| `probe` | Pflicht mit `tx: "autocommit"`. Siehe unten. |

Jede Operation ist eine Anweisung: Ein `;` in Anführungszeichen, Kommentaren, `$$`-Rümpfen und im `BEGIN ... END`-Rumpf
eines Triggers (SQLite, MySQL) zählt nicht. `PRAGMA` wird abgelehnt, außer SQLites `PRAGMA defer_foreign_keys` in einer
Transaktion. In einer Transaktion werden `BEGIN`, `COMMIT`, `ROLLBACK`, `SET` und `USE` abgelehnt; was mit der Einheit
endet, ist erlaubt: PostgreSQLs `SET LOCAL`, `SET CONSTRAINTS` und `SET TRANSACTION`, MySQL-Benutzervariablen (`SET @x`)
und temporäre Tabellen. Unter MySQL wird alles andere, was MySQL von selbst committet (`CREATE`, `ALTER`, `DROP`, ...),
abgelehnt: Markiere diese als `autocommit`. Das SQL einer Tenant-Datei darf kein anderes Schema nennen (`MV2-E031`).

**Was eine Probe bedeutet.** Eine Autocommit-Anweisung committet von selbst, ein Lauf, der in diesem Moment stirbt, hinterlässt die
Datenbank also in einem unbekannten Zustand. Beim nächsten Lauf fragt die Engine die Probe, ob die Wirkung der Anweisung vorhanden ist:

- `{"sql": {...}}`: deine Abfrage, eine pro Backend. **Kommt eine Zeile zurück, gilt die Anweisung als erledigt**; keine Zeile heißt, die Anweisung ist nicht
  passiert, also läuft sie erneut. (Die Engine zählt die Zeilen deiner Abfrage als Subquery.)
- `{"idempotent": true}`: Die Anweisung ist zweimal ausführbar, also läuft sie einfach erneut.
- `"state"`: Vergleicht die Datenbank mit den `state`-Operationen. Alle vorhanden heißt erledigt, keine vorhanden heißt erneut ausführen,
  eine Mischung wird mit der Liste der Unterschiede abgelehnt. Braucht ein nicht leeres `state`.

`tx: "autocommit"` gehört zur Operation, nicht zu einem Backend, es gilt also auf jedem Backend, für das die Operation SQL hat, und
jedes davon braucht eine Probe: Schreibe die `sql`-Probe für alle, oder nutze `idempotent` oder `state`. Ohne Probe
lässt sich die Operation nicht rendern, mit `MV2-E019`.

### state_only

```json
{"op": "state_only", "v": 1, "reason": "the index was built by hand on every server",
 "ops": [{"op": "add_index", "v": 1, "table": "post", "name": "post_slug_idx", "columns": ["slug"]}]}
```

Zeichnet Schema-Operationen im Zustand auf und führt kein SQL aus. Die `ops` sind nur Schema-Operationen (kein `raw_sql`, kein `state_only`).
Die Datenbank muss bereits übereinstimmen, sonst meldet es `check --drift`. Auch der Rollback führt nichts aus.

## Datenoperationen

### data_sql

```json
{"op": "data_sql", "v": 1, "id": "fill_slug_v1",
 "tables": {"read": ["post"], "write": ["post.slug"]},
 "up": {"any": "UPDATE {{t:post}} SET {{c:slug}} = LOWER({{c:title}}) WHERE {{c:slug}} IS NULL AND {{batch_range}}"},
 "down": {"any": "UPDATE {{t:post}} SET {{c:slug}} = NULL"},
 "batch": {"table": "post", "key": "id", "size": 1000}}
```

| Schlüssel | Bedeutung |
|---|---|
| `id` | Der Name des Schritts. |
| `tables` | `read` und `write` (`table` oder `table.column`). Das SQL darf nur diese nennen. |
| `up` | Eine Anweisung pro Backend, oder `any`. `{{t:table}}` und `{{c:column}}` sind gequotete Namen, gegen `tables` geprüft; `{{?}}` ist der nächste Wert aus `binds`. |
| `binds`, `down_binds` | `[{"ty": "string", "value": "x"}]`: die Werte für `{{?}}`, typisiert durch ein Spaltentyp-Token. |
| `down` | SQL wie `up`, `{"noop": "<why>"}` oder `{"irreversible": "<why>"}`. Ein `noop` besteht `check` nur, wenn dieselbe Datei die Tabelle oder Spalte anlegt, die die Operation schreibt; sonst `MV2-E028`. |
| `batch` | `{"table", "key", "size"}`, plus optional `sleep_ms` und `max_batches_per_run`. Die Anweisung muss `{{batch_range}}` dort enthalten, wo die Zeilen gewählt werden. Die Regeln für `key` stehen auf der Seite [Datenschritte](migrations-v2-data-steps.md). |
| `restores` | Einträge (`table`, `table.column`), die `down` zurückschreibt, sodass ein späterer Drop davon ohne `--accept-data-loss` zurückgerollt werden kann. |
| `on_fresh` | `"run"` (Standard) oder `"skip"`. |

### data_rust

```json
{"op": "data_rust", "v": 1, "id": "recompute_totals_v1",
 "tables": {"read": ["orders", "order_line"], "write": ["orders.total"]},
 "down": "rust",
 "batch": {"table": "orders", "key": "id", "size": 10},
 "undo": true}
```

Dieselben Schlüssel wie `data_sql`, ohne `up`, `binds` und `down_binds`: Der Code ist der `#[data_step]` mit dieser `id`,
`down` ist `"rust"`, `{"noop": ...}` oder `{"irreversible": ...}`, und `undo` zeichnet Änderungen für den Rollback auf. Siehe
[Rust-Datenschritte](migrations-v2-data-steps.md).

## Adopt-Operationen

### adopt_table

```json
{"op": "adopt_table", "v": 1,
 "table": {"name": "gift_card", "scope": "tenant",
  "fields": [{"column": "id", "ty": "i64", "nullable": false, "primary_key": true, "auto": true},
             {"column": "code", "ty": "string", "max_length": 40, "nullable": false}]},
 "indexes": [{"name": "gift_card_code_key", "columns": ["code"], "unique": true, "constraint": true}]}
```

Dieselben Schlüssel wie `create_table`. Existiert die Tabelle, wird sie gegen diese Definition geprüft und es läuft kein DDL; existiert sie
nicht, wird sie angelegt. Siehe [eine von Hand angelegte Tabelle übernehmen](migrations-v2-adopt.md).

### adopt_column

```json
{"op": "adopt_column", "v": 1, "table": "customer",
 "column": {"column": "phone", "ty": "string", "max_length": 30, "nullable": true},
 "indexes": [{"name": "customer_phone_idx", "columns": ["phone"]}]}
```

Dasselbe für eine Spalte und die Indizes darauf: Jeder wird geprüft, wenn vorhanden, und angelegt, wenn er fehlt. Die Spalte
darf keinen `fk` tragen; füge einen mit `add_fk` hinzu.

## Framework- und Erweiterungsoperationen

### create_extension

```json
{"op": "create_extension", "v": 1, "name": "citext", "skipped_on": ["mysql", "sqlite"]}
```

Nur PostgreSQL: Auf einem anderen Backend braucht es `skipped_on`, sonst schlägt dieses Backend mit `MV2-E010` fehl. Es führt
`CREATE EXTENSION IF NOT EXISTS` aus. Unter Tenancy liegt die Erweiterung im Schema `extensions`, schreibe also kein
`schema`. Ein Rollback darüber hinaus wird blockiert. `make` schreibt eine für `citext` in eine `every_database`-Datei,
sobald eine case-insensitive Spalte sie zuerst braucht. `check --drift` meldet eine Erweiterung aus dem Zustand, die
PostgreSQL fehlt. Mit Tenants im Schema-Modus würde ein `create_extension` in einer `tenant`-Datei die Erweiterung im
Schema des ersten Tenants anlegen: `migrate` und das Anlegen eines Tenants lehnen es ab, solange die Erweiterung nicht
schon in `extensions` liegt. Deklariere sie in einer `every_database`-Datei.

### extern_table

```json
{"op": "extern_table", "v": 1, "table": "rustango_user", "owner": "system",
 "columns": [{"name": "id", "ty": "i64", "unique": true}]}
```

Deklariert eine Tabelle, die diese Kette nicht besitzt, sodass ein FK darauf zeigen und `data_sql` sie nennen kann. `columns` listet die
Spalten, die du nutzt (`unique: true`, wenn ein FK sie anzielt), und `unique_sets` listet Unique-Schlüssel über mehrere Spalten. `owner` ist
`system` für die Tabellen des Frameworks, die `make` für dich deklariert. Eine Datei darf Zeilen einer solchen Tabelle schreiben, sie aber nicht
anlegen, ändern, droppen oder umbenennen (`MV2-E034`).

Brauchst du später eine weitere Spalte derselben Tabelle? Schreibe ein zweites `extern_table` nur mit dieser Spalte; `make` macht es genauso.
Es fügt nur hinzu. Gibt es einer bekannten Spalte einen anderen Typ oder der Tabelle ein anderes `schema` oder einen anderen `owner`, wird die Datei abgelehnt.

## Nicht aktivierte Operationen

`alter_check`, `rename_constraint`, `add_exclusion`, `drop_exclusion`, `create_m2m`, `drop_m2m` und `verify` sind
im Format benannt, werden aber derzeit abgelehnt (`MV2-E004`), ebenso `verify` an einer Datenoperation. Eine Viele-zu-viele-Verknüpfungstabelle ist ein
gewöhnliches `create_table`. Einen Squash- oder Adopt-Checkpoint schreiben `squash` und `adopt`; schreibe keinen von Hand.
