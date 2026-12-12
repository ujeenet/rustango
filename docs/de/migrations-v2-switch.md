# Wechsel von Engine v1 zu v2

Engine v2 ist die empfohlene Engine; siehe [Warum Engine v2](migrations-v2.md#warum-engine-v2). Engine v1
(`manage migrate`, `makemigrations`) ist bei 1.0 eingefroren: nur Fehlerkorrekturen, keine neuen Funktionen. Ein Projekt
wechselt einmal mit `manage dbmigrate adopt`.

## Vorher

- **Backend.** Engine v2 läuft auf PostgreSQL, SQLite und MySQL 8.0.16+. Ein MariaDB-Server wird von jedem Verb, auch
  `adopt`, abgelehnt, bevor etwas geschrieben wird. Ein MariaDB-Projekt bleibt bei Engine v1.
- **Jede Datenbank auf dem v1-Head.** Führe `manage migrate` mit dem letzten Engine-v1-Release aus, das du genutzt hast
  (unter Tenancy auch `migrate-registry` und `migrate-tenants`). Es ändert nichts an einer Datenbank, die schon auf dem
  Head ist. Es repariert auch Framework-FKs, die Releases vor 0.61.4 ohne `ON DELETE CASCADE` angelegt haben; das zählt nur
  für eine Datenbank, deren System-Kette vor 0.61.4 begann.
- **Ein Blatt pro App.** `adopt` lehnt eine App mit zwei Blatt-Migrationen ab. Führe sie vorher zusammen.
- **Committe deine Arbeit.** `adopt` löscht die v1-Dateien; git behält sie.

Eine Datenbank, deren Projektdateien oder Framework-Tabellen hinter dem Head sind, wird abgelehnt, bevor etwas geschrieben
wird. Migriere sie mit `manage migrate` ab dem Commit vor `adopt` und wende dann erneut an.

## Schritte

1. Führe einmal `manage dbmigrate adopt` aus und committe das Ergebnis. Es schreibt einen Checkpoint pro App-Ordner und
   Ziel aus dem letzten v1-Snapshot und löscht dort die v1-Dateien.
2. Lies, was es auflistet. Datenoperationen und Callbacks von Engine v1 entfallen: Sie laufen nach dem Wechsel bei einer
   frischen Installation nicht. Verschiebe, was du noch brauchst, in einen [Rust-Datenschritt](migrations-v2-data-steps.md).
3. Führe `manage dbmigrate check` aus, dann `manage dbmigrate apply` auf jeder Datenbank.
4. Deploye. Führe in der CI `manage dbmigrate check --offline` und `manage dbmigrate make --check` aus.

Weicht eine Datenbank vom Checkpoint ab, lehnt `apply` ab. Behebe den Unterschied, oder halte den Checkpoint trotzdem mit
`apply --accept-drift <Grund>` fest. `check --drift` zeigt den Unterschied vorab.

## Unter Tenancy

Führe `apply` einmal aus: Es deckt die Registry und jeden Tenant ab, wie jeder Fleet-Lauf (siehe
[Unter Tenancy](migrations-v2.md#unter-tenancy)). Die Verben von Engine v1 (`migrate`, `migrate-tenants`,
`migrate-registry`, `downgrade`) lehnen das Projekt danach ab und nennen das `dbmigrate`-Verb. Ein Tenant hinter dem
v1-Head wird wie oben abgelehnt, bevor etwas geschrieben wird.

Nach einem Upgrade auf 0.95.0 wendet der Lauf auch den Systemschritt `rustango_tenancy_role_managed` an. Markiere dann jede
Rolle, die deine Seeds und SSO-Rollenzuordnungen nennen, mit `manage adopt-role <tenant> <name>`. Siehe
[Systemschritte](migrations-v2.md#systemschritte).

## Grenzen

- Der Wechsel ist einseitig. Ein v2-Rollback hält am Adopt-Checkpoint an.
- Der Ordner `system/migrations` und die v1-Ledger-Tabelle bleiben, wie sie waren. Engine v2 liest sie nicht.
- Beide Engines in einem Projekt zu mischen wird abgelehnt.
- Namen und Defaults im Checkpoint sind so geschrieben, wie Engine v1 sie auf dem verbundenen Backend ausgab. Prüfe andere
  Backends mit `manage dbmigrate check --backends pg,mysql,sqlite`.

## Kubernetes

Ersetze den alten Migrationsschritt durch `manage dbmigrate apply` und setze `[migrate] boot = "wait"`. Siehe
[Deployment auf Kubernetes](deploying-kubernetes.md).
