# Migrationen & die Migrations-Engine

> **Engine v1.** Diese Seite behandelt Migrations-Engine v1, die MariaDB-Projekte und noch nicht umgestellte
> Projekte nutzen. Ein Projekt aus `cargo rustango new` startet auf [Engine v2](migrations-v2.md) (`manage dbmigrate`).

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
ein `DropColumn` / `DropTable` emittiert. Aufgescaffoldete Projekte liefern ein
**leeres** `system/migrations/`; das erste `cargo run -- migrate`
generiert und wendet es an (siehe [Scaffolding](scaffolding.md)).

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

> **Benötigt das Feature `tenancy`.** `--fake`, `--system` und `--all-tenants`
> werden nur vom Tenancy-Dispatcher ausgewertet. In einem Single-Tenant-Build
> nimmt das Verb `migrate` ein positionales Ziel, `--dry-run` und `--squash`
> und lehnt alles andere mit `unknown flag` ab.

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

## Migrate-Signale

Receiver von `rustango::orm::signals::migrate::connect_pre_migrate` und
`connect_post_migrate` laufen vor und nach einem Migrate-Lauf. Ihr Kontext
enthält den `pool` des Laufs und seinen `tenant`-Slug
(`None` für die Registry oder einen Lauf mit einer einzigen Datenbank). Ein
Tenant-Lauf sendet einmal pro Tenant mit dem Pool dieses Tenants, auf jedem
Backend, sodass ein `post_migrate`-Receiver jeden Tenant befüllen kann.

## Ein neuer Unique-Schlüssel über doppelte Zeilen

Bevor eine Migration einer bestehenden Tabelle einen Unique-Index oder eine Unique-Spalte hinzufügt, prüft `migrate`, dass sich keine zwei Zeilen den Schlüssel teilen (Zeilen mit einem NULL darin werden ignoriert). Tun es welche, stoppt es vor jeder DDL und gibt ein `SELECT … GROUP BY … HAVING COUNT(*) > 1` aus, das sie auflistet. Die Prüfung liest die Tabelle einmal pro neuem Schlüssel, kostet auf einer großen Tabelle also einen vollständigen Scan. Sie wird nach einem Datenschritt in derselben Migration übersprungen, denn der könnte die Duplikate gerade entfernen, und für Tabellen oder Spalten, die die Migration selbst anlegt oder umbenennt.

---

## Tabellen in einer anderen Datenbank

Ein verwaltetes Modell mit `#[rustango(schema = "data_warehouse")]` und einer
`[tenancy.schema_aliases]`-Regel (siehe [Modelle](models.md)) wird wie jedes
andere Modell migriert. Die Datei behält den **logischen** Namen
(`"schema": "data_warehouse"` an der Tabelle), sodass eine Datei jedem
Tenant dient; der Runner löst ihn für die Datenbank auf, die er migriert.

- **Geschwister-Datenbanken werden zuerst angelegt.** Vor einer Migration,
  die eine Tabelle mit Alias berührt, führt der Runner
  `CREATE DATABASE IF NOT EXISTS` mit Zeichensatz und Collation der
  Tenant-Datenbank aus (Postgres: `CREATE SCHEMA IF NOT EXISTS`), außerhalb
  jeder Transaktion, mit dem migrierenden Login. `create-tenant` prüft, ob
  dieser Login sie anlegen darf, und nennt die, die er nicht darf.
- **DDL wird qualifiziert** mit den physischen Namen: `CREATE TABLE`,
  `ALTER`, Indizes, `DROP` und FKs in beide Richtungen. Auf MySQL nennt ein
  FK aus einer Geschwister-Tabelle seine Eltern-Tabelle in der
  Tenant-Datenbank, da MySQL sonst im Geschwister suchen würde. FKs werden
  wie immer erst angelegt, wenn alle Tabellen existieren.
- **Verschieben** einer Tabelle in ein Geschwister oder heraus (Ändern von
  `schema`) ist eine `SetTableSchema`-Operation: MySQL `RENAME TABLE`,
  Postgres `ALTER TABLE … SET SCHEMA`.
- **Rollback** (`downgrade`, `migrate <target>`) qualifiziert seine
  Umkehr-DDL mit denselben Namen. Er löscht Tabellen, nie eine
  Geschwister-Datenbank: ein geleertes Geschwister bleibt, bis der Tenant
  gelöscht wird.
- **Pläne zeigen beide Namen.** `migrate --dry-run`, `downgrade --plan`
  (unter Tenancy auch `downgrade --tenant <slug> --plan`) und `sqlmigrate`
  beginnen eine Migration mit Alias-Tabellen mit
  `-- schema aliases: data_warehouse = deep_0123456789ab_dw` (`sqlmigrate`,
  das keine Datenbank hat, zeigt den logischen Namen).
- **Halb gelaufene Migrationen werden fertig.** MySQL committet jede
  DDL-Anweisung einzeln, also kann eine Migration über zwei Datenbanken
  mittendrin scheitern. Die committeten Anweisungen werden in
  `rustango_migrate_journal` in der Tenant-Datenbank gespeichert; ein
  erneutes `migrate` (oder `create-tenant --resume`) überspringt sie und
  macht weiter, ohne "already exists" und ohne einen Datenschritt doppelt.
  Die Tabelle verschwindet, sobald die Migration aufgezeichnet ist. Nur
  Migrationen, die Alias-Tabellen berühren, werden protokolliert, und ein
  unter `LOCK TABLES` getauschter FK nicht. Ein solcher Fehler ist
  `MigrateError::Resumable` (andere halb gelaufene Migrationen bleiben
  `PartiallyApplied`).
- **Eine geänderte Regel wird erkannt.** Jede Datenbank speichert die
  physischen Namen, mit denen sie migriert wurde, in
  `rustango_schema_aliases`. Ändern sich Muster oder Map, oder wird die
  Datenbank umbenannt, sodass ein Name abweicht, verweigert migrate vor
  jedem Anlegen und nennt beide. Stelle die Regel wieder her, oder
  verschiebe die Tabellen und aktualisiere diese Tabelle. Eine Rotation der
  Tenant-URL auf dieselbe Datenbank ändert nichts.
- **Ein vor der Regel migrierter Tenant** funktioniert: seine erste
  Alias-Migration legt die Geschwister und den Eintrag an.
- **Idempotent**: `create-tenant --resume` und `migrate` über Tenants
  können jederzeit erneut laufen. Ein scheiternder Tenant stoppt die
  anderen nie; der Bericht nennt den Tenant und seine Datenbanken:
  `✗ acme [deep_0123456789ab_web, deep_0123456789ab_dw]: …`.
- Ohne Regel verweigern Migrationen ein verwaltetes `schema`-Modell;
  markiere es mit `managed = false`. `apply_all` (der Modell-Bootstrap)
  verweigert es in jedem Fall, ebenso Migrations-Engine v2 (`dbmigrate`):
  Schema-Aliase brauchen Engine v1.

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
