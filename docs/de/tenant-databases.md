# Tenant-Datenbanken auf einem gespeicherten Server

Ein Tenant im Datenbankmodus kann eine eigene Datenbank-URL mitbringen, oder
rustango legt die Datenbank für ihn an. Diese Seite zeigt den zweiten Weg von
Anfang bis Ende: Server speichern, testen, Tenants darauf anlegen, ihre
ihre Logins verwalten, sie löschen.

rustango legt für jeden Tenant eine Datenbank mit dem Slug als Namen an und
einen eigenen Login, der nur auf diese Datenbank Rechte hat. Beides wird in
`rustango_tenant_databases` festgehalten. Das Passwort des Logins wird
abgeleitet, nicht gespeichert (siehe [5](#5-der-eigene-login-eines-tenants)). Nur eine festgehaltene
Datenbank wird von rustango je gelöscht.

Wie die zwei Speichermodi, Pools und Routing zusammenpassen, steht unter
[Multi-Tenancy](tenancy.md).

## Inhaltsverzeichnis

- [Bevor du anfängst](#bevor-du-anfängst)
- [Rechte](#rechte)
- [1. Den geheimen Schlüssel setzen](#1-den-geheimen-schlüssel-setzen)
- [2. Den Server speichern](#2-den-server-speichern)
- [3. Ihn testen](#3-ihn-testen)
- [4. Einen Tenant anlegen](#4-einen-tenant-anlegen)
- [5. Der eigene Login eines Tenants](#5-der-eigene-login-eines-tenants)
- [6. Einen Tenant löschen](#6-einen-tenant-löschen)
- [7. Einen Tenant aus seinem Namen anlegen](#7-einen-tenant-aus-seinem-namen-anlegen)
- [8. Datenbanknamen: `[tenancy.provision]`](#8-datenbanknamen-tenancyprovision)
- [9. App-Setup nach dem Anlegen](#9-app-setup-nach-dem-anlegen)
- [10. Der Registry-Admin](#10-der-registry-admin)
- [Der geheime Schlüssel: Backup und Rotation](#der-geheime-schlüssel-backup-und-rotation)
- [Backup und Wiederherstellung](#backup-und-wiederherstellung)
- [Hinweise zu PostgreSQL](#hinweise-zu-postgresql)
- [Hinweise zu MySQL](#hinweise-zu-mysql)
- [Die Regel ändern](#die-regel-ändern)
- [Namen aus gespeicherten Daten](#namen-aus-gespeicherten-daten)
- [Lokale Entwicklung mit Docker](#lokale-entwicklung-mit-docker)

## Bevor du anfängst

- Der Server läuft mit dem Backend der Registry. Eine Postgres-Registry legt
  Postgres-Tenants an, und so weiter.
- **PostgreSQL 15 oder neuer.** Vor 15 darf jeder Login im Schema `public`
  jeder Datenbank Tabellen anlegen, auch in der der Registry.
  `test-db-server` lehnt ältere Server ab.
- Der Admin-Login braucht diese Rechte:

| Backend | Rechte |
|---|---|
| PostgreSQL | `CREATEDB` und `CREATEROLE`, oder Superuser |
| MySQL / MariaDB | globales `CREATE`, `DROP`, `CREATE USER` und jedes Datenbankrecht `WITH GRANT OPTION` |
| SQLite | ein beschreibbares Verzeichnis; Tenants sind `<dir>/<slug>.db` |

Rechte aus MySQL-Rollen zählen, wenn die Rolle standardmäßig aktiv ist
(`SET DEFAULT ROLE`). Das vollständige Bild steht unter [Rechte](#rechte).

## Rechte

Jeder Weg, einen Tenant anzulegen, nutzt einen anderen Login und braucht
andere Rechte. **Test connection**, `test-db-server` und das Anlegen selbst
prüfen dieselbe Liste, nennen, was fehlt, und geben die Anweisungen aus, die
es beheben. Ein Anlegen wird abgelehnt, bevor irgendetwas entsteht.

| Option | Wo die Daten liegen | Genutzter Login | Eigener Login des Tenants | Nötige Rechte |
|---|---|---|---|---|
| Datenbank, neu auf einem gespeicherten Server | eine neue Datenbank mit dem Slug als Namen | der Admin-Login des Servers, einmalig | ja | Datenbanken anlegen, Logins anlegen, Rechte vergeben |
| Datenbank, vorhandene URL | die Datenbank in der URL | der Login in der URL | der der URL | keine: nichts wird angelegt; der Login muss Tabellen anlegen dürfen |
| Datenbank auf dem Server der Registry | eine vorhandene Datenbank dort | der der Registry (`DATABASE_URL`), geteilt | nein, nicht isoliert | keine: nichts wird angelegt |
| Schema (nur PostgreSQL) | ein Schema in der Registry-Datenbank | der der Registry (`DATABASE_URL`), zum Anlegen | ja, standardmäßig eine eigene Rolle (siehe [Tenancy](tenancy.md)) | `CREATE` auf der Registry-Datenbank und `CREATEROLE` |

Um einem Login die Rechte zu geben, führe als Admin aus. MySQL / MariaDB, als
`root`:

```sql
GRANT CREATE, DROP, CREATE USER ON *.* TO 'rustango'@'%';
GRANT ALL PRIVILEGES ON *.* TO 'rustango'@'%' WITH GRANT OPTION;
```

PostgreSQL, als Superuser:

```sql
ALTER ROLE rustango CREATEDB CREATEROLE;
-- schema mode: the registry's login
GRANT CREATE ON DATABASE app TO rustango;
```

Der MySQL-Login `rustango` aus der generierten docker-compose hat nur Rechte
auf seine eigene Datenbank: Speichere den Server stattdessen mit `root` als
Admin-Login. Sagt der Server nicht, was ein Login darf, meldet die Prüfung
„unknown" und lässt das Anlegen trotzdem versuchen. Oder überspringe all das:
Nutze eine vorhandene Datenbank-URL.

## 1. Den geheimen Schlüssel setzen

Server-Passwörter und neue Tenant-URLs werden versiegelt gespeichert
(`enc:v1:`), mit einem Schlüssel, der aus `RUSTANGO_SECRET_KEY` abgeleitet
wird. Nimm 32 oder mehr Zufallsbytes:

```bash
export RUSTANGO_SECRET_KEY="$(openssl rand -base64 48)"
```

In PowerShell:

```powershell
$bytes = New-Object byte[] 48
[Security.Cryptography.RandomNumberGenerator]::Create().GetBytes($bytes)
$env:RUSTANGO_SECRET_KEY = [Convert]::ToBase64String($bytes)
```

Ohne Schlüssel oder mit einem leeren wird ein Server-Passwort abgelehnt und
eine Tenant-URL unversiegelt mit einer Warnung gespeichert (abgelehnt unter
`RUSTANGO_REQUIRE_SEALED_SECRETS=1`). Die Datenbankserver-Seiten der Konsole
und ihre Seite **New tenant** zeigen ein Banner, solange der Schlüssel fehlt
oder zu kurz ist.

Auf den Tiers dev und test (`RUSTANGO_ENV` nicht gesetzt, `dev` oder `test`)
fällt ein nicht gesetzter Schlüssel auf einen in `var/.rustango_secret.key`
gespeicherten zurück, in jedem Binary, das versiegelt oder öffnet. Die Datei wird
vom Arbeitsverzeichnis aufwärts bis zur Wurzel des Cargo-Workspace gesucht (dem
nächsten Verzeichnis mit `Cargo.lock`); eine neue entsteht in dieser Wurzel, oder
außerhalb eines Cargo-Projekts im Arbeitsverzeichnis. Sobald du
`RUSTANGO_SECRET_KEY` setzt, öffne die Werte, die die Datei versiegelt hat:

```bash
export RUSTANGO_SECRET_KEY_PREVIOUS="$(base64 < var/.rustango_secret.key | tr -d "\n")"
```

In PowerShell:

```powershell
$env:RUSTANGO_SECRET_KEY_PREVIOUS = [Convert]::ToBase64String([IO.File]::ReadAllBytes((Resolve-Path "var/.rustango_secret.key")))
```

und versiegle sie dann neu wie unter [Rotation](#der-geheime-schlüssel-backup-und-rotation).

## 2. Den Server speichern

Konsole: **Organizations → Database servers**. CLI:

```bash
cargo run -- add-db-server main --host db.internal --user admin --tls require
```

Das Passwort wird verdeckt abgefragt und versiegelt gespeichert. TLS ist
standardmäßig `require`. Alle Flags stehen in [manage.md](manage.md).

## 3. Ihn testen

```bash
cargo run -- test-db-server main
```

Der Befehl meldet sich an und gibt die Server-Version aus und, je eine Zeile,
ob der Admin Datenbanken anlegen, Logins anlegen und Rechte vergeben darf.
Fehlt eines, nennt er es und gibt die Anweisungen aus, die es beheben (siehe
[Rechte](#rechte)). Auf der Konsolenseite **New tenant** führt **Test
connection** mit einem Slug außerdem jede Prüfung aus, die ein Anlegen vor
jeder DDL ausführt: Slug frei, Routing frei, und keine Datenbank und kein
Login mit diesem Namen.

## 4. Einen Tenant anlegen

Konsole: **Organizations → New tenant**, Datenbankmodus, **Create a new
database on a saved server**. CLI:

```bash
cargo run -- create-tenant acme --server main
```

Der Lauf legt Datenbank, Login und Rechtevergabe an, meldet sich als neuer
Login an, registriert den Tenant, führt seine Migrationen aus und aktiviert
ihn. Ein Fehler, nachdem die Datenbank existiert, löscht, was der Lauf
angelegt hat. Die URL des Tenants enthält den neuen Login, aber kein Passwort: Jeder Pod
leitet es ab (siehe [5](#5-der-eigene-login-eines-tenants)).

Der `backend_kind` des Tenants ist das Backend der Registry, gespeichert als
`postgres`, `mysql` oder `sqlite`. Ältere Zeilen mit `pg`, `postgresql`, `mariadb`
oder `sqlite3` lassen sich weiter lesen; `check-tenants` listet sie und
`repair-tenant` schreibt sie neu.

Um dem Tenant seinen ersten Admin zu geben, trag im Formular die Admin-E-Mail
ein (Benutzername optional; Standard ist die E-Mail), oder per CLI:

```bash
cargo run -- create-tenant acme --server main --admin-email admin@example.com
```

Der Lauf legt einen Superuser ohne nutzbares Passwort an, bevor der Tenant
live geht. Der Admin setzt sein Passwort selbst über einen Link, der einmal
funktioniert, 72 Stunden lang, nur für diesen Tenant. Mit
`Builder::first_admin_mailer` wird er ihm gemailt; sonst zeigt die Konsole
ihn nach dem Absenden **einmal** an, und die CLI gibt ihn aus. Kopiere ihn
dann. Ein verlorener oder abgelaufener Link:
`cargo run -- set-password-link acme admin@example.com`. Details:
[Erster Admin](operator-console.md#erster-admin).

## 5. Der eigene Login eines Tenants

Ein Datenbank-Tenant meldet sich auf PostgreSQL und MySQL / MariaDB mit einem
eigenen Login an. Sein Passwort wird nie eingetippt oder gespeichert. Jeder Pod
leitet es aus `RUSTANGO_TENANT_ROLE_SECRET` (base64, 32+ Bytes:
`openssl rand -base64 32`, auf jedem Prozess gleich) und dem
`login_generation` des Tenants ab. Die URL des Tenants enthält den Login-Namen
und kein Passwort. Ein SQLite-Tenant hat keinen Login: Seine Isolation ist
seine Datei.

`ensure-tenant-roles` verwaltet diese Logins. Wähle eine Aktion, oder keine,
um jeden eigenen Login anzulegen und zu erneuern:

```bash
cargo run -- ensure-tenant-roles --check                    # nur lesen; nicht null, solange ein Tenant geteilt ist
cargo run -- ensure-tenant-roles --adopt --tenant acme      # acme auf einen eigenen Login umstellen
cargo run -- ensure-tenant-roles --rotate-generation --tenant acme
cargo run -- ensure-tenant-roles --rotate                   # nach einem neuen Secret
cargo run -- ensure-tenant-roles --discard-old              # nachdem _PREVIOUS entfernt ist
```

- `--check` ändert nichts. Es gibt eine Zeile pro Tenant aus und endet mit
  einem Wert ungleich null, solange ein Tenant geteilt oder nicht isoliert ist.
- `--adopt` stellt einen Tenant von vor 0.96 oder auf einem geteilten Login
  ohne Ausfallzeit auf einen eigenen Login um: Der neue Login wird angelegt und
  berechtigt, MySQL-Views, -Routinen, -Trigger und -Events werden unter ihm neu
  angelegt, die URL wird umgeschaltet (Compare-and-Set), und nachdem andere
  Pods sie gelesen haben, werden die Objekte und Rechte des alten Logins
  übergeben. Ein Login von vor 0.96 wird gelöscht; ein geteilter behält alles,
  was er anderswo hat. Eine `env://`-Referenz oder eine URL aus einem
  `url_template` wird abgelehnt: Ändere sie dort. Braucht `--tenant`.
- `--rotate-generation` gibt einem Tenant ein neues Passwort. Braucht
  `--tenant`. Auf MySQL 8.0.14+ bleibt das alte Passwort zwei Poll-Intervalle
  gültig; auf PostgreSQL und MariaDB können andere Pods neue Verbindungen bis
  zu einem Poll-Intervall lang nicht aufbauen.
- `--rotate` und `--discard-old` folgen einem neuen Flotten-Secret, unten.

**Das Flotten-Secret rotieren.**

1. Setze den neuen Wert in `RUSTANGO_TENANT_ROLE_SECRET` und den alten in
   `RUSTANGO_TENANT_ROLE_SECRET_PREVIOUS`, auf jedem Prozess. Starte jeden Pod
   neu. Pools melden sich mit dem an, der funktioniert.
2. Führe `ensure-tenant-roles --rotate` aus. Jeder eigene Login bekommt das
   neue Passwort. Auf MySQL 8.0.14+ bleibt das alte erhalten.
3. Entferne `RUSTANGO_TENANT_ROLE_SECRET_PREVIOUS` und starte jeden Pod erneut.
4. Führe `ensure-tenant-roles --discard-old` aus. Es wird abgelehnt, solange
   das vorherige Secret noch gesetzt ist.

**Ein geteilter Login ist deine Entscheidung.** Ein Tenant auf einer URL mit
Login und Passwort, oder auf einem `url_template` mit Benutzer, ist geteilt:
rustango ändert ihn nie und verweigert seinetwegen nie den Start. `--check`
führt ihn als `shared` auf. Stelle ihn mit `--adopt` um, wenn du Isolation
willst.

**MySQL und `log_bin_trust_function_creators`.** Bei eingeschaltetem Binary
Log (Standard in MySQL 8) darf ein Login ohne `SUPER` keine Trigger oder
Funktionen anlegen. `--adopt` wird abgelehnt, wenn es eines neu anlegen muss,
und `--check` meldet es. Führe `SET PERSIST log_bin_trust_function_creators =
ON` aus (oder setze es in der Parameter-Gruppe) und dann `--adopt` erneut.

**Laufprotokolle.** `--adopt` und `--rotate-generation` sind festgehaltene
Läufe. Ein Adopt behält den ursprünglichen SQL-Text jeder neu angelegten View,
Routine, jedes Triggers und Events sowie den Namen des alten Logins, sodass ein
fehlgeschlagener Schritt mit dem Objektinhalt gemeldet wird und ein erneuter
Lauf vom Protokoll aus fortfährt. Diese Inhalte bleiben mit dem Lauf in der
Registry.

## 6. Einen Tenant löschen

Konsole: die Seite des Tenants, **Purge** (Slug eintippen, **drop the
database** ankreuzen). CLI:

```bash
cargo run -- purge-tenant acme --confirm acme --purge-database
```

Mit einer Provisioning-Konsole ist das Löschen ein festgehaltener Lauf, den
du live auf seiner Lauf-Seite verfolgst; die CLI gibt dieselben Schritte aus.
Jede Ablehnung kommt zuerst, in `check`, sodass ein abgelehntes Löschen
nichts ändert:

- Die URL des Tenants nennt die festgehaltene Datenbank oder den Login nicht
  mehr, etwa nach `edit-tenant --database-url` oder
  `migrate-tenant-storage`. Nichts wird gelöscht: Setz die URL zurück, oder
  lösche diese Datenbank von Hand und entferne ihre Zeile in
  `rustango_tenant_databases`;
- die URL eines anderen Tenants nennt dieselbe Datenbank oder lässt sich zum
  Ausschließen nicht lesen (auf MySQL und SQLite wird jede gegen den laufenden
  Server und die Datei geprüft, ein Alias zählt also), oder es ist die der
  Registry;
- ein anderes Löschen oder eine Passwortänderung läuft für den Tenant;
- der Admin besitzt die Datenbank nicht (Postgres: ein anderer Admin hat sie
  angelegt) oder darf den Login nicht löschen (siehe
  [Hinweise zu PostgreSQL](#hinweise-zu-postgresql)); auf MySQL braucht er
  globales `DROP` und `CREATE USER`;
- eine Sitzung, die nicht von den Pools dieses Tenants geöffnet wurde, ist in
  der Datenbank offen (ein Operator, ein Backup).

Dann: `deactivate`, `purge_media`, `drop_database` (vorher werden die eigenen
Sitzungen dieses Tenants auf jedem Pod beendet), `drop_login`, `remove_org`,
`delete_record`. Ein erneuter Versuch nach einem gescheiterten Schritt
überspringt, was schon weg ist. SQLite löscht die Datei des Tenants und ihre
Dateien `-wal`, `-shm` und `-journal`.

Eine Datenbank, die der Operator mitgebracht hat, hat keinen Eintrag. Sie wird
auf jedem Backend über ihre eigene URL gelöscht: Postgres und MySQL löschen die
Datenbank, SQLite löscht die Datei und ihre Nebendateien. Zuerst gelten dieselben
Ablehnungen: die Datenbank der Registry, eine, die die URL eines anderen Mandanten
nennt (geprüft am laufenden Server bzw. an der Datei), und auf Postgres eine fremde
Sitzung. Der Login der URL braucht das Recht, sie zu löschen. Eine
In-Memory-SQLite-Datenbank hat nichts zu löschen.

**Geschwister-Datenbanken.** Mit
[`[tenancy.schema_aliases]`](schema-aliases.md#namen-pro-tenant-tenancyschema_aliases) löscht ein Purge auch die Geschwister, die die Regel dem
Tenant gibt: MySQL `DROP DATABASE IF EXISTS`, Postgres im Schema-Modus
`DROP SCHEMA … CASCADE` (Datenbank-Modus: sie gehen mit der Datenbank). Nur die
Geschwister, die der Tenant in `rustango_tenant_siblings` beansprucht hat, werden
gelöscht, vor der Tenant-Zeile; ein Name, den die Regel ihm gibt und den er noch
nicht beansprucht hat, wird zuerst beansprucht. Ein geteiltes Geschwister wird nie
beansprucht und nie gelöscht. `check` lehnt ab, wenn ein anderer Tenant einen von
ihnen beansprucht hat, wenn ein Claim einen geteilten oder den Registry-Namen
nennt oder wenn die Regel inzwischen einen anderen Namen als den beanspruchten
ergibt; im Schema-Modus bekommt jedes Geschwister-Schema dieselben Prüfungen wie
das eigene Schema des Tenants (Schema eines anderen Tenants, Objekte außerhalb).
Eine mitgebrachte MySQL-Datenbank bleibt bestehen, ihre Geschwister aber werden
über den eigenen Login des Tenants gelöscht. Die Geschwister einer erfassten
MySQL-Datenbank löscht der Admin des Servers. MySQL löscht sie auf einer
Verbindung mit `FOREIGN_KEY_CHECKS = 0`: FKs zwischen der Datenbank des Tenants
und seinen Geschwistern zeigen in beide Richtungen, also käme keine Reihenfolge
durch die Prüfungen. Der Bericht listet sie in `siblings_dropped`. Die Claims verschwinden in der Transaktion, die die
Tenant-Zeile entfernt, ein fehlgeschlagener Purge behält sie also.

`migrate-tenant-storage` weg von einer erfassten Datenbank löscht deren
Eintrag mit dem Umzug. Die alte Datenbank und ihr Login bleiben auf dem Server;
der Befehl nennt beide, damit du sie von Hand löschst, sobald der neue Ort läuft.

## 7. Einen Tenant aus seinem Namen anlegen

Dieser Abschnitt ist zurzeit nur auf Englisch beschrieben:
[Create a tenant from its name](https://github.com/ujeenet/rustango/blob/main/docs/tenant-databases.md#7-create-a-tenant-from-its-name).

## 8. Datenbanknamen: `[tenancy.provision]`

Dieser Abschnitt ist zurzeit nur auf Englisch beschrieben:
[Database names](https://github.com/ujeenet/rustango/blob/main/docs/tenant-databases.md#8-database-names-tenancyprovision).

## 9. App-Setup nach dem Anlegen

Dieser Abschnitt ist zurzeit nur auf Englisch beschrieben:
[App setup after a create](https://github.com/ujeenet/rustango/blob/main/docs/tenant-databases.md#9-app-setup-after-a-create).

## 10. Der Registry-Admin

Dieser Abschnitt ist zurzeit nur auf Englisch beschrieben:
[The registry admin](https://github.com/ujeenet/rustango/blob/main/docs/tenant-databases.md#10-the-registry-admin).

## Der geheime Schlüssel: Backup und Rotation

**Sichere `RUSTANGO_SECRET_KEY` zusammen mit dem Registry-Backup.** Ohne ihn
öffnet sich keine versiegelte Tenant-URL und kein Server-Passwort, und jeder
Tenant auf einem gespeicherten Server ist unerreichbar, bis jede URL neu
eingegeben wurde.

Um den Schlüssel zu wechseln:

1. Setze `RUSTANGO_SECRET_KEY_PREVIOUS` auf den alten Schlüssel und
   `RUSTANGO_SECRET_KEY` auf den neuen, in jedem Prozess, und starte neu. Der
   alte Schlüssel öffnet weiterhin, was er versiegelt hat.
2. `cargo run -- reseal-tenant-secrets` listet, was sich ändern würde.
3. `cargo run -- reseal-tenant-secrets --apply` versiegelt Tenant-URLs,
   Server-Passwörter, Operator-TOTP-Secrets, SSO-Client-Secrets und jede
   `Cast<EncryptedString>`-Spalte der Modelle (Registry und Tenants) neu mit
   dem neuen Schlüssel.
4. Entferne `RUSTANGO_SECRET_KEY_PREVIOUS` und starte neu.

Der Befehl erkennt eine versiegelte Spalte am Feldtyp, den das Model-Derive
sieht: ausgeschrieben `Cast<EncryptedString>` oder
`Option<Cast<EncryptedString>>`. Jede andere Schreibweise, etwa ein Typalias,
lehnt das Derive ab, also wird keine Spalte übersehen. Jedes Model braucht einen
einspaltigen Primärschlüssel; eines ohne wird als Fehler gemeldet. Ein Wert, den
kein Schlüssel öffnet, wird gemeldet und bleibt unverändert.

Werte, die mit einem leeren Schlüssel versiegelt wurden, bevor leere
Schlüssel abgelehnt wurden, öffnen sich weiterhin, wenn
`RUSTANGO_SECRET_KEY_PREVIOUS` gesetzt und leer ist; versiegle sie auf
dieselbe Weise neu.

## Backup und Wiederherstellung

Ein Dump einer Tenant-Datenbank enthält ihren Login nicht: Postgres-Rollen
und MySQL-Benutzer liegen außerhalb jeder einzelnen Datenbank. Um einen
Tenant auf einem anderen Server wiederherzustellen:

- Postgres: Stelle zuerst die Rollen wieder her (`pg_dumpall --roles-only`),
  oder lege den Login des Tenants an, stelle die Datenbank wieder her und führe
  `ensure-tenant-roles --tenant <slug>` aus, das ihm die Rechte gibt und sein
  abgeleitetes Passwort setzt.
- MySQL: Stelle die Datenbank wieder her, dann
  `ensure-tenant-roles --tenant <slug>`.

Stelle die Registry zusammen mit ihren Zeilen in `rustango_tenant_databases`
wieder her und richte den gespeicherten Server mit `edit-db-server` auf den
neuen Host.

## Hinweise zu PostgreSQL

- **Neue Datenbanken kopieren `template1`.** Dessen Encoding, Locale und alle
  Objekte oder Extensions darin erreichen jeden Tenant. Halte `template1` in
  `UTF8`.
- **Extensions.** Der Tenant-Login hat alle Rechte auf seiner Datenbank, ist
  aber kein Superuser. Er kann `CREATE EXTENSION` für *vertrauenswürdige*
  Extensions ausführen (`pgcrypto`, `citext`, `hstore`, `pg_trgm`,
  `uuid-ossp`, `unaccent`, `ltree` und andere als trusted markierte). Eine
  nicht vertrauenswürdige, etwa PostGIS, muss ein Superuser installieren: in
  `template1`, bevor der Tenant angelegt wird, oder danach in der Datenbank
  des Tenants.
- **Den Admin-Login wechseln (PostgreSQL 16+).** Ein `CREATEROLE`-Login darf
  nur Rollen ändern oder löschen, auf die er `ADMIN OPTION` hat, und nur der
  Admin, der einen Tenant-Login angelegt hat, hat sie. Nachdem du einen
  Server auf einen anderen Admin umgestellt hast, werden Rotation und Löschen
  älterer Tenants abgelehnt, mit dem auszuführenden `GRANT … WITH ADMIN
  OPTION`. Ein Löschen braucht außerdem, dass der Admin die Datenbank besitzt
  (oder Superuser ist).
- **Sitzungen beenden.** Tenant-Pools verbinden sich mit
  `application_name=rustango-tenant:<id>`. Ein Löschen beendet diese
  Sitzungen, wofür es einen Superuser, die Mitgliedschaft in der Rolle des
  Tenants oder `pg_signal_backend` braucht; ohne das wird das Löschen
  abgelehnt, solange solche Sitzungen offen sind.

## Hinweise zu MySQL

- Der Tenant-Login ist `'<login>'@'%'`: Er darf sich von jedem Host verbinden,
  den das Netzwerk des Servers zulässt. Begrenze ihn über das Netzwerk oder
  die `bind-address` des Servers; Logins pro Host werden noch nicht angeboten.
- Tenant-Datenbanken sind `utf8mb4` mit der Collation der Registry-Datenbank.
  Tenant-Pools setzen die Verbindungs-Collation auf `utf8mb4_unicode_ci`; ein
  `collation=` in der URL gewinnt.
- **TLS ist bei MySQL 8 Pflicht.** Jeder neue Tenant-Login nutzt
  `caching_sha2_password`, das rustango nur über TLS senden kann. Speichern Sie den
  Server mit `--tls prefer` oder `require`. Bei `--tls disable` warnen
  `add-db-server`, `test-db-server` und die Konsole, und das Anlegen eines Tenants
  scheitert, sobald sich der neue Login anmeldet. MariaDB ist nicht betroffen.
- Doppelte Passwörter brauchen MySQL 8.0.14+; MariaDB rotiert ohne sie.
- Trigger und Funktionen brauchen `log_bin_trust_function_creators = ON`, wenn
  das Binary Log an ist; siehe [5](#5-der-eigene-login-eines-tenants).
- Mit `[tenancy.schema_aliases]` legen Tenant-Migrationen die Geschwister-
  Datenbanken mit dem eigenen Login des Tenants an und migrieren sie, er braucht
  also `SELECT`, `INSERT`, `UPDATE`, `DELETE`, `CREATE`, `DROP`, `ALTER`,
  `INDEX` und `REFERENCES` auf jeder, zum Beispiel
  ``GRANT ALL ON `app\_0123456789ab\_dw`.* TO 'tenant'@'%'``. Vergib den
  genauen Namen: Ein Präfix wie `` `app\_%` `` gäbe diesem Login auch die
  Geschwister aller anderen Tenants. Auf einem gespeicherten Server beansprucht
  und legt `create-tenant` die Geschwister mit dem Admin-Login an und vergibt
  dem neuen Login diese Rechte auf jeden genauen Namen (`_` maskiert, sodass
  `app_a_dw` nie `appxa_dw` abdeckt); ein bereits vorhandenes Geschwister
  wird abgelehnt. Jedes Anlegen lehnt einen Tenant ab, dessen eigener oder
  Geschwister-Name von einem anderen Tenant beansprucht ist, bevor etwas
  angelegt wird. Ein Slug mit Bindestrich, den die Regel trifft, wird
  abgelehnt: Ein Geschwister-Name enthält nur Kleinbuchstaben, Ziffern und `_`.
- Geteilte Geschwister (ein Name ohne Capture), die existieren, bekommen
  für jeden Tenant-Login nur `SELECT`: Sie enthalten nicht verwaltete Modelle, und
  jeder Tenant sieht dieselben Zeilen. Sie werden nie angelegt oder gelöscht.
  Ein Geschwister pro Tenant bekommt `SELECT`, `INSERT`, `UPDATE`, `DELETE`
  und die übrigen Migrationsrechte. Die Rechte gehen nur an das Konto
  `user@'%'` des Logins und laufen bei jedem Tenant-Lauf erneut, auf den Namen,
  die der Tenant beansprucht hat.

## Die Regel ändern

Das Ändern von `[tenancy.schema_aliases]` für bestehende Tenants wird nicht
unterstützt: Der Operator darf es nicht tun. Die Claims in
`rustango_tenant_siblings` halten die Namen fest, die jeder Tenant bekam, und
ein Lauf, dessen Namen davon abweichen, wird abgelehnt, bevor er etwas anlegt
oder vergibt; der Fehler nennt den beanspruchten und den neuen Namen. Stell die
Regel wieder her. Es gibt keinen Befehl, neue Namen zu akzeptieren. Ein neuer
Map-Eintrag für einen neuen logischen Namen ist in Ordnung: Ein Name ohne Claim
ist neu. Ein Purge lehnt denselben Unterschied ab. Die Ablehnung ist `SchemaAliasError::RuleChanged`.

## Namen aus gespeicherten Daten

Eine App liest manchmal einen Datenbank- oder Schemanamen aus gespeicherten
Daten, etwa aus einer Einstellung "Quellschema". Gib ihn durch
`rustango::sql::tenant_schema_strict(name, &pool)`, bevor er in SQL landet:

- Ein Schlüssel aus `[tenancy.schema_aliases.map]` ergibt den physischen
  Namen des Tenants.
- Eine der eigenen Datenbanken des Tenants (seine eigene oder eine
  Geschwisterdatenbank pro Tenant) kommt unverändert zurück.
- Alles andere wird mit `SchemaAliasError::NotOwn` abgelehnt, egal was
  `no_tenant` sagt: der Name eines anderen Tenants, ein geteilter Name, eine
  Systemdatenbank. Ein Name mit Anführungszeichen, Punkten oder Backticks wird
  als `InvalidName` abgelehnt.
- `rustango::sql::tenant_databases(&pool)` listet die eigenen Datenbanken des
  Tenants auf, seine eigene zuerst. Prüfe einen Namen damit, wenn die Daten
  gespeichert werden.
- Ohne Regel ist der einzige eigene Name des Tenants seine Datenbank
  (Postgres-Schema-Modus: sein Schema), gelesen aus seinem Pool.
- Die Quelle muss einen Tenant nennen: seinen Pool, `TenantConn`, `Tenant`
  oder `TenantScope`. Die Registry oder ein selbst geöffneter Pool wird
  abgelehnt. `tenant_schema_strict_on` und `tenant_databases_on` nehmen eine
  Verbindung.
- SQLite wird abgelehnt (`Unsupported`).

## Lokale Entwicklung mit Docker

Das Standard-Image `postgres` hat kein TLS, speichere es also mit
`--tls disable`. `mysql:8` liefert TLS mit einem selbstsignierten Zertifikat:
`--tls require` funktioniert, `verify-ca` braucht dieses Zertifikat. Auf
MySQL nimm `root`: Dem Login `rustango` aus der generierten docker-compose
fehlen die Rechte (siehe [Rechte](#rechte)).

```bash
docker run -d --name pg -e POSTGRES_PASSWORD=pw -p 5432:5432 postgres:16
cargo run -- add-db-server local --host 127.0.0.1 --port 5432 --user postgres --tls disable

docker run -d --name my -e MYSQL_ROOT_PASSWORD=pw -p 3306:3306 mysql:8
cargo run -- add-db-server local --host 127.0.0.1 --port 3306 --user root --tls require
```

Nutze `--tls disable` nie für einen Server, den du über ein Netzwerk
erreichst, das du nicht kontrollierst: Der Admin-Login kann jede Datenbank
darauf löschen.
