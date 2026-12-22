# Schema-Aliase

Ein Modell kann in einer Datenbank (MySQL) oder einem Schema (Postgres) neben der eigenen des Tenants liegen. Markiere es mit `#[rustango(schema = "…")]`. Mit `[tenancy.schema_aliases]` ist der Name logisch: Jeder Tenant löst ihn in seinen eigenen physischen Namen auf.

Mehr dazu:

- Rechte, Logins, Purge und der Abschnitt "Die Regel ändern": [Tenant-Datenbanken](tenant-databases.md).
- Schema- oder Datenbanknamen aus gespeicherten Daten: [Namen aus gespeicherten Daten](tenant-databases.md#namen-aus-gespeicherten-daten).
- Migrationen: [Engine v2](migrations-v2.md#tabellen-in-einer-anderen-datenbank) und [Engine v1](migrations.md#tabellen-in-einer-anderen-datenbank).
- Das Modell-Attribut selbst: [Modelle](models.md#tabellen-in-einer-anderen-datenbank).

## Namen pro Tenant: `[tenancy.schema_aliases]`

Hat jeder Tenant seine eigenen Geschwister (`app_<hex>_dw` neben
`app_<hex>_web`), mach `schema` zu einem logischen Namen und gib die Regel an,
die den Datenbanknamen eines Tenants in den physischen Namen übersetzt:

```toml
[tenancy.schema_aliases]
pattern = '^(?P<prefix>app_[0-9a-f]{12})_web$'
no_tenant = "error"            # oder "logical"
[tenancy.schema_aliases.map]
data_warehouse = "{prefix}_dw"
```

```rust
#[derive(Model)]
#[rustango(table = "facts", schema = "data_warehouse")]   // verwaltet: Migrationen legen sie an
pub struct Fact { /* … */ }
```

Die Regel wird gegen die Datenbank geprüft, in der die Verbindung der Abfrage
ist (Postgres-Schema-Modus: das Schema des Tenants). Tenant
`app_0123456789ab_web` liest `app_0123456789ab_dw`.`facts`; ein anderer
Tenant liest seine eigene. Querysets, `select_related`, Relationsfilter,
Inserts, Updates, Deletes, Bulk-Writes, ViewSets, der Admin und Berechtigungen
lösen den Namen auf, ebenso Transaktionen und Verbindungen aus einem
Tenant-Pool, `with_tenant` / `for_each_tenant`, Jobs und der Scheduler (der
Job-Kontext trägt den Tenant). Namen werden einmal pro Datenbankname aufgelöst
und gecacht.

- `no_tenant`: Eine Datenbank, auf die das Pattern nicht passt (die Registry,
  der eigene Pool eines Tools), bekommt bei jeder Alias-Abfrage mit `"error"`
  einen Fehler, mit `"logical"` den logischen Namen. Der Start verweigert eine
  Registry, deren Datenbankname auf das Pattern passt.
- Das Pattern passt auf den ganzen Namen: `app_0123456789ab_web_old` passt
  nicht auf das Pattern oben, mit oder ohne `^` und `$`.
- Eine Vorlage mit Captures muss jede benannte Capture des Patterns nutzen,
  damit zwei Tenants nie einen Namen bekommen. Eine Vorlage ohne Capture ist
  ein Name, den alle Tenants teilen. Ein Tenant, dessen Name eine Capture leer
  lässt, wird verweigert.
- Kein geteilter Name und mit `no_tenant = "logical"` kein Map-Schlüssel darf
  auf das Pattern passen: Die eigene Datenbank eines Tenants könnte so heißen.
- Ein Tabellenname hat ein Schema: Zwei Modelle auf einer Tabelle mit
  verschiedenen `schema`-Werten werden beim Start und von den
  Migrationsbefehlen verweigert.
- Beim Start geprüft (`Cli::with_settings` oder
  `rustango::tenancy::install_schema_aliases` mit einer `SchemaAliasRule` im
  Code): Das Pattern kompiliert, jedes `{name}` ist eine benannte Capture, die
  Vorlagen und logischen Namen sind Bezeichner, und jeder logische Name, den
  ein Modell nutzt, steht in der Map. Gerenderte Namen werden pro Tenant
  geprüft.
- Die Regel wird einmal pro Prozess installiert; eine zweite Installation wird
  verweigert. Die Regel für bestehende Tenants zu ändern wird nicht
  unterstützt: Der Operator darf es nicht tun. Die Claims-Prüfung verweigert
  einen Lauf, dessen Namen von den beanspruchten abweichen (siehe
  [Tenant-Datenbanken](tenant-databases.md#die-regel-ändern)).
- Ohne `[tenancy.schema_aliases]` ändert sich nichts: `schema` ist der
  wörtliche Name.
- Rohes SQL und Code außerhalb eines Tenant-Scopes: siehe
  [Namen in deinem eigenen Code](#namen-in-deinem-eigenen-code).
- **Geteilte Namen** (ein Map-Eintrag ohne Capture) sind eine Datenbank für
  jeden Tenant: Nur `managed = false`-Modelle dürfen dort liegen, Tenants
  lesen dieselben Zeilen und bekommen nur `SELECT`.
- **Verwaltete Tabellen** brauchen die Regel: Migrationen legen sie in der
  physischen Datenbank an, ändern und löschen sie (siehe
  [Migrationen](migrations.md#tabellen-in-einer-anderen-datenbank)). Ohne
  Regel wird ein verwaltetes Modell mit `schema` verweigert, wenn Migrationen
  laufen; markiere es stattdessen mit `managed = false`.
- **SQLite** wird mit einer Regel nicht unterstützt: Eine Alias-Abfrage
  scheitert mit einem klaren Fehler.

## Namen in deinem eigenen Code

- Rohes SQL: `rustango::sql::tenant_schema("data_warehouse", &pool)` gibt den
  physischen Namen für einen Pool, eine Transaktion, `PoolConn`, `Tenant`,
  `TenantScope` oder `SchemaNames`; `tenant_schema(…, &CurrentTask)` liest den
  Tenant der Task; `tenant_schema_on(…, &mut conn)` fragt die Verbindung.
  Eine rohe `&mut PgConnection` im Request eines anderen Tenants nimmt die
  Namen des Requests: Nutze `&mut TenantConn` oder den Pool des Tenants.
- Ein Name aus Daten: `rustango::sql::tenant_schema_strict(name, &pool)`
  nimmt einen Schlüssel der Map oder eine der eigenen Datenbanken des Tenants
  und lehnt jeden anderen ab; `tenant_databases(&pool)` listet sie auf (siehe
  [Namen aus gespeicherten Daten](tenant-databases.md#namen-aus-gespeicherten-daten)).
- Code, den kein Tenant-Scope umschließt (eine CLI-Task, ein Test, eine
  selbst geöffnete Verbindung): Führe ihn in
  `rustango::sql::with_schema_names(names, fut)` aus. Unter einer Regel nutzen
  schlichte Verbindungen und `CurrentTask` in `fut` dann `names`.
- `rustango::sql::compile_with_names(names, || dialect.compile_select(&q))`
  kompiliert eine Anweisung mit `names`, für SQL, das du selbst ausführst.
- `tenant_schema` nimmt jede `SchemaSource`: einen Pool, eine Transaktion, einen
  Tenant-Extractor, `SchemaNames` oder `CurrentTask`. `source.own_name()` ist
  der eigene Datenbankname des Tenants (Postgres im Schema-Modus: sein Schema)
  oder `None`, wenn die Quelle zu keinem Tenant gehört.
- `SchemaNames::mapped(tenant, [(logical, physical)])` baut Namen von Hand;
  `names.physical(logical)` liest einen.
- Eine Regel im Code: `SchemaAliasRule::new(pattern, NoTenant::Error, map)`,
  dann `rustango::tenancy::install_schema_aliases(rule)` vor der ersten
  Abfrage.
- Jede Verweigerung ist ein typisierter `SchemaAliasError`.

Grenzen:

- **Kein `truncate_cascade`.** `Model::truncate` leert die eigene Tabelle
  des Modells (ein geteilter Name lehnt es wie jedes Schreiben ab);
  `truncate_cascade` gibt `ExecError::QualifiedTableUnsupported` zurück, da
  es die Tabellen, die auf eine Tabelle in einer anderen Datenbank verweisen,
  nicht findet. Auf MySQL leert `truncate_cascade` auf einer Tenant-Tabelle auch
  ihre Kindtabellen in den Geschwister-Datenbanken.
- M2M-Verknüpfungstabellen liegen in der eigenen Datenbank des Tenants.
- Der Login der Verbindung braucht Rechte auf der anderen Datenbank (MySQL:
  zum Beispiel ``GRANT ALL ON `app\_0123456789ab\_dw`.*``, auf genau diesen
  Namen).

## Fehler

Jede Ablehnung ist ein `SchemaAliasError`. Er ist `#[non_exhaustive]`: Beende ein `match` mit `_`. Die häufigsten:

- `NoMatch` / `NoTenant` / `NoMapEntry`: Der Datenbankname passt nicht zum Muster, es ist kein Tenant bekannt und `no_tenant = "error"`, oder der Map fehlt der logische Name.
- `SharedReadOnly`: ein Schreibzugriff auf ein Modell mit gemeinsamem Namen.
- `NotOwn`: Der strikte Resolver bekam einen Namen, der nicht dem Tenant gehört.
- `RuleChanged`: Die Regel liefert jetzt einen anderen Namen als den beanspruchten. Stelle die Regel wieder her (siehe [Die Regel ändern](tenant-databases.md#die-regel-ändern)).
- `AlreadyInstalled`: eine zweite Regel im selben Prozess.
- `TwoSchemas`, `Collision`, `Reserved`, `BadSiblingName`, `EmptyCapture`: Die Regel oder ein Modell verletzt eine der obigen Regeln.

## Zurückrollen

`rustango::migrate::downgrade_plan(&pool, dir, steps)` (Engine v1; auch `Builder::downgrade_plan`) liefert das SQL, das ein Rollback ausführen würde, ohne es auszuführen. Aliasierte Tabellen zeigen die physischen Namen, die diese Datenbank auflöst. Ein Rollback löscht Tabellen, nie eine Geschwister-Datenbank. Für Engine v2 siehe [Rollback](migrations-v2-rollback.md).
