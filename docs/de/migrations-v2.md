# Migrations-Engine v2: `manage dbmigrate`

Engine v2 ist die Migrations-Engine, die du nutzen solltest. Jeder Migrationsbefehl läuft über `manage dbmigrate <verb>`.
Ein Projekt aus `cargo rustango new` startet auf Engine v2 (seine `migrations/0001_initial.json` ist die erste v2-Datei).
Ein älteres Projekt wechselt einmal mit `adopt`; danach lehnen die Verben von Engine v1 es ab.

Engine v1 (`manage migrate`, `makemigrations`) ist bei 1.0 eingefroren: nur noch Fehlerkorrekturen. Neue Funktionen
kommen nur in Engine v2.

Engine v2 läuft auf PostgreSQL, SQLite und MySQL 8.0.16+. MariaDB wird nicht unterstützt: Jedes Verb, auch
`adopt`, lehnt einen MariaDB-Server ab, bevor es etwas schreibt. Ein MariaDB-Projekt bleibt bei Engine v1.

Engine v2 entstand unter der Leitung von [Aleksandr Pastukhanov](https://github.com/apastukhanov). Danke, Aleksandr.

## Warum Engine v2

- **Fortsetzbare Läufe.** Ein Lauf vermerkt jede fertige Einheit. Ein Absturz, SIGTERM oder `--max-duration` hält ihn
  sauber an (Exit 75), und der nächste Lauf macht dort weiter.
- **Expand und Contract.** `make` legt Drops, Umbenennungen, Verschiebungen und NOT NULL auf einer bestehenden Spalte in
  eine zweite Datei mit `phase: contract`, damit alter und neuer Code bei einem Rolling Deploy nebeneinander laufen.
- **Rust-Datenschritte.** Eine Datenänderung ist eine `#[data_step]`-Funktion mit Batches, Undo, Wiederaufnahme und Test.
  Siehe [Rust-Datenschritte](migrations-v2-data-steps.md).
- **Geplante Rollbacks.** `down` plant das ganze Rollback, bevor etwas läuft, `--plan` gibt es aus, und
  Wiederaufnahme-Proben prüfen, wo jede Einheit wirklich geschrieben hat. Siehe [Zurückrollen](migrations-v2-rollback.md).
- **Drift-Prüfung.** `check --drift` vergleicht die Datenbank mit dem Zustand ihrer angewendeten Dateien.
- **Drei Backends.** PostgreSQL, MySQL 8.0.16+ und SQLite, mit Defaults, die auf allen gleich lauten müssen
  (`--backends`, [portable Defaults](#portable-defaults)).
- **Fleet-Läufe unter Tenancy.** Ein `apply` migriert die Registry, dann jeden Tenant, mit Canaries, Parallelität und
  Fehlerbudget. Siehe [Unter Tenancy](#unter-tenancy).
- **Schema-Aliase.** Ein Modell kann in einem anderen Schema oder einer anderen Datenbank liegen, die jeder Tenant per
  Namen auflöst. Siehe [Tabellen in einer anderen Datenbank](#tabellen-in-einer-anderen-datenbank).
- **Kubernetes-Jobs.** Ein Exit-Code pro Ergebnis, Boot-Modi und Probes. Siehe [Deployment auf Kubernetes](deploying-kubernetes.md).

Kommst du von Engine v1? Siehe [Wechsel von Engine v1 zu v2](migrations-v2-switch.md).


- [Alle Operationen](migrations-v2-operations.md): jede Operation, die eine Datei enthalten kann, mit Feldern und einem Beispiel.
- [Rust-Datenschritte](migrations-v2-data-steps.md): `#[data_step]`, Batches, Undo, Wiederaufnahme und Tests.
- [Wechsel von Engine v1](migrations-v2-switch.md): `adopt`, Vorabprüfungen, Tenancy und Rollback-Grenzen.
- [Eine von Hand angelegte Tabelle](migrations-v2-adopt.md): `adopt_table` und `adopt_column`, der Ersatz für `--fake`.
- [Zurückrollen](migrations-v2-rollback.md): `down N`, `down --to`, zurück auf null, `--cascade`.
- Release-Tests: die [Testmatrix](https://github.com/ujeenet/rustango/blob/main/docs/migrations-v2-test-matrix.md) und das [Praxis-Runbook](https://github.com/ujeenet/rustango/blob/main/docs/migrations-v2-test-runbook.md) (Englisch).

## Verben

| Verb | Was es tut |
|---|---|
| `make [name]` | Schreibt die nächste Datei aus deinen Modellen. Contract-Operationen (Drops, Umbenennungen, Verschiebungen, NOT NULL auf einer bestehenden Spalte) landen in einer zweiten Datei mit `phase: contract`. |
| `apply [<id>]` | Wendet ausstehende Dateien an und setzt einen abgebrochenen Lauf fort. Mit einer ID wendet es nur diese Datei und ihre Vorfahren an (Eltern, `depends_on`). `--plan` gibt das SQL aus und führt nichts aus. `<app>:<id>` nennt die App; siehe [Gezieltes Apply](#gezieltes-apply). |
| `down [N]` / `down --to <id>` | Rollt die letzten N Dateien zurück, oder die Nachfahren von `<id>`. Wird vollständig geplant, bevor etwas läuft; `--plan` gibt diesen Plan aus und führt nichts aus. |
| `status` | Listet angewendete, ausstehende und teilweise angewendete Dateien. |
| `check` | Prüft Dateien, Defaults und Datenschritte; online warnt es auch vor langen Verschiebungen und vor einer Contract-Datei, die zusammen mit ihrer Expand-Datei ausgeliefert wird (`MV2-W012`). |
| `check --drift` | Vergleicht die Datenbank mit dem Zustand ihrer angewendeten Dateien. |
| `sql <id>` | Gibt das SQL aus, das eine Datei auf dem Backend dieser Datenbank ausführt (unter Tenancy auf jedem verwendeten Backend); `--dialect pg\|mysql\|sqlite\|all` wählt andere. |
| `adopt` | Stellt ein Engine-v1-Projekt um: ein Checkpoint pro App und Target, danach verschwinden die v1-Dateien. |
| `squash <app> <from>..<to>` | Ersetzt die Kette einer App ab ihrer Wurzel durch einen Checkpoint. |
| `squash --prune <checkpoint>` | Löscht die ersetzten Dateien, sobald jede Datenbank (unter Tenancy jeder Tenant) den Checkpoint ausgeführt hat. |

Eine `<id>` ist `<app>:<id>` (`orders:0002_fields`) oder eine bloße ID. Eine bloße ID, die mehrere Apps haben, wird abgelehnt; die Meldung nennt jede `<app>:<id>`.

## Flags

| Flag | Verb | Bedeutung |
|---|---|---|
| `--app <app>` | `make`, `squash --prune` | Im Ordner dieser App arbeiten. |
| `--rename t.old:new` / `--no-rename` | `make` | Ein Drop und ein Add desselben Typs: Daten behalten, oder droppen und neu anlegen. |
| `--rename old_table:new_table` | `make` | Eine Tabelle geht, und eine mit einer gemeinsamen Spalte kommt: `rename_table` behält die Zeilen (die Tabelle behält ihre Constraint-Namen). Ohne das Flag, oder `--no-rename`, lehnt `make` ab. |
| `--fill t.c=<sql>` | `make` | Wert, den eine neue NOT-NULL-Spalte in bestehende Zeilen schreibt. Ein `--fill` für eine Spalte, die schon existiert, wird abgelehnt. |
| `--no-split` | `make` | Contract-Operationen in derselben Datei lassen. |
| `--merge` | `make` | Schreibt eine Merge-Datei über zwei Leaves. Zweige, die nicht kommutieren, werden abgelehnt (`MV2-E033`). |
| `--rebase <id> [--force]` | `make` | Verschiebt ein Leaf auf das andere. Abgelehnt, sobald eine Datenbank es ausgeführt hat oder ein Remote-Branch es hat. |
| `--data-rust <name> [--tables a,b] [--write a,b]` | `make` | Schreibt eine `data_rust`-Operation, ihren Schritt-Stub und einen Test. `--tables` ist die Leseliste, `--write` die Schreibliste. Siehe [Rust-Datenschritte](migrations-v2-data-steps.md). |
| `--check` | `make` | Schlägt fehl, wenn die Modelle Änderungen haben, die keine Datei enthält. |
| `--backends pg,mysql,sqlite` | `make`, `check` | Die Backends, auf denen das Projekt läuft; jeder Default muss auf allen derselbe String sein. Standard: das verbundene. |
| `--plan` / `--dry-run` | `apply`, `down` | Ausgeben, was laufen würde; nichts schreiben. |
| `--allow-rollback` | `apply` | Erlaubt, dass `apply <earlier id>` zurückrollt. |
| `--resume-forward` | `apply` | Führt eine halb zurückgerollte Datei wieder vorwärts. |
| `--accept-drift <reason>` | `apply` | Zeichnet einen Adopt-Checkpoint über einer Datenbank auf, die von ihm abweicht. |
| `--accept-step-change <step id> --reason <why>` | `apply` | Setzt einen teilweise ausgeführten oder fehlgeschlagenen `data_rust`-Schritt fort, dessen Code sich geändert hat. |
| `--accept-archive-size` | `apply` | Erlaubt einem Drop mit `"restore": "archive"`, mehr als 256 MiB zu archivieren. |
| `--accept-failover <reason>` | `apply` | Setzt nach einem MySQL-Failover fort, ohne die aufgezeichnete DDL-Session zu beenden. |
| `--accept-data-loss` | `down` | Erlaubt einen Rollback, der gedroppte Tabellen oder Spalten leer neu anlegt. |
| `--cascade` | `down --to` | Rollt auch Abhängige in anderen Apps zurück. |
| `--max-duration <secs>` | `apply` | Hält nach dieser Zeit zwischen Batches an; der nächste Lauf setzt fort. |
| `--offline` | `check` | Überspringt die Prüfungen, die eine Datenbank brauchen. |
| `--assume-all-applied` | `squash --prune` | Löscht, ohne die Datenbanken zu prüfen. |
| `--database <alias>` | `apply`, `down`, `status` | Arbeitet auf der `database`-Kette dieser konfigurierten Datenbank. |
| `--registry`, `--tenant <slug>`, `--all-tenants` | `down` (Tenancy) | Was zurückgerollt wird; eines ist Pflicht. Tenants werden vor der Registry zurückgerollt. |
| `--abandon-fleet-run` | `apply`, `down` (Tenancy) | Ersetzt einen unfertigen Fleet-Lauf, statt abzulehnen. |
| `--table-lock-timeout <secs>` | jedes Verb, das migriert | Wie lange eine Anweisung auf eine Sperre wartet; hat Vorrang vor `[migrate] table_lock_timeout_secs` (5 s). |

Ein Flag, das ein Verb nicht kennt, wird abgelehnt; es läuft nichts.

SIGTERM oder Strg-C während `apply` oder `down` (oder eines Engine-v2-Boots) beendet die laufende Einheit, vermerkt ein
`stopped`-Ereignis und beendet mit 75; der nächste Lauf setzt fort (ein gestopptes `down` lässt seine Zeile auf
`rolling_back`). `--max-duration` und `max_batches_per_run` stoppen genauso, ebenfalls mit 75, nie mit 0. Die Exit-Codes
stehen in [manage.md](manage.md#exit-codes): 0 fertig, 65 verweigert, 69 Lock verloren oder Warten abgelaufen, 75
fortsetzbar, 1 jeder andere Fehler. Ein Rollback erneuert seinen Heartbeat wie ein `apply`. Ein startendes Replikat wartet auf
das Migrate-Lock, solange der Heartbeat des Halters frisch ist (alle 30 s erneuert), und beendet sich nur dann mit einem
Wert ungleich null, wenn er älter ist als `[migrate] boot_stale_after_secs` (120 s); `[server] migrate_lock_timeout_secs`
gilt nur für Engine v1. Unter SQLite hält eine lange Einheit das eine Schreib-Lock, daher schreibt der Halter seinen
Heartbeat zusätzlich in eine Datei neben der Datenbank (`<db-Datei>-rgo-beat`, am Ende des Laufs gelöscht); der Wartende liest diese.

Der Lauf prüft die Session seines Locks alle 2 s; eine Prüfung ohne Antwort binnen 10 s (ein stumm gewordener Netzwerkpfad) zählt als verlorenes Lock, der Lauf stoppt, und der nächste setzt fort. Unter PostgreSQL fragt die Prüfung `pg_locks`, ob das eigene Backend des Locks es noch hält, und der Server beendet eine stumme Lock-Session nach etwa einer Minute (TCP-Keepalive). Unter MySQL beträgt das `wait_timeout` der Lock-Session 60 s, der Server beendet also die Session eines stummen Clients und gibt das Lock etwa eine Minute später frei. Das Migrate-Lock ist ein Session-Lock, der Migrator braucht daher eine eigene Session: hinter PgBouncer im Transaction-Modus (oder einem anderen Pooler im Transaction-Modus) wird der Lauf mit `MigrateError::TransactionPooler` verweigert, bevor er das Lock nimmt.

Geben Sie dem Migrator mit `[migrate] database_url` (oder `RUSTANGO__MIGRATE__DATABASE_URL`) eine eigene URL, die auf den Server selbst oder einen Pool im Session-Modus zeigt; die App behält ihre gepoolte URL. Der Migrate beim Start, die Head-Prüfung des Wait-Modus und die Migrate-Verben (`migrate`, `downgrade`, `forget-pending`, `dbmigrate`, `migrate-tenants`, `migrate-registry`) verbinden sich darüber. Unter Tenancy ist es die Registry-URL für Migrationen: Die Registry und Schema-Tenants, die den Server der Registry teilen, migrieren darüber. Ein Database-Mode-Tenant migriert über seine eigene gespeicherte `database_url`; zeigen Sie diese auf seinen Server oder einen Pool im Session-Modus, hinter einem Pooler im Transaction-Modus wird dieser Tenant verweigert, und die anderen laufen weiter. Migrationen, die ein laufender Server startet (Tenant-Provisionierung, Operator-Konsole), nutzen die Pools der App.

### Statement-Timeouts

Eine Schema-Einheit läuft ohne Statement-Timeout (PostgreSQL `statement_timeout = 0`, MySQL `max_execution_time = 0`),
damit ein Standard der Rolle oder der Datenbank keine lange DDL oder keinen langen Indexaufbau abbricht. Das Statement
einer Dateneinheit läuft höchstens 300 s.

### Boot-Modi

`[migrate] boot = "migrate"` (Standard) wendet beim Boot an; `"wait"` migriert nie und hält `/ready` auf 503, bis die
Datenbank, jede konfigurierte Datenbank, auf die eine `database`-Datei zielt, und unter Tenancy die Registry und jeder
Tenant jede Migration dieses Binarys haben (Zeilen eines neueren Releases halten ihn nicht auf); `"off"` tut keins von
beiden. Mit `"wait"` läuft `manage dbmigrate apply` als Job oder initContainer. `[migrate] engine = "v2"` lässt den Boot
ein fehlendes Migrationsverzeichnis oder Engine-v1-Dateien verweigern; ohne diese Einstellung verweigert ein fehlendes
Verzeichnis trotzdem, wenn die Datenbank einen Engine-v2-Ledger hat. Siehe [manage.md](manage.md#runserver--run-server)
und [Deployment auf Kubernetes](deploying-kubernetes.md) für Jobs, Probes und Exit-Codes im Cluster.

### Gezieltes Apply

`apply <app>:<id>` (oder eine nackte ID, die keine andere App hat) wendet nur diese Datei und ihre Vorfahren an; ein
Tippfehler wird abgelehnt, und nichts läuft. Bei einer Datei mit einem `database`-Alias läuft der Lauf auf der eigenen
Datenbank dieses Alias, mit oder ohne `--database`; die anderen Ketten führen nichts aus. Zwei Ablehnungen:

- Das Ziel ist schon angewendet, und danach folgen weitere Dateien: `apply` würde sie zurückrollen und verlangt deshalb
  `--allow-rollback` (oder nutze `down`).
- `--database <alias>` mit einer Datei einer anderen Datenbank: abgelehnt, nichts läuft.

### Lock-Timeout

Jede Einheit wartet höchstens `[migrate] table_lock_timeout_secs` (5 s) auf eine Sperre, die eine andere Sitzung hält,
etwa eine offene Transaktion, die die Tabelle gelesen hat; `--table-lock-timeout <secs>` überschreibt das für einen
Lauf. Dann hält der Lauf mit `MigrateError::TableLocked` an, nennt die Tabelle, und der nächste Lauf setzt fort.
PostgreSQL nutzt `lock_timeout`, MySQL `lock_wait_timeout` und `innodb_lock_wait_timeout`. Unter SQLite setzen
Datenschritte daraus `busy_timeout`; Schema-Einheiten warten den Busy-Timeout des Pools. Zwei Modelle, die einen
Index-, CHECK- oder EXCLUDE-Namen mit verschiedenen Definitionen deklarieren, werden von `make` und `check`
abgelehnt (`MigrateError::NameClash`).

### Rolling Deploys

Bei einem Rolling Deploy kann ein älterer Pod auf Ledger-Zeilen treffen, die ein neueres rustango-Release geschrieben hat.

- Eine Zeile, deren Plan ein neueres Release geschrieben hat: Boot, `status` und ein einfaches `down` funktionieren weiter.
  Diese Zeile fortzusetzen oder ihr Rollback zu beenden, wird abgelehnt.
- Eine Zeile in einem Zustand, den ein neueres Release hinzugefügt hat: Der Boot lässt die Zeile mit einer Warnung in Ruhe,
  lehnt aber ab (und führt nichts aus), wenn die eigenen Dateien dieses Releases über sie hinauslaufen würden. `status`
  markiert sie mit `[?]`. `down` darüber, `squash --prune` darüber und `check --drift` werden abgelehnt.

Jede Ablehnung nennt die Zeile und das Release, das sie geschrieben hat, und sagt, dass Sie rustango aktualisieren sollen.

## Targets

Das `target` einer Datei bestimmt, wo sie läuft. `tenant` läuft auf der einzelnen Datenbank oder auf jedem Tenant; `registry` läuft
einmal auf der Tenancy-Registry. `every_database` läuft einmal pro physischer Datenbank, vor der Tenant-Kette: die einzelne oder
die Registry-Datenbank und jede Tenant-Datenbank im Datenbankmodus (Tenants im Schemamodus teilen die der Registry). Nutze es für
Erweiterungen, die ein Tenant im Datenbankmodus braucht. `database` läuft einmal auf der konfigurierten Datenbank, die `"database"` nennt:
registriere sie vor dem Migrieren mit `rustango::orm::databases::register`; die Dateien einer App nennen eine Datenbank.

Unter Tenancy schreibt `make` Modelle mit `scope = "registry"` in eine `registry`-Datei und die anderen in eine
`tenant`-Datei. Eine Tabelle wechselt nie zwischen beiden: `make` und `check` lehnen eine Kette ab, die eine Tabelle hat,
deren Modell jetzt den anderen Scope hat, und nennen die Datei. Hat noch keine Datenbank sie angewendet, lösche die Datei
und führe `make` erneut aus; sonst schreibe eine Migration, die die Tabelle aus der falschen Kette löscht, nachdem ihre
Zeilen verschoben sind.

## Unter Tenancy

Starte `dbmigrate` über die Tenancy-CLI (`Cli::tenancy()`). Ein platziertes Modell (ein Schema-Alias) wird im Lauf jedes Tenants migriert; siehe [Tabellen in einer anderen Datenbank](#tabellen-in-einer-anderen-datenbank). Dort arbeiten `apply`, `down`, `status`, `check --drift` und `sql`
pro Datenbank: erst die Registry, dann jeder Tenant (auch inaktive). Die Engine-v1-Verben
(`migrate`, `migrate-tenants`, `migrate-registry`, `downgrade`) lehnen ein v2-Projekt ab und nennen das `dbmigrate`-Verb.

- `apply` führt die Registry-Kette einmal aus, dann die jedes Tenants, unter einem Fleet-Lock. Flags: `--max-failures N`,
  `--fail-fast`, `--parallel K`, `--canary a,b`, `--active-only`, `--phase expand`, `--allow-mixed-heads`,
  `--abandon-fleet-run`, `--plan`. Contract-Dateien laufen erst, wenn jeder Tenant seinen Expand-Head erreicht hat.
- `down` braucht `--registry`, `--tenant <slug>` oder `--all-tenants`. Mit Tenants und `--registry` zusammen werden die Tenants
  zuerst zurückgerollt; der erste Fehler stoppt den Lauf, die Registry wird also nie weiter zurückgerollt als ein Tenant.
- `down N` zählt N im eigenen Ledger jeder Datenbank, einmal beim Start des Laufs gelesen. Schlägt er mittendrin fehl, führe
  denselben Befehl erneut aus: Er hält bei denselben Zielen an, sodass bereits zurückgerollte Tenants keine weitere Datei verlieren.
  Ein anderes `down N` wird abgelehnt, bis dieser Lauf fertig ist; `--to <id>` oder `--abandon-fleet-run` ersetzt ihn, und
  `apply` verwirft ihn.
- Das Zurückrollen eines `create_table` droppt die Tabelle samt Zeilen; `--accept-data-loss` schützt nur das leere Neuanlegen einer
  gedroppten Tabelle oder Spalte.
- `status` und `check --drift` listen die Registry, dann jeden Tenant.
- Ein fehlgeschlagener Tenant wird mit seinem Fehler aufgelistet. Jede Ablehnung (ein unfertiger Lauf eines anderen Plans, ein Blocker in
  irgendeinem Tenant, ein unbekanntes `--canary`) kommt vor jedem Schreiben; `[migrate] fleet_canaries` beim Boot warnt vor einem unbekannten Slug und überspringt ihn. Canaries laufen zuerst, in der angegebenen Reihenfolge.
- SIGTERM oder Strg-C während `apply` oder `down`: Jeder Tenant beendet seine laufende Einheit, keine weitere Datenbank
  startet, und der Befehl beendet mit 75. Der nächste Lauf setzt fort.
- Tenants im Datenbankmodus werden über kurzlebige Verbindungen erreicht, nie über die Tenant-Pools der App: etwa drei
  pro Tenant gleichzeitig, die Spitze folgt also `--parallel`.

Die Registry hält eine Zeile pro Fleet-Lauf in `__rustango_fleet_runs__` (Richtung, Zustand, Heartbeat; `down`-Läufe
speichern auch ihre Ziele) und eine Zeile pro Tenant in `__rustango_tenant_migrations__` (Zustand, Head, Fehlerklasse).
Frage sie ab, um den Fortschritt eines Laufs zu sehen; der Fehlertext selbst steht nur in der Befehlsausgabe und im Log.

### Boot unter Tenancy

Der Boot führt die Registry-Kette aus, dann die Fleet, mit `[migrate] fleet_parallel` Tenants gleichzeitig (standardmäßig 1; erhöhe
den Wert, damit ein langer Rollout in dein Deploy-Timeout passt). Ein anderes Replikat, das währenddessen startet, wartet auf das Fleet-Lock, solange
der Heartbeat des Laufs frisch ist (alle 30 s erneuert); es beendet sich nur dann mit einem Wert ungleich null, wenn der Heartbeat älter ist als
`[migrate] boot_stale_after_secs` (120 s). `[server] migrate_lock_timeout_secs` gilt hier nicht. Ein SIGTERM
während der Boot-Fleet stoppt sie wie oben, und der Server beendet sich, ohne `/ready` zu öffnen.

Ein abgebrochener Fleet-Lauf (ein Job mit SIGKILL) lässt seinen Eintrag auf `running`. Der nächste Lauf mit demselben Plan
setzt ihn fort. Einer mit einem anderen Plan übernimmt ihn und markiert ihn `taken_over`, sobald sein Heartbeat älter als
`[migrate] boot_stale_after_secs` geblieben ist (120 s für die CLI); vorher verweigert er, da der Lauf noch leben kann.
`--abandon-fleet-run` ersetzt ihn sofort.

Ein Tenant, der beim Boot fehlgeschlagen ist, antwortet auf jede Anfrage, die seine Datenbank öffnet, mit 503 Wartung (ein Handler, der
die Tenant-Datenbank nie berührt, antwortet weiterhin), bis ein Lauf ihn anwendet. Ein laufender Server liest die Registry
alle 5 s: Ein Tenant, den ein späterer CLI-Lauf fehlgeschlagen oder zurückgerollt (`down --tenant`) hinterlässt, antwortet dort ebenfalls mit 503.

### Rechte

- Der Login, der die Fleet auf der Registry (Postgres) ausführt, braucht `CREATE` auf der Datenbank, `CREATE` auf dem Schema
  `public` (PG 15+) und `CREATEROLE`, solange Schema-Tenant-Rollen aktiv sind; der Datenbankbesitzer führt
  einmal `REVOKE TEMPORARY ON DATABASE <db> FROM PUBLIC` aus.
- Setze `RUSTANGO_TENANT_MIGRATOR=user:password`, um Tenants im Datenbankmodus mit einem eigenen Login zu migrieren; der Tenant-Login
  kann dann das Ledger nicht schreiben. Unter Postgres besitzt der Migrator jedes Objekt der Tenant-Datenbank, und der
  Tenant-Login behält nur Zeilen, auch in später hinzugefügten Tabellen. Der Tenant-Login darf seine Datenbank nicht besitzen: Mache den
  Migrator zum Besitzer (`ALTER DATABASE <db> OWNER TO <migrator>`) oder laufe als Superuser, sonst wird der Tenant mit diesem Hinweis abgelehnt.
  Um Objekte zu übernehmen, die der Login angelegt hat, braucht der Migrator seine Rechte (`GRANT <login> TO <migrator>`).
  Unter MySQL braucht der Migrator `SELECT` auf dem Schema `mysql` und `GRANT OPTION`.

## Einzelne Datenbank: erst Expand, dann Contract

`apply` auf einer einzelnen Datenbank hat kein `--phase`. Rolle zuerst die Expand-Datei mit `apply <expand id>` aus, und führe dann `apply`
erneut aus (alle Dateien), sobald der Code nicht mehr braucht, was die Contract-Datei droppt. `apply <id>` lehnt eine ID ab, die keine Datei
hat; es läuft nichts.

Konfigurierte Datenbanken laufen nach der Standarddatenbank, jede vor jeder Datenbank, deren Dateien per `depends_on`
auf ihre Dateien verweisen; Datenbanken, die voneinander abhängen, werden beim Laden des Projekts abgelehnt. Mit
`--database` wird eine Datei, deren `depends_on` eine auf einer anderen Datenbank noch offene Datei nennt, abgelehnt,
bevor etwas läuft.

## Eine Pflichtspalte hinzufügen

`make --fill t.c=<wert>` für eine neue NOT-NULL-Spalte schreibt auf PostgreSQL und MySQL zwei Dateien:

- die Expand-Datei fügt die Spalte mit `<wert>` als Default hinzu, so bekommen bestehende Zeilen den Wert und Code,
  der die Spalte noch nicht kennt, kann weiter einfügen;
- die Contract-Datei entfernt diesen Default (ein `alter_column` allein in seiner Datei). Danach schlägt ein
  Insert ohne die Spalte fehl: liefern Sie sie erst aus, wenn kein alter Code mehr läuft. Für ein Zurück rollen Sie
  die App vor diesem Schritt zurück, nicht danach.

Der Wert muss ein Literal des Spaltentyps sein, das auf jedem konfigurierten Backend gleich gelesen wird: eine Zahl,
`true`/`false` oder ein String, Datum oder eine Uhrzeit in Anführungszeichen ohne Backslash. Auf MySQL werden ein
String ohne `max_length`, ein JSON-Wert und `now()` abgelehnt, weil MySQL dafür die ganze Tabelle kopieren würde.
Einen Wert, den `make` nicht als Default halten kann (ein Ausdruck, eine andere Spalte), lehnt `make` mit dem Fix ab:
`--no-split` schreibt stattdessen das einstufige `fill`, das jede Zeile setzt und keinen Default hinterlässt. Dann
scheitert alter Code ab der Expand-Datei beim Einfügen. Dieselbe Ablehnung kommt, wenn sich die übrigen Änderungen
des Laufs nicht auf zwei Dateien aufteilen lassen.

Nur auf SQLite (`--backends sqlite`) schreibt `make` das einstufige `fill`: Ein Default-Drop baut dort die Tabelle
neu, und ein SQLite-Projekt läuft auf einem Knoten. Unter Tenancy wartet eine Contract-Datei auf den Expand-Head
jedes Tenants, ein hängender oder fehlgeschlagener Tenant hält also jede Contract-Datei zurück.

## Eine Spalte ohne Ausfall umbenennen

`rename_column` ist ein natives Umbenennen in der Contract-Datei: Alter Code, der den alten Namen liest, scheitert,
sobald sie läuft. Damit alter und neuer Code beide überleben, nutzen Sie fünf Schritte über drei Releases:

1. Die neue Spalte nullable hinzufügen (`make`) und in Batches aus der alten befüllen (ein `data_sql`-Op mit
   `batch` oder ein [Rust-Datenschritt](migrations-v2-data-steps.md)).
2. Code ausliefern, der beide Spalten schreibt und noch die alte liest.
3. Läuft dieser Code überall, erneut befüllen (für Zeilen des ältesten Codes), dann Code ausliefern, der nur die
   neue Spalte liest und schreibt.
4. Die neue Spalte, falls nötig, in einer Contract-Datei NOT NULL machen.
5. Das alte Feld aus dem Modell entfernen und `make` ausführen: Der Drop landet in einer Contract-Datei.

## Eine Datei von Hand schreiben

`make` schreibt Schema-Operationen. Schreibe Daten- und Raw-SQL-Operationen von Hand in eine neue Datei (die nächste Nummer, `parents` auf das
aktuelle Leaf gesetzt) und führe dann `check` aus.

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

- `data_sql`: `up` und `down` ordnen ein Backend (`postgres`, `mysql`, `sqlite`) oder `any` einer Anweisung zu. Schreibe
  `{{t:table}}` und `{{c:column}}` für Namen (pro Backend gequotet, gegen `tables` geprüft) und `{{?}}` für einen
  Wert aus `binds`. `down` ist SQL, `{"noop": "<why>"}` oder `{"irreversible": "<why>"}`. `on_fresh: "skip"` lässt
  den Schritt bei einer frischen Installation weg, auch wenn eine gestoppte Installation weiterläuft; ein Rollback lässt die Daten dieses Schritts unberührt.
- `batch: {table, key, size}` führt den Schritt in Batches von `size` Zeilen über den eindeutigen `key` aus, jeder Batch eine eigene
  Transaktion; die Anweisung muss `{{batch_range}}` dort verwenden, wo der Schlüsselbereich hingehört. Ein abgebrochener Lauf setzt mitten in der Verschiebung fort.
- `raw_sql`: eine Anweisung pro Backend; ein Backend ohne Eintrag führt nichts aus. `state` listet die Schema-Operationen, die das SQL
  ausführt, damit Replay und Drift davon wissen; der Rollback führt `down` aus und kehrt `state` um. MySQL-DDL und alles
  mit `"tx": "autocommit"` braucht `"probe": "state"` (oder ein Probe-SQL), damit ein abgebrochener Lauf fortsetzen kann.
- `skipped_on: [backend]` an einem Index (oder einer Erweiterung) sagt, dass dieses Backend ihn nicht hat: Render, Probe und Drift
  überspringen ihn dort. `make` schreibt es für einen partiellen, `INCLUDE`- oder Nicht-btree-Index auf den Backends, die keinen bauen können.

## Rollback-Mauern

- Das Droppen einer NOT-NULL-Spalte ohne Default lässt sich nicht zurückrollen, auch nicht mit `--accept-data-loss`: Die Spalte
  kann nicht leer zurückkommen. Gib dem Drop `"restore": "archive"`: Der Vorwärtslauf kopiert die Werte in eine Archivtabelle,
  und der Rollback fügt die Spalte wieder hinzu und füllt sie neu.
- `drop_table` und andere `drop_column`s lassen sich nur mit `--accept-data-loss` (leer) zurückrollen, oder mit einer Datenoperation,
  die `restores` deklariert und die Werte zurückschreibt.
- Der Rollback prüft die Zeilen, bevor er etwas ausführt: NULLs, wo NOT NULL zurückkommt, Duplikate für einen Unique-Index
  (auch einen partiellen), Waisen für einen FK, zu lange oder außerhalb des Bereichs liegende Werte für einen schmaleren Typ und verletzte Checks.
  Jeder Blocker wird ausgegeben, mit der Abfrage, die die Zeilen findet.

## Squash

- `squash <app> <from>..<to>` beginnt an der Wurzel der App (der Adopt-Checkpoint oder die erste Datei); ein anderes `from` wird
  abgelehnt (`MV2-E015`). Um später weiter zu squashen, squashe erneut ab dem Checkpoint: `squash <app> 0023_squash..0030_x`.
  Der neue Checkpoint ersetzt die Dateien, die der alte ersetzt hat. Ein Squash ab dem Adopt-Checkpoint ersetzt auch
  diese Datei: stelle jede Engine-v1-Datenbank um, bevor du `--prune` ausführst.
- Der Checkpoint ist nach der Nummer von `<to>` benannt: `0023_squash.json`.
- Eine Datenbank, die jede ersetzte Datei ausgeführt hat, zeichnet den Checkpoint ohne SQL auf; Rollback und `check --drift` behandeln ihn
  so, als säße er dort, wo die letzte ersetzte Datei lief, sodass `down` und `down --to <checkpoint>` wie bei einer frischen Installation funktionieren.
  Solange die ersetzten Dateien auf der Platte liegen, nutzt ein Rollback unterhalb des Checkpoints sie; nach `--prune` hält er dort an.
- Eine Datenbank, die nur einen Teil der ersetzten Dateien ausgeführt hat, führt den Rest aus den auf der Platte behaltenen Dateien aus und zeichnet dann den
  Checkpoint auf. Nach `--prune` wird sie abgelehnt: Migriere sie mit dem letzten Release deiner App vor dem Squash (es
  führt sie einzeln aus) und deploye dann dieses.
- `irreversible_below` wird gesetzt, wenn eine ersetzte Operation nicht zurückgerollt werden konnte (oder ein älterer Checkpoint ersetzt wurde):
  Der Rollback hält am Checkpoint an.
- Der Checkpoint behält der Reihe nach, was sein Zustand nicht halten kann: `create_extension`, `raw_sql` mit
  `"state": []` (Trigger, Funktionen, Views) und Datenoperationen mit `on_fresh: "run"`. Eine frische Installation legt
  zuerst die Erweiterungen an, dann die Tabellen, und führt den Rest auf dem Endschema aus. Ein `raw_sql`, das Zustand
  deklariert, geht im Zustand auf. Ändert eine spätere Datei im Bereich, was ein behaltenes `raw_sql` nennt, schlägt die
  frische Installation fehl. Daher lehnt `squash` (`MV2-E015`) eine spätere Operation im Bereich ab, die eine Tabelle oder
  Spalte umbenennt, löscht oder verschiebt oder einen Ausdruck (Check, nicht-literaler Default, partieller Index) nach
  einem behaltenen `raw_sql` hinzufügt: squashe vor dieser Änderung.

## Viele-zu-viele-Felder

Eine Viele-zu-viele-Verknüpfungstabelle ist in v2-Dateien eine gewöhnliche Tabelle: `make` schreibt `create_table` (zwei NOT-NULL-Spalten, typisiert
wie der Primärschlüssel jedes Endes, beide zusammen der Primärschlüssel, je ein `CASCADE`-FK) und `drop_table`.

## Portable Defaults

Der `default` einer Spalte ist SQL-Text, auf jedem Backend unverändert geschrieben. Für einen Wert, den jedes Backend anders schreibt,
nutze stattdessen `portable_default`: `now`, `true`, `false`, `empty_object` oder `empty_array`. `make` schreibt es, wenn ein
Modell-Default auf einen davon abgebildet wird. Ein JSON-Modell-Default `'{}'::jsonb` oder `'[]'::jsonb` wird darauf abgebildet, wenn mehrere Backends
konfiguriert sind.

## Framework-Tabellen

Die Systemkette des Frameworks besitzt jede `rustango_*`-Tabelle. Eine Projektdatei darf eine mit `extern_table` deklarieren
und ihre Zeilen schreiben, aber eine Datei, die eine anlegt, ändert, droppt oder umbenennt, wird abgelehnt (`MV2-E034`).
`adopt_table` übernimmt eine bestehende Tabelle: Es prüft die vollständige Definition und führt kein DDL aus, oder legt die Tabelle in einer frischen Datenbank an. Siehe [eine von Hand angelegte Tabelle](migrations-v2-adopt.md).
`adopt_column` übernimmt auf dieselbe Weise eine einzelne Spalte, und seine `indexes`-Liste übernimmt Indizes darauf: Jeder wird geprüft, wenn vorhanden, und angelegt, wenn er fehlt.
Die System-Apps laufen vor deinem Projekt, auf ihrem eigenen Ledger `__rustango_system_v2`.

### Systemschritte

Jede Framework-Tabelle gehört einer System-App mit eigener `0001_initial`. Eine Spalte, die nach ihrer Tabelle dazukam,
bekommt eine eigene App, damit ein bereitgestelltes Ledger seine IDs behält. Eine davon ist
`rustango_tenancy_role_managed`: Sie fügt `rustango_roles.managed` hinzu, bei bestehenden Zeilen false. Ein Lauf nach dem
Upgrade auf 0.95.0 wendet sie von selbst vor deinen Dateien an; du schreibst oder änderst sie nicht. Bestehende Rollen
bleiben unmanaged, und Seeds und SSO-Rollenzuordnungen lehnen eine unmanaged Rolle ab. Markiere nach dem Lauf jede Rolle, die
sie nennen, mit [`manage adopt-role <tenant> <name>`](manage.md#adopt-role-tenant-name) (oder hake als Superuser im Admin
Managed an). `status` listet Systemschritte mit den übrigen auf.


## Bibliotheks-Ketten

Eine Bibliothek kann ihre eigene Kette mitliefern. Sie hält die Dateien als normalen App-Ordner in ihrem Repo,
bettet sie ein und ruft `rustango::register_library!(FILES)` auf. Ihr Sync-Befehl (`manage cms sync` bei
rustango-cms) ruft `migrate::library::Library::sync` auf und schreibt die Dateien nach
`<project>/<app>/migrations/`, mit einer Datei `library.marker` (JSON, Format 1: Crate, Version, App, eigene
Tabellen, Datei-IDs und Prüfsummen; nicht `*.json`, also hält kein Migrationsleser sie für eine Datei). Committe
beides und synchronisiere nach jedem Update der Crate erneut. Die Dateien laufen als Projektdateien im
Projekt-Ledger.

- **Der Ordner gehört der Bibliothek.** `make --app <app>`, `squash`, `make --rebase` und `make --merge` darauf werden
  abgelehnt (`MV2-E016`), mit dem Namen der Crate.
- **Die Dateien müssen zur Markierung passen.** Eine geänderte Datei wird abgelehnt (`MV2-E021`), eine fehlende oder
  zusätzliche ebenso (`MV2-E001`). `sync` lehnt eine von Hand geänderte Datei ab, eine Datei, die die Bibliothek nicht
  liefert, und ein Release, das eine schon gelieferte Datei ändert. `check` und `apply` warnen, wenn die Markierung
  von einem anderen Release stammt als die gelinkte Crate.
- **Projekte auf Engine v1.** In einem Projekt mit v1-Dateien schreibt `sync` nur die Markierung und nennt die
  Tabellen der Bibliothek, die die v1-Kette hat. `adopt` lässt diese Tabellen dann aus dem Projekt-Checkpoint und
  verknüpft ihn per `depends_on` mit der Datei der Bibliothek, die jede Tabelle zuerst hat. Synchronisiere danach
  erneut; die erste Datei übernimmt die Tabellen (`adopt_table`, kein DDL). Die Tabellen müssen auf dem letzten
  v1-Release der Crate stehen. Ein Projekt ohne Migrationsdatei bekommt die Dateien sofort.
- **Ein Projekt, das eine Bibliothekstabelle besitzt** (in einem Checkpoint oder eigenen Ops), wird abgelehnt
  (`MV2-E034`). Behalte diese Tabellen in deiner Kette und lass den Ordner der Bibliothek weg.
- **Eine Bibliothek entfernen.** Solange die Crate gelinkt ist, warnen Zeilen ihrer App ohne Dateien in diesem Build
  nur. Ist sie weg, zählen ihre Zeilen wie die jeder Projekt-App: behalte die Dateien oder die gelinkte Crate.
- **Registry-Dateien** einer Bibliothek laufen nur unter Tenancy; ein `apply` auf einer einzelnen Datenbank lehnt sie ab.
- **Eingebettete Deploys** (`migrate_embedded_v2`) betten `<app>/migrations` wie jeden App-Ordner ein. Sie prüfen
  keine Markierung, also lass `check` vor dem Build in der CI laufen.

## Tabellen in einer anderen Datenbank

Ein Modell mit `#[rustango(schema = "data_warehouse")]` und einer
[`[tenancy.schema_aliases]`](models.md#namen-pro-tenant-tenancyschema_aliases)-Regel ist platziert: `make` schreibt
`"schema": "data_warehouse"` an sein `create_table`, den **logischen** Namen,
sodass eine Datei jedem Tenant dient. Ändert man das `schema` eines Modells,
schreibt das eine [`move_table`](migrations-v2-operations.md#move_table).

- **Format-Stempel.** Eine Datei bleibt `format` 1 und ihre Operationen `v` 1,
  außer sie braucht mehr: Eine Operation mit `schema` ist `v` 2, und eine
  Datei mit `move_table` oder einem platzierten Squash-Checkpoint ist `format`
  2. Ein älteres Release lehnt sie mit „upgrade rustango“ ab; jede andere
  Datei bleibt unverändert.
- **Der Lauf jedes Tenants** beansprucht dessen Namen in
  `rustango_tenant_siblings`, legt seine Geschwister an, vergibt die Rechte
  und läuft dann; der erste Flottenlauf beansprucht die Namen aller Tenants,
  bevor ein Tenant läuft. Siehe
  [Multi-Tenancy](tenancy.md#geschwister-datenbanken-pro-tenant).
- **Pläne.** `apply --plan` und `down --plan` geben pro Datenbank
  `-- places: data_warehouse = app_0123456789ab_dw` aus, dann das SQL mit den
  physischen Namen. Resume-Proben schauen dorthin, wo jede Einheit geschrieben
  hat, auch wenn sich die Regel inzwischen geändert hat.
- **Eine geänderte Regel wird abgelehnt**, vor jedem Schreiben: Die Namen des
  Laufs müssen den beanspruchten entsprechen. Die Regel für bestehende Tenants
  zu ändern wird nicht unterstützt: Der Operator darf es nicht tun, und kein
  Verb akzeptiert neue Namen. Der Bericht des Tenants zeigt `MV2-E036`.
- **`adopt`** behält das `schema` einer Tabelle aus dem Engine-v1-Snapshot.
- Ablehnungen:

| Code | Wann |
|---|---|
| `MV2-E035` | Eine Datei, die eine Tabelle platziert (oder verschiebt), beim Laden für eine SQLite-Datenbank, oder eine `every_database`-Datei, die das tut. |
| `MV2-E036` | Ein platziertes Modell, das die Regel nicht bedienen kann: ein `schema`, das ihre Map nicht hat, ein verwaltetes Modell auf einem geteilten Namen, ein FK auf einen geteilten Namen oder ein Tenancy-Projekt ohne Regel. |
| `MV2-E037` | Ein `create_table` oder `move_table` in ein Schema, das einen benötigten Namen schon hält (die Tabelle; auf Postgres ihren Schlüssel, ihre Sequenz und Indizes; auf MySQL ihre Checks und FKs), oder eine MySQL-Verschiebung einer Tabelle mit Triggern. Abgelehnt vor jeder Anweisung. |
| `MV2-E038` | Nur MySQL: ein ausstehendes `raw_sql`, das einen Trigger oder eine Funktion anlegt, ausgeführt von einem Login ohne `SUPER`, während `@@log_bin` an und `log_bin_trust_function_creators` aus ist (Server-Fehler 1419). Nichts läuft. Lösung: `SET PERSIST log_bin_trust_function_creators = ON` (auf RDS oder Azure die verwaltete Parametergruppe) oder als Login mit `SUPER` ausführen. |

## `[migrate]`-Einstellungen

| Schlüssel | Standard | Bedeutung |
|---|---|---|
| `engine` | aus den Dateien | `"v1"` oder `"v2"`: die Engine, die der Boot ausführt. Ein fehlender Migrationsordner oder Dateien der anderen Engine lehnen den Boot ab. |
| `boot` | `"migrate"` | `"migrate"`, `"wait"` oder `"off"`. Siehe [Boot-Modi](#boot-modi). |
| `boot_stale_after_secs` | 120 | Ein wartendes Replica beendet sich, wenn der Heartbeat des Lock-Halters älter ist. |
| `fleet_parallel`, `fleet_canaries`, `fleet_max_failures`, `fleet_active_only` | einzeln nacheinander | Die Boot-Fleet unter Tenancy. |
| `table_lock_timeout_secs` | 5 | Wie lange eine Anweisung auf ein Lock wartet. Siehe [Lock-Timeout](#lock-timeout). |
| `database_url` | die URL der App | Die URL, mit der Migrationen sich verbinden, für einen Pooler im Transaction-Modus. Auch `RUSTANGO__MIGRATE__DATABASE_URL`. |

## Einbetten

`embed_migrations!` backt einen Ordner in das Binary. Bette jeden App-Ordner ein und wende sie zusammen an; der Lauf
ist der von `dbmigrate apply`: erst die System-Apps, dann jeder Ordner, und er gibt einen `EmbeddedReport` zurück.

```rust
rustango::migrate::migrate_embedded_v2(&pool, &[
    rustango::embed_migrations!("migrations"),
    rustango::embed_migrations!("blog/migrations"),
]).await?;
```

Er migriert eine Datenbank. Registry-Dateien werden abgelehnt: Ein Tenancy-Projekt migriert mit `manage dbmigrate apply`.

### Fehler im Code

Ein Lauf aus dem Code gibt einen `MigrateError` zurück, der `#[non_exhaustive]` ist: beende ein `match` mit `_ =>`. Diese Varianten sind hier wichtig.

- `MigrateError::V2 { code, at, msg }`: Eine Datei oder das Projekt wird abgelehnt. `code` ist ein
  `rustango::migrate::v2::Code` (ebenfalls `#[non_exhaustive]`); `code.as_str()` und sein `Display` liefern die stabile
  `MV2-E…`-ID. `at` ist die Datei samt JSON-Pointer, oder `project`.
- `MigrateError::Stopped(why)`: ein geplanter Halt (ein Shutdown-Signal, `--max-duration`, eine Batch-Grenze), eine
  fehlgeschlagene Einheit oder ein verlorenes Lock. Der nächste Lauf setzt fort.
- `MigrateError::TableLocked`: siehe [Lock-Timeout](#lock-timeout).
- `MigrateError::DataStep(msg)`: Code oder Anweisung eines Datenschritts ist fehlgeschlagen, oder ein wiederholbarer Fehler
  überdauerte seine Wiederholungen. Ein fehlgeschlagener Lauf, keine Verweigerung: Exit 1.
- `MigrateError::LockLost` und `MigrateError::HungLockHolder`: das Migrations-Lock ging verloren, oder sein Halter schlägt
  nicht mehr. Exit 69; wiederholen.
- `MigrateError::MigrationsDirMissing`: der Migrationsordner fehlt. Eine Verweigerung: Exit 65.
- `MigrateError::TenantsFailed { failed, total, skipped }`: einige Tenants eines Fleet-Laufs sind fehlgeschlagen; jeder steht
  im Bericht. Exit 1.

### Exit-Codes

`rustango::migrate::MigrateExit::of(&err)` ordnet einen `MigrateError` einer Klasse zu, und `.code()` liefert den
Prozess-Exit-Code. `rustango::manage::exit_code(&*e)` macht beides für einen `manage`-Lauf.

| `MigrateExit` | Code | Fehler |
|---|---|---|
| `Done` | 0 | Alles angewendet. |
| `Failed` | 1 | Jeder andere Fehler, auch `DataStep` und `TenantsFailed`. |
| `Refused` | 65 | Eine Verweigerung oder ungültige Eingabe: `V2`, `Validation`, `MigrationsDirMissing`, `UnsupportedServer` und ähnliche. Ein erneuter Lauf ändert nichts. |
| `Lock` | 69 | `LockTimeout`, `LockLost`, `HungLockHolder`, `TableLocked`. Wiederholen. |
| `Resumable` | 75 | `Stopped`: SIGTERM, `--max-duration`, eine Batch-Grenze. Der nächste Lauf setzt fort. |

`MigrateExit` ist `#[non_exhaustive]`. Siehe auch [Deployment auf Kubernetes](deploying-kubernetes.md#exit-codes).

## Wechsel von Engine v1

Führe einmal `manage dbmigrate adopt` aus. Die vollständigen Schritte, Prüfungen und Grenzen stehen in
[Wechsel von Engine v1 zu v2](migrations-v2-switch.md).
