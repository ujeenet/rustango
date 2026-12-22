# Migrationen & die Migrations-Engine

> **Engine v1.** Diese Seite behandelt Migrations-Engine v1, die MariaDB-Projekte und noch nicht umgestellte
> Projekte nutzen. Ein Projekt aus `cargo rustango new` startet auf [Engine v2](migrations-v2.md) (`manage dbmigrate`).

> **Wechsel zu Engine v2?** Siehe [Wechsel von Engine v1 zu v2](migrations-v2-switch.md).

> **Eingefroren für 1.x.** Engine v1 erhält nur noch Fehlerkorrekturen. Neue Funktionen kommen in
> [Engine v2](migrations-v2.md). MariaDB-Projekte bleiben auf Engine v1, da Engine v2 MariaDB nicht unterstützt.

**Rustango** liefert eine modellgetriebene Migrations-Engine: Sie bearbeiten Ihre Modelle,
führen `makemigrations` aus, um eine versionierte JSON-Datei zu generieren, die die
Schemaänderung beschreibt, und `migrate`, um sie anzuwenden. Seit **0.48** migriert das Framework
sogar **seine eigenen** `rustango_*`-Tabellen über dieselbe Engine —
kein handausgeliefertes Bootstrap-DDL. Diese Seite erklärt die beweglichen Teile, die
ein Upgrade sicher machen: die beiden Migrationsketten, die Squash-Reconciliation
und das abgesicherte Fake-Initial, das einer vorbestehenden Datenbank erlaubt, die
Engine ohne Kollisionen zu übernehmen.

> **Neu bei Migrationen?** Die alltäglichen CLI-Verben — `makemigrations`,
> `migrate`, `migrate --squash`, `migrate --fake`, `downgrade`,
> `showmigrations` — werden Befehl für Befehl im
> [manage-Leitfaden](manage.md#migrationen) behandelt. Diese Seite ist das konzeptionelle
> Modell dahinter.

> **Quelle:** `rustango::migrate` (`runner`, `make`, `file`), die CLI in
> `rustango::manage::migrate` und `rustango::tenancy::migrate` — die Reconciliation des Runners lebt in
> `migrate::runner::reconcile`.

---

## Zwei Migrationsketten

Eine Migration gehört zu einer von zwei unabhängigen Ketten, jede mit ihrer eigenen
Ledger-Tabelle (der Zeile angewandter Namen, die der Runner konsultiert, um Arbeit zu überspringen):

| Kette | Was sie verwaltet | Ledger-Tabelle |
|---|---|---|
| **Project** | Ihre `#[derive(Model)]`-Tabellen, in `migrations/` | `__rustango_migrations__` |
| **System** | die eigenen `rustango_*`-Tabellen des Frameworks (`Org`, `User`, Rollen/Berechtigungen, Agenten, Media, …), in `system/migrations/` | `__rustango_system_migrations__` |

Die **System-Kette** ist das, was das Framework-Schema selbstbeschreibend macht.
Ihre Dateien werden aus den kompilierten Framework-Modellen generiert — und sie sind
**`#[cfg(feature = …)]`-bewusst**: eine feature-gegatete Spalte oder Tabelle wird vom
Compiler entfernt, wenn das Feature aus ist, sodass das Aktivieren eines Features
`makemigrations` ein `AddColumn` / `CreateTable` emittieren lässt und das Deaktivieren
ein `DropColumn` / `DropTable` emittiert. Ein aufgescaffoldetes MariaDB-Projekt (Engine v1) liefert ein
**leeres** `system/migrations/`; das erste `cargo run -- migrate`
generiert und wendet es an (siehe [Scaffolding](scaffolding.md)). Auf Engine v2 liegen die Tabellen des Frameworks im Binary, und dieser Ordner bleibt leer.

**Committen Sie `system/migrations/` und deployen Sie es mit dem Binary**, wie
es das gescaffoldete `Dockerfile` tut. Regenerierte Namen hängen von Features
und Version ab; ist der Ordner leer, ignoriert `migrate` daher die Namen im
Ledger. Es legt die Framework-Tabellen und -Spalten an, die der Datenbank
fehlen, und verbucht dann die neue Kette. Auf diesem Weg löscht es nie etwas.

`migrate` wendet die System-Kette **vor** den Migrationen Ihres Projekts an.
Im Tenancy-Modus überlappen sich die beiden Scopes absichtlich bei den geteilten
Framework-Tabellen, sodass die Tenant-Scope-Kette diejenige ist, die läuft; die
reinen Registry-Tabellen (`rustango_orgs`, `rustango_operators`) bedeuten nichts
ohne Tenancy. Nicht-Tenancy-Anwendungen, die ein Framework-Subsystem verwenden (z. B.
`media`), erhalten die System-Kette ebenfalls angewandt.

---

## Squash-Reconciliation — `Migration.replaces`

> **Nur Single-Database.** Das `migrate` der Mandantenfähigkeit (`Cli::tenancy()`)
> lehnt `--squash` ab.

Ein **Squash** kollabiert eine Reihe von Migrationen in eine einzige frisch
generierte Datei, die denselben Endzustand nachbildet — praktisch, wenn ein Stapel
halbfertiger Migrationen leichter neu zu generieren als zu reparieren ist.

**Er kollabiert immer nur *ausstehende* Migrationen.** `migrate --squash` filtert
das Verzeichnis auf die Dateien, die das Ledger nicht angewandt hat; was auf dieser
Datenbank schon gelaufen ist, bleibt also unberührt, und ohne ausstehende Migrationen
tut der Befehl nichts. Das Wort „historisch“ führt hier in die Irre — ein Squash ist
ein Werkzeug für die Entwicklung, für Migrationen, die Sie noch nicht ausgeliefert haben.

Der Haken: die `CREATE TABLE`s der generierten Datei würden trotzdem auf jeder
Datenbank kollidieren, die die kollabierten Migrationen *bereits* angewandt hat (der
Checkout eines Kollegen, Staging, CI).

`migrate --squash` löst das, indem es die **`replaces`**-Liste der neuen Datei mit
den Namen stempelt, die sie kollabiert hat:

```jsonc
{
  "name": "0007_squashed_0001_0006",
  "replaces": ["0001_initial", "0002_add_status", "0003_add_slug", "…"],
  "forward": [ /* recreates the end state */ ]
}
```

Mit gesetztem `replaces` **reconciliiert** der Runner den Squash gegen den tatsächlichen
Zustand der Datenbank, anstatt ihn blind auszuführen. Die Entscheidung ist
automatisch und hängt ganz davon ab, was bereits vorhanden ist:

| Datenbankzustand | Was der Runner tut |
|---|---|
| frisch — keine Historie, keine Tabellen | führt den Squash tatsächlich aus |
| jede ersetzte Migration ist im Ledger | verzeichnet ihn, setzt Tombstones auf die Vorgänger, **kein DDL** |
| Tabellen existieren, aber das Ledger hat keine Historie | verzeichnet ihn, **kein DDL** — das Ledger wird nachträglich an die vorhandenen Tabellen angeglichen |
| nur *einige* ersetzte Zeilen / Tabellen vorhanden | **verweigert** — benennt, was fehlt, weist Sie an, von Hand aufzulösen |

Der **partielle** Fall ist absichtlich ein harter Fehler: keine automatische Wahl ist
dort sicher, also stoppt der Runner und meldet, was er gefunden hat, statt zu
raten. Lösen Sie ihn mit `migrate --fake` (unten) auf.

Migrationen, die von einem angewandten Squash abgelöst werden, zählen als angewandt, sodass Sie
die kollabierten Dateien für ein oder zwei Releases auf der Platte lassen können — Deployments, die
sie nie ausgeführt haben, migrieren trotzdem korrekt vorwärts. Gewöhnliche (Nicht-Squash-)
Migrationen sind unberührt: eine schlichte Migration, deren Tabelle bereits existiert,
schlägt trotzdem lautstark fehl, weil das ein echter Konflikt ist, keine
bekannt-äquivalente Historie.

---

## Die abgesicherte Fake-Initial-Reconciliation

Dies ist der Mechanismus, der einer **bestehenden** Datenbank erlaubt, die System-
Kette nahtlos zu übernehmen. Vor 0.51 baute das Framework einige seiner Tabellen über
faules `ensure_table`-Roh-DDL; diese Tabellen existieren, sind aber nicht im
`__rustango_system_migrations__`-Ledger verzeichnet, sodass ein frisches `CREATE TABLE`
aus der neuen System-Migration kollidieren würde (`relation "rustango_media"
already exists`, MySQL 1050, …).

Die System-Kette reconciliiert das selbst. Eine ausstehende **System**-Migration wird
inspiziert: die Operationen, die *das Erstellen ihrer Tabellen* ausmachen —
`CreateTable`, plus `CreateIndex` / `CreateM2MTable`, die auf eine Tabelle zielen, die
dieselbe Migration erstellt — sind die akzeptierte Menge. Wenn **jede** Tabelle, die sie
erstellt, bereits existiert, wird die Migration **ins Ledger verzeichnet, ohne
irgendein DDL auszuführen**, und bestehende Daten bleiben unberührt. Wenn nur
*einige* ihrer Tabellen existieren, erstellt die Kette nur die fehlenden
(`CREATE TABLE IF NOT EXISTS`-Semantik) und lässt den Rest in Ruhe.

Bevor es eine Migration über bestehende Tabellen verzeichnet (hier und bei einem Squash), liest der Runner die Spalten jeder Tabelle und vergleicht sie mit dem Snapshot der Migration: Jede Spalte muss vorhanden sein, mit demselben Typ und derselben Nullbarkeit. Sonst stoppt `migrate` mit `MigrateError::DefinitionMismatch`, das jeden Unterschied auflistet. Passen Sie die Tabellen an, oder führen Sie `migrate --fake` für die Migration aus, sobald Sie sie geprüft haben.

Der Schutz ist bewusst eng:

- **Auf die eigene System-Kette des Frameworks beschränkt.** Benutzermigrationen verwenden den
  schlichten Runner und faken niemals automatisch — Tabellen-Existenz-Faking ist opt-in
  ausschließlich für den System-Pfad.
- **Alles, was keine Tabellenerstellung ist, disqualifiziert das Faken** — ein Index
  auf einer vorbestehenden Tabelle, ein Alter / Drop / Datenop / Callback fällt
  durch zu einem echten Lauf, sodass echte Arbeit nie übersprungen wird.
- **Existenz wird nur im aktuellen Namespace abgefragt** — Postgres
  `current_schema()`, MySQL `DATABASE()`, SQLite `sqlite_master` — nicht
  über den `search_path`, sodass in schema-modus-Multi-Tenancy eine gleichnamige
  Tabelle in `public` einen Tenant nicht dazu verleiten kann, seine eigenen Tabellen zu überspringen.

Der partielle Zustand eines Squash wird weiterhin verweigert (siehe oben); nur die
System-Kette des Frameworks führt die stückweise „erstelle die fehlenden“-Reparatur durch.

---

## Drift von Hand reparieren — `migrate --fake`

> `--fake` und `--system` funktionieren in jedem Build. `--all-tenants` benötigt
> das Feature `tenancy`.

Wenn die Datenbank bereits im Zielzustand ist, aber das Ledger es nicht
weiß (eine außerhalb der Reihe aufgesetzte DB, ein gelöschtes Ledger, eine teilweise
erfolgreiche Migration, ein verweigerter partieller Squash), stempeln Sie eine Migration als angewandt
**ohne ihr SQL auszuführen**:

```bash
cargo run -- migrate --fake 0004_add_indexes
cargo run -- migrate --fake 0001_rustango_registry_initial --system       # framework's own chain
cargo run -- migrate --fake 0001_rustango_registry_initial --all-tenants  # every active tenant
```

- `--system` stempelt die System-Kette des Frameworks
  (`system/migrations/` → `__rustango_system_migrations__`) statt
  der Ihres Projekts.
- `--all-tenants` fächert den Stempel über jeden aktiven Tenant auf, meldet
  jeden und fährt über Fehlschläge hinweg fort — die Framework-Tabellen leben pro
  Tenant, sodass ihre Reparatur eine Aufgabe pro Tenant ist. Kombinieren Sie mit `--system`
  für die Framework-Tabellen über alle Tenants.

Der Name wird zuerst gegen das Migrationsverzeichnis validiert, sodass ein Tippfehler
keine falsche Zeile landen kann; das Stempeln ist idempotent, und das Flag kann
wiederholt werden, um eine Reihe von Zeilen in einem Befehl zu reparieren.

---

## Teilweise angewendete Migrationen

Eine Migration kann scheitern, nachdem ein Teil davon schon committet ist: eine
`"atomic": false`-Datei committet jede Operation einzeln auf jedem Backend, und
MySQL committet bei jeder DDL-Anweisung. Der Fehler ist
`MigrateError::PartiallyApplied`. Der Runner vermerkt die Migration als
unvollständig (Tabelle `__rustango_migrations_unfinished`), und das nächste
`migrate` lehnt sie mit `MigrateError::Unfinished` ab, statt ihre ersten
Operationen ein zweites Mal auszuführen. Zur Behebung erledigen Sie den Rest von
Hand (`sqlmigrate <name>` zeigt ihn), dann `migrate --fake <name>`, das sie
einträgt und den Vermerk löscht. Um sie stattdessen von vorn laufen zu lassen,
machen Sie ihre Änderungen rückgängig und löschen ihre Zeile aus der Tabelle.

## Ein Drop zurückrollen

`downgrade` und `migrate <target>` machen ein `DropTable` oder `DropColumn`
rückgängig, indem sie die Tabelle oder Spalte neu anlegen, **leer**: die Daten
sind weg. Deshalb lehnen sie mit `MigrateError::DataLoss` ab, nennen jede
Tabelle und Spalte und führen nichts aus. Mit `--accept-data-loss`
(`downgrade --accept-data-loss`, `migrate <target> --accept-data-loss`) oder im
Code `Builder::new().accept_data_loss(true)` wird trotzdem zurückgerollt.

## Eine Tabelle löschen, auf die andere verweisen

Auf PostgreSQL löscht Engine v1 eine Tabelle mit `CASCADE`. Ein Fremdschlüssel aus einer eigenen Tabelle auf die gelöschte Tabelle wird ohne Warnung entfernt, und keine spätere Migration legt ihn wieder an. Auf MySQL schlägt das Löschen mit einem Fehler fehl. Nutzen Sie [Engine v2](migrations-v2.md), die das Löschen verweigert und den Fremdschlüssel nennt, oder löschen Sie diesen Fremdschlüssel zuerst in einer früheren Migration.

## Migrate-Signale

Receiver von `rustango::orm::signals::migrate::connect_pre_migrate` und
`connect_post_migrate` laufen vor und nach einem Migrate-Lauf. Ihr Kontext
enthält den `pool` des Laufs und seinen `tenant`-Slug
(`None` für die Registry oder einen Lauf mit einer einzigen Datenbank). Ein
Tenant-Lauf sendet einmal pro Tenant mit dem Pool dieses Tenants, auf jedem
Backend, sodass ein `post_migrate`-Receiver jeden Tenant befüllen kann.

Die Signale gehören zu Engine v1, und ein Receiver kann den Lauf nicht scheitern
lassen. Für Arbeit, die jeder Tenant bekommen muss, auf beiden Engines, nimm
[`Cli::on_tenant_migrated`](tenancy.md#nach-der-migration-eines-tenants-etwas-tun).

## Aus dem Code starten

`migrate(&pool, dir)` wendet einen Ordner aus dem Code an. `rustango::migrate::Builder` führt dieselben Verben mit Optionen aus.

- `Builder::new().ledger("__myapp_migrations__")` hält die angewendeten Namen einer App in einer eigenen Tabelle, sodass
  sich zwei Apps in einer Datenbank nicht in die Quere kommen.
- `.fake_initial(true)` vermerkt eine ausstehende Migration, ohne sie auszuführen, wenn sie nur Tabellen anlegt und jede
  davon schon existiert. Gedacht für ein Subsystem, dessen Tabellen ein älteres Release außerhalb von Migrationen
  angelegt hat. Jede andere ausstehende Migration läuft wie gewohnt.
- `.accept_data_loss(true)` lässt `downgrade`, `migrate_to` und `unapply` gelöschte Tabellen und Spalten leer neu anlegen.
- `Builder::migrate_with_progress(&pool, dir, &observer)` ruft den Observer mit einem `MigrationEvent` auf: `Planned`,
  dann `Started` und `Finished` je Migration, oder `Failed`. `Finished` trägt ein `Outcome` (`Ran`, `RanPartial`,
  `Faked`) und die benötigte Zeit. Der Observer ist jede `Fn(MigrationEvent)` oder ein `MigrationObserver`. Er läuft,
  während das Migrate-Lock gehalten wird, und darf deshalb nicht blockieren: sende an einen begrenzten Channel, der
  bei Überlauf verwirft. Er ändert nie, was der Lauf anwendet.

Engine-v2-Fehler stehen unter [Fehler im Code](migrations-v2.md#fehler-im-code).

## Lock-Timeout

Jede Anweisung einer Migration wartet höchstens `[migrate] table_lock_timeout_secs` (5 s) auf eine Sperre, die eine andere Sitzung hält, etwa eine offene Transaktion, die die Tabelle gelesen hat. Dann schlägt die Migration mit `MigrateError::TableLocked` fehl und nennt die Tabelle; eine atomare Migration wird zurückgerollt. Wiederhole sie, wenn die Sitzung endet, oder erhöhe das Limit: `manage migrate --table-lock-timeout 30`, oder im Code `rustango::migrate::with_table_lock_timeout(TableLockTimeout::from_secs(30)?, migrate(&pool, dir))`. PostgreSQL nutzt `lock_timeout`, MySQL `lock_wait_timeout` und `innodb_lock_wait_timeout`; SQLite wartet den Busy-Timeout seines Pools. Eine Datenoperation einer Migration mit `"atomic": false` läuft auf PostgreSQL ohne Lock-Timeout: so eine Datei ist für `CREATE INDEX CONCURRENTLY`, das ein Timeout als INVALID zurückließe. Die Einstellung nimmt 1 bis 2147483 Sekunden.

## Namen von Indizes, CHECK und EXCLUDE

Zwei Modelle dürfen einen Index-, CHECK- oder EXCLUDE-Namen nicht mit verschiedenen Definitionen deklarieren: `makemigrations` und `check` lehnen das mit `MigrateError::NameClash` ab und nennen beide Modelle. Gib einem davon einen anderen `name`.

## Ein neuer Unique-Schlüssel über doppelte Zeilen

Bevor eine Migration einer bestehenden Tabelle einen Unique-Index oder eine Unique-Spalte hinzufügt, prüft `migrate`, dass sich keine zwei Zeilen den Schlüssel teilen (Zeilen mit einem NULL darin werden ignoriert). Tun es welche, stoppt es vor jeder DDL und gibt ein `SELECT … GROUP BY … HAVING COUNT(*) > 1` aus, das sie auflistet. Die Prüfung liest die Tabelle einmal pro neuem Schlüssel, kostet auf einer großen Tabelle also einen vollständigen Scan. Sie wird nach einem Datenschritt in derselben Migration übersprungen, denn der könnte die Duplikate gerade entfernen, und für Tabellen oder Spalten, die die Migration selbst anlegt oder umbenennt.

---

## Tabellen in einer anderen Datenbank

Ein verwaltetes Modell mit `#[rustango(schema = "data_warehouse")]` und einer
`[tenancy.schema_aliases]`-Regel (siehe [Modelle](models.md#namen-pro-tenant-tenancyschema_aliases)) wird wie jedes
andere Modell migriert. Die Datei behält den **logischen** Namen
(`"schema": "data_warehouse"` an der Tabelle), sodass eine Datei jedem
Tenant dient; der Runner löst ihn für die Datenbank auf, die er migriert.

- **Geschwister-Datenbanken legen Tenant-Läufe an.** Vor dem Lauf eines
  Tenants (`migrate`, `migrate-tenants`, `create-tenant`) beansprucht der
  Runner dessen Namen in der Registry, legt seine Geschwister mit `CREATE
  DATABASE IF NOT EXISTS` an (Postgres: `CREATE SCHEMA IF NOT EXISTS`),
  außerhalb jeder Transaktion, und vergibt die Rechte (siehe
  [Tenant-Datenbanken](tenant-databases.md#hinweise-zu-mysql)). Ein Lauf
  außerhalb von Tenancy legt nichts an: Leg die Datenbank selbst an.
- **DDL wird qualifiziert** mit den physischen Namen: `CREATE TABLE`,
  `ALTER`, Indizes, `DROP` und FKs in beide Richtungen. Auf MySQL nennt ein
  FK aus einer Geschwister-Tabelle seine Eltern-Tabelle in der
  Tenant-Datenbank, da MySQL sonst im Geschwister suchen würde. FKs werden
  wie immer erst angelegt, wenn alle Tabellen existieren.
- **Eine Tabelle zieht nicht um.** Ändert man `schema` an einem Modell, dessen
  Tabelle in einer früheren Migration steht, verweigert `makemigrations` das
  mit `MigrateError::MovedTable`, das beide Orte nennt. Engine v1 verschiebt
  nie eine Tabelle zwischen Datenbanken. Behalte das `schema`, oder stell das
  Projekt auf [Engine v2](migrations-v2.md) um (`manage dbmigrate adopt`),
  dessen Operation `move_table` das übernimmt.
- **Rollback** (`downgrade`, `migrate <target>`) qualifiziert seine
  Umkehr-DDL mit denselben Namen. Er löscht Tabellen, nie eine
  Geschwister-Datenbank: ein geleertes Geschwister bleibt, bis der Tenant
  gelöscht wird.
- **Pläne zeigen beide Namen.** `migrate --dry-run` und `downgrade --plan`
  (unter Tenancy auch `downgrade --tenant <slug> --plan`) beginnen eine
  Migration mit platzierten Tabellen mit
  `-- places: data_warehouse = app_0123456789ab_dw`; `sqlmigrate`, das keine
  Datenbank hat, zeigt `-- places: logical`.
- **Halb gelaufene Migrationen** werden nicht fortgesetzt. MySQL committet
  jede DDL-Anweisung einzeln, also kann eine Migration über zwei Datenbanken
  mittendrin scheitern. Wie bei jeder Engine-v1-Migration auf MySQL ist der
  Fehler `MigrateError::PartiallyApplied`: Bring die Datenbank von Hand auf
  den Stand der Migration, dann `migrate --fake`. Engine v2 setzt stattdessen
  fort.
- **Keine Namen pro Tenant, kein Lauf.** Ein Tenant-Lauf ohne installierte
  Regel oder unter `no_tenant = "logical"` wird vor jedem DDL abgelehnt: Alle
  Tenants würden eine wörtliche Datenbank teilen. Konfiguriere die Regel, oder
  markiere das Modell mit `managed = false`. Dasselbe gilt für `apply_all`
  (den Modell-Bootstrap), der ein verwaltetes `schema`-Modell in jedem Fall
  ablehnt.
- **Eine geänderte Regel wird abgelehnt.** Die Registry speichert die Namen,
  mit denen jeder Tenant migriert wurde, und ein Lauf mit abweichenden Namen
  hält an, bevor er etwas anlegt. Die Regel wird nie geändert, sobald Tenants
  existieren (siehe [Tenant-Datenbanken](tenant-databases.md#die-regel-ändern)).
- **Idempotent**: `create-tenant --resume` und `migrate` über Tenants
  können jederzeit erneut laufen. Ein scheiternder Tenant stoppt die
  anderen nie; der Bericht nennt den Tenant und seine Datenbanken:
  `✗ acme [app_0123456789ab_web, app_0123456789ab_dw]: …`.
- Geteilte Geschwister (ein Map-Eintrag ohne Capture) enthalten nur
  nicht verwaltete Modelle: keine Migration legt sie an.

## Upgrade auf 0.51.2

> **0.51.0 und 0.51.1 wurden zurückgezogen (yanked)** — die Reconciliation, die sie versprachen, feuerte nie
> tatsächlich gegen echte 0.46–0.50-Datenbanken (0.51.0 verlagerte die Media-
> Tabellen auf System-Migrationen und kollidierte; der Schutz von 0.51.1 verlangte, dass eine
> Migration *rein* `CreateTable` sei, was keine generierte Migration ist).
> **Upgraden Sie direkt auf 0.51.2**, das beides behebt.

Für ein bestehendes Deployment ist das Upgrade ein schlichtes Deploy — kein
Reprovisionieren, kein manuelles DDL:

```bash
cargo run -- migrate
```

Das abgesicherte Fake-Initial handhabt die vorbestehenden Framework-Tabellen: das
erste `migrate` verzeichnet die System-Migration, deren Tabellen bereits existieren,
ins Ledger, ohne sie zu berühren, erstellt nur das, was wirklich fehlt,
und lässt Ihre Daten in Ruhe. Wenn eine Datenbank in einem wahrhaft
inkonsistenten partiellen Zustand ist, stoppt der Runner und sagt Ihnen, was er gefunden hat;
lösen Sie es mit `migrate --fake` auf, statt zu erzwingen.

---

## Siehe auch

- [`manage`-Leitfaden](manage.md#migrationen) — jedes Migrations-CLI-Verb, mit
  Beispielen.
- [Scaffolding](scaffolding.md) — woher `migrations/` und
  `system/migrations/` kommen.
- [Models](models.md) — das Derive, aus dem die Migrationen generiert werden.
