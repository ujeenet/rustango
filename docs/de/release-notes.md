# Versionshinweise

Jede für Nutzer sichtbare Änderung kommt mit einem Changelog-Eintrag. Diese Seite ist der Weg dorthin, denn bis jetzt hatte die Doku-Website keinen — wer hier las, sah versionsbeschriftete Überschriften innerhalb der Anleitungen und sonst nichts, und so kam es, dass eine auf 0.42 festgenagelte Überschrift sich las wie „die Doku hört bei 0.42 auf“.

## Wo die Hinweise leben

| Was | Wo | Am besten für |
|---|---|---|
| Vollständige Historie, jede Version | [`CHANGELOG.md`](https://github.com/ujeenet/rustango/blob/main/CHANGELOG.md) | „wann hat sich das geändert, und was hat sich noch mitbewegt“ |
| Eine Seite pro Version | [GitHub Releases](https://github.com/ujeenet/rustango/releases) | „was steckt in der Version, auf die ich gerade aktualisiert habe“ |
| Was gerade in der API steht | [docs.rs/rustango](https://docs.rs/rustango) | Signaturen, Doku pro Element |

Das Changelog ist die Quelle; eine Release-Seite ist derselbe Inhalt für eine einzelne Version. Beide gibt es nur auf Englisch.

## Wie du einen Eintrag liest

Einträge sind unter `Added` (Hinzugefügt), `Changed` (Geändert), `Fixed` (Behoben), `Removed` (Entfernt) und `Security` (Sicherheit) gruppiert, die neueste Version zuerst, gemäß [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

Zwei Konventionen, die du kennen solltest:

- **Einträge sagen warum, nicht nur was.** Ein Eintrag, der Verhalten ändert, erklärt, was vorher passiert ist, denn genau das sagt dir, ob es dich betrifft.
- **Ältere Einträge nennen ein Issue.** Die Nummer in Klammern verlinkt die Diskussion, aus der die Änderung hervorging, und dort steht meist mehr Detail, als im Eintrag Platz hat.

## Releases

Neueste zuerst. Jeder Eintrag verlinkt [UPGRADING.md](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md) für die Schritte und die GitHub-Release-Seite für die vollständigen Hinweise.

### 0.95.0 (2026-12-12)

Das letzte Release, das die API vor 1.0.0 bricht. Dank an Aleksandr Pastukhanov, der Migrations-Engine v2 geleitet hat. [Upgrading](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md#0950) · [Release-Seite](https://github.com/ujeenet/rustango/releases/tag/v0.95.0)

- Upgrade-Schritt: Rollen haben ein `managed`-Flag, bei bestehenden Zeilen false. Führe nach `migrate` für jede Rolle, die deine Seeds oder SSO-Rollenzuordnungen nennen, `manage adopt-role <tenant> <name>` aus.
- Engine v2 ist die Standard-Migrations-Engine. Engine v1 ist für 1.x eingefroren: nur Bugfixes, und MariaDB-Projekte bleiben dabei.
- Schema-Aliase: `#[rustango(schema = "...")]` legt ein Modell auf eine Tabelle in einer anderen Datenbank oder einem anderen Schema, pro Tenant über `[tenancy.schema_aliases]` aufgelöst.
- Eine Grant-Regel: Wer kein Superuser ist, vergibt nur Codenamen, die er selbst hat. Grant-Änderungen werden protokolliert, und die Grant-Helfer nehmen einen `Grantor`.
- Sichere Standards: Der Tenant-Admin braucht `auth.access_admin`, die MCP-Router brauchen eine ausdrückliche Auth-Wahl, und die Grant-Tabellen sind `admin_only`.

### 0.90.0 (2026-12-05)

[Upgrading](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md#0900) · [Release-Seite](https://github.com/ujeenet/rustango/releases/tag/v0.90.0)

- sqlx 0.9, Tera 2 und reqwest 0.13. Die minimale Rust-Version ist 1.94.
- Der Standard-Feature-Satz ist schlanker. `batteries` behält den vollen alten Satz.
- Tenancy-Code ist über einen versiegelten `TenantDb`-Trait generisch (Postgres, MySQL, SQLite).
- `ExecError::is_not_found()` und `ExecError::db_code()` ersetzen das Matchen auf Treiberfehler.
- `manage check --templates` meldet Template-Syntaxfehler mit Datei und Zeile, ohne Datenbank.

### 0.80.0 (2026-12-04)

[Upgrading](https://github.com/ujeenet/rustango/blob/main/history/UPGRADING.md#0800) · [Release-Seite](https://github.com/ujeenet/rustango/releases/tag/v0.80.0)

- Root-Module wurden in Gruppen verschoben (`testkit`, `text`, `crypto`, `middleware`, `http`, `templates`, `api`, `orm`, `auth`). Die alten Pfade sind veraltet.
- Alle veralteten Elemente früherer Releases sind entfernt.
- Öffentliche Enums und reine Ausgabe-Structs sind `#[non_exhaustive]`.
- Die Berechtigungs-API nimmt typisierte IDs, `UserId` und `RoleId`.
- JWT-Sperren landen standardmäßig in einem gemeinsamen Datenbank-Store, sodass ein Logout jedes Replikat erreicht.

## Versionierung

Das Projekt folgt ab 1.0.0 [SemVer](https://semver.org/). Was das verspricht und was nicht, steht auf [Stabilität](stability.md): Patches beheben nur Bugs, Minors fügen Features hinzu und markieren Dinge als veraltet, brechende Änderungen warten auf ein Major.

Vor 1.0.0 (die 0.x-Releases) kann eine Minor-Version noch eine API ändern. 0.95.0 ist das letzte Release, das die API brechen soll, und jeder Bruch in den 0.9x-Releases steht mit seiner Lösung in [UPGRADING.md](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md). Pinne eine Version, die du getestet hast, statt eines Bereichs.

Zwei Versionen wurden zurückgezogen. `0.51.0` und `0.51.1` versprachen einen Migrations-Abgleich, der gegen eine echte Datenbank nie ausgelöst wurde; aktualisiere direkt auf `0.51.2` oder neuer, was beide behebt. Unter [Migrationen](migrations.md) steht, was zu tun ist, wenn du auf einer davon bist.

## Aktualisieren

Hebe den Pin an, lass deine Tests laufen und lies die `Changed`- und `Removed`-Einträge für jede Version, die du übersprungen hast — nicht nur für die, auf der du landest. Die meisten Upgrades sind eine Versionsanhebung und sonst nichts.

Wenn sich ein Modell geändert hat, zeigt dir `cargo run -- dbmigrate make --check` (Engine v1: `makemigrations`), was sich bewegt hat, bevor irgendetwas die Datenbank berührt.
