# Migrations-Engine v2: eine von Hand angelegte Tabelle (statt `--fake`)

Manchmal existiert eine Tabelle oder Spalte schon: Jemand hat sie von Hand angelegt, ein Skript hat sie angelegt, oder ein anderes System besitzt
das Schema und deine App kam später dazu. Engine v1 hatte dafür `migrate --fake`: die Migration als angewendet markieren und
nichts ausführen. Engine v2 hat kein `--fake`. Es hat zwei Operationen, `adopt_table` und `adopt_column`, die das
vorhandene Objekt gegen deine Definition **prüfen** und kein DDL ausführen, oder es **anlegen**, wenn es fehlt, sodass eine Datei
auf der Datenbank mit der Tabelle und auf einer frischen funktioniert.

Anders als bei `--fake` wird nichts auf Treu und Glauben übernommen: Weicht die Tabelle von der Datei ab, stoppt der Lauf und listet die
Unterschiede auf. Siehe [alle Operationen](migrations-v2-operations.md) für die anderen Operationen und [Engine v2](migrations-v2.md)
für die Verben.

## Eine Tabelle übernehmen

Angenommen, `gift_card` existiert, und du hast ein Modell `GiftCard` dafür hinzugefügt.

1. Führe `manage dbmigrate make --app orders gift_card` aus. Es schreibt eine Datei mit einer `create_table`-Operation.
2. Ändere den Namen dieser Operation von `create_table` zu `adopt_table`. Die übrigen Schlüssel bleiben (`table`, `indexes`,
   `checks`), die Datei ist also die vollständige Definition der Tabelle, wie sie sein soll:

   ```json
   {"op": "adopt_table", "v": 1,
    "table": {"name": "gift_card", "scope": "tenant",
     "fields": [
      {"column": "id", "ty": "i64", "nullable": false, "primary_key": true, "auto": true},
      {"column": "code", "ty": "string", "max_length": 40, "nullable": false},
      {"column": "balance_cents", "ty": "i64", "nullable": false, "default": "0"}]},
    "indexes": [{"name": "gift_card_code_key", "columns": ["code"], "unique": true, "constraint": true}]}
   ```

3. Führe `manage dbmigrate apply --plan` aus. Die Datei zeigt ihren Namen und kein SQL.
4. Führe `manage dbmigrate apply` aus. Die Engine liest die Tabelle aus der Datenbank und vergleicht sie mit der
   Definition: Spalten, Typen, Null-Regeln, Defaults, Schlüssel, Indizes, Checks und FKs; ein zusätzlicher Index, Check oder
   FK an der Tabelle zählt als Unterschied. Stimmen sie überein, wird die Migration aufgezeichnet, und die Zeilen bleiben unberührt.
   Existiert die Tabelle nicht (eine frische Datenbank, ein neuer Entwickler), wird sie aus der Definition angelegt.
5. `manage dbmigrate check --drift` zeigt danach keinen Drift.

Hast du `apply` schon mit der `create_table`-Version ausgeführt, schlug es mit „relation already exists“ fehl (die Meldung
unterscheidet sich je Backend), und die Migration zeigt in `status` `[!]`. Die Datei gilt nun als ausgeführt, daher wird ihre Änderung
abgelehnt (`MV2-E021`). Rolle sie zuerst zurück: `manage dbmigrate down 1` führt nichts aus, weil der fehlgeschlagene Schritt
nichts angelegt hat, und deine Tabelle samt Zeilen bleibt. Ändere dann die Operation und führe `apply` aus.

### Wenn die Prüfung fehlschlägt

`MV2-E023` listet jeden Unterschied als `<object> <what>: want <x>, got <y>`. Nichts wird geändert. Korrigiere entweder die Tabelle in der Datenbank oder die Definition in der Datei. Der Rat nach der
Liste („run `manage migrate` from the commit before `dbmigrate adopt`“) ist für die eigenen Tabellen des Frameworks geschrieben;
bei einer eigenen Tabelle zählt nur die Liste.

Schreibe die Namen, die die Tabelle bereits für ihre Indizes, Checks und FKs hat.

## Eine Spalte übernehmen

Existiert nur eine Spalte (und ihre Indizes) schon, nutze `adopt_column` statt `add_column`:

```json
{"op": "adopt_column", "v": 1, "table": "customer",
 "column": {"column": "phone", "ty": "string", "max_length": 30, "nullable": true},
 "indexes": [{"name": "customer_phone_idx", "columns": ["phone"]}]}
```

Ist die Spalte da, wird sie mit dieser Definition verglichen. Eine fehlende Spalte wird hinzugefügt, und jeder fehlende Index
wird angelegt; ein vorhandener Index wird verglichen. Die Spalte darf keinen `fk` tragen: Schreibe danach eine eigene
`add_fk`-Operation.

## Eine Übernahme zurückrollen

Das Zurückrollen einer `adopt_table` oder `adopt_column` führt kein SQL aus. Die Tabelle oder Spalte bleibt, egal ob sie vorher da war
oder die Übernahme sie in einer frischen Datenbank angelegt hat; die Migration wird nur aus dem Ledger genommen. Das ist
derselbe „Fake-Rollback“ wie früher, ein Rollback der Datei droppt also nie eine Tabelle, die du von Hand angelegt hast. Um sie zu droppen,
schreibe eine `drop_table`-Operation in eine spätere Datei.

## Verwandtes

- Eine von Hand vorgenommene Änderung an etwas anderem als einer Tabelle oder Spalte (ein einzelner Index, ein Check) wird
  mit einer `state_only`-Operation aufgezeichnet, die kein SQL ausführt; die Datenbank muss bereits übereinstimmen, sonst meldet es `check --drift`.
- Ein Projekt, das schon auf Engine v1 läuft, wechselt mit `dbmigrate adopt`, das einen Checkpoint pro App schreibt.
  Das ist ein anderer Befehl; siehe [Engine v2](migrations-v2.md).
- `apply --accept-drift <reason>` gilt nur für einen Adopt-Checkpoint, den `dbmigrate adopt` geschrieben hat, nicht für diese Operationen.
