# Migrations-Engine v2: Zurückrollen

`manage dbmigrate down` macht angewendete Migrationen rückgängig, die neueste zuerst, anhand der Datei, die jede ausgeführt hat (im
Ledger gespeichert); ein Rollback funktioniert also auch, nachdem du die Datei geändert oder gelöscht hast. Zu Verben und Flags siehe
[Engine v2](migrations-v2.md).

## Erst planen

```sh
manage dbmigrate down 2 --plan
```

`down` plant jeden Rollback, bevor es etwas ausführt. Ein Blocker irgendwo bedeutet, dass keine Anweisung läuft, und jeder
Blocker wird mit der Abfrage ausgegeben, die die Zeilen findet. `--plan` (oder `--dry-run`) gibt diesen Plan aus und führt
nichts aus. Mach es dir zur Gewohnheit: Ein Rollback kann Daten droppen.

## N Migrationen zurückgehen

```sh
manage dbmigrate down        # one migration
manage dbmigrate down 3      # the last three
```

N zählt angewendete Migrationen in der Reihenfolge, in der das Ledger sie aufgezeichnet hat, über alle Apps hinweg, nicht in Dateireihenfolge. Ein Squash-
Checkpoint, der über bereits ausgeführten Dateien aufgezeichnet wurde, zählt nicht als eigener Schritt, ebenso wenig ein
Adopt-Checkpoint: `down` nimmt Dateien anderer Apps auf beiden Seiten davon. Ein `down N`, das darüber hinaus bis zu
einem Adopt-Checkpoint reicht, wird als Ganzes abgelehnt (`MV2-E022`): nichts wird zurückgerollt. `down --to <Adopt-ID>`
macht alles danach rückgängig.

## Zu einer benannten Migration zurückgehen

```sh
manage dbmigrate down --to 0004_rename
```

`--to <id>` lässt `<id>` angewendet und rollt zurück, was von ihr abstammt: spätere Dateien derselben App (über
`parents`) und Dateien jeder App, die von ihnen per `depends_on` abhängen. Dateien nicht verwandter Apps, die danach liefen, bleiben. Die ID
muss hier angewendet sein, sonst stoppt der Befehl mit „is not applied here“. `down 3` und `--to` zusammen werden abgelehnt.
Schreibe `<app>:<id>` (`catalog:0004_rename`), wenn mehrere Apps diese ID haben: Eine bloße ID, die sie teilen, wird
abgelehnt; die Meldung nennt jede `<app>:<id>`.

## Zurück auf null

Es gibt kein Schlüsselwort `zero`: `down --to zero` schlägt mit „`zero` is not applied here“ fehl. Zähle, was angewendet ist
(`manage dbmigrate status`), und gib `down` mindestens so viele. Eine größere Zahl ist in Ordnung; es hält an der
ältesten angewendeten Datei an.

```sh
manage dbmigrate down 100 --plan
manage dbmigrate down 100 --accept-data-loss
```

Was du bekommst:

- Deine Tabellen werden samt Zeilen gedroppt. Das Zurückrollen eines `create_table` droppt die Tabelle immer.
- Das Ledger ist danach leer, und `apply` baut alles neu auf. Die eigenen `rustango_*`-Tabellen des Frameworks
  bleiben: Sie haben ihre eigene Kette.
- Eine Datenbank mit Daten hat meist Blocker. Der Plan listet jeden auf (siehe unten). `--accept-data-loss` räumt die
  Blocker zu gedroppten Tabellen und Spalten, indem es sie leer neu anlegt. Die anderen räumt es nicht.
- Ein `down`, das einen Adopt-Checkpoint erreicht (Engine v2 rollt nie in Engine v1 zurück) oder, nach
  `squash --prune`, den Squash-Checkpoint, wird als Ganzes abgelehnt (`MV2-E022`) und rollt nichts zurück. In so einem
  Projekt nimm `down --to <Checkpoint-ID>`: es macht alles nach dem Checkpoint rückgängig.
- Unter Tenancy braucht `down` `--registry`, `--tenant <slug>` oder `--all-tenants`; siehe
  [Engine v2](migrations-v2.md).

Auf einer Wegwerf-Datenbank ist es schneller, die Datenbank zu droppen und `apply` auszuführen.

## Was einen Rollback blockiert

- **Gedroppte Daten.** Ein `drop_table` oder `drop_column` in einer Migration, die du zurückrollst, kann seine Zeilen nicht zurückbringen. Es
  braucht `--accept-data-loss` (die Tabelle oder Spalte kommt leer zurück), oder eine Datenoperation, die sie `restores`, oder ein
  Archiv: Eine NOT-NULL-Spalte ohne Default kann nur über `"restore": "archive"` an ihrem Drop zurückkommen.
- **Zeilen, die nicht zum älteren Schema passen.** Bevor er etwas ausführt, prüft der Rollback die Zeilen: NULLs, wo
  NOT NULL zurückkommt, Duplikate, wo ein Unique-Index zurückkommt (auch ein partieller), Waisen, wo ein FK zurück-
  kommt, zu lange oder außerhalb des Bereichs liegende Werte für einen schmaleren Typ und Zeilen, die einen Check verletzen. Jeder Treffer wird mit
  seiner Abfrage ausgegeben. Korrigiere die Zeilen und führe den Plan erneut aus. Zeilen, die nach einem archivierten Drop entstanden, haben keinen archivierten Wert, sodass eine
  NOT-NULL-Spalte für sie nicht zurückkommen kann.
- **Schritte ohne Rückweg.** Eine `raw_sql`-Operation ohne `down` für ein Backend, auf dem sie lief, eine Datenoperation, deren `down`
  `{"irreversible": ...}` ist, ein Datenschritt, den der Build nicht registriert, ein `create_extension`.
- **Der Boden.** Ein Adopt-Checkpoint oder ein Squash-Checkpoint, dessen ersetzte Dateien per `prune` gelöscht wurden.
- **Die Zeile eines neueren Releases.** Eine Ledger-Zeile in einem Zustand, den ein neueres rustango-Release
  hinzugefügt hat, oder eine halb fertige Zeile, deren Plan ein neueres Release geschrieben hat. Aktualisieren Sie zuerst
  rustango; siehe [Rolling Deploys](migrations-v2.md#rolling-deploys).

Das Zurückrollen einer `adopt_table`, einer `adopt_column`, eines `state_only` oder einer `extern_table` führt kein SQL aus. Siehe
[eine Tabelle von Hand übernehmen](migrations-v2-adopt.md).

## Abhängigkeiten zwischen Apps und `--cascade`

`down --to <id>` lehnt ab, wenn Migrationen in anderen Apps von `<id>` abhängen. Es listet sie auf und verlangt `--cascade`,
das sie ebenfalls zurückrollt.

```sh
manage dbmigrate down --to 0003_fields_contract --cascade --accept-data-loss
```

Ein Squash kann dies dort auslösen, wo es vorher nicht auftrat. Ein Checkpoint steht für jede Datei, die er ersetzt, und sein
`depends_on` zeigt auf die Dateien der anderen Apps, von denen die ersetzten Dateien abhingen. Eine App, deren Checkpoint von
deinem abhängt, ist nun also von jeder Datei abhängig, die dein Checkpoint ersetzt hat. Zum Beispiel brauchte das Zurückrollen von `catalog` auf
`0004_rename` vor dem Squash kein `--cascade`; danach hängt der `orders`-Checkpoint von dem von `catalog` ab, und der Befehl verlangt
`--cascade`.

Ein kaskadierter Checkpoint, der über noch auf der Platte liegenden Dateien aufgezeichnet wurde, wird nur aus dem Ledger genommen: kein SQL, und seine
Tabellen und Zeilen bleiben. Ein späteres `apply` zeichnet den Checkpoint erneut auf, nachdem es ersetzte Dateien ausgeführt hat, die nicht mehr angewendet sind.

## Wenn ein Rollback mittendrin stoppt

Eine Migration, deren Rollback fehlschlug oder abgebrochen wurde, ist halb zurückgerollt. Führe dasselbe `down` erneut aus: Es beendet diese
zuerst, und sie zählt als eines deiner N. Um stattdessen vorwärts zu gehen, führe `apply --resume-forward` aus. Ein einfaches `apply`
lehnt eine halb zurückgerollte Migration ab.

`apply <earlier id>` würde ebenfalls rückwärts gehen; es verlangt `--allow-rollback`. Bevorzuge `down`: Es plant und
gibt die Blocker aus.
