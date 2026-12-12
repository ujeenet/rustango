# Roadmap und Funktionsstatus

Diese Seite sagt, wohin Rustango sich entwickelt und wie vollständig jede Funktion heute ist. Die Statustabelle ist gegen den Code und die Anleitungen dieses Releases geprüft; widersprechen sich eine Zeile und der Code, gilt der Code, und die Zeile ist ein Fehler, den du melden kannst.

## Roadmap

Das Ziel: die Arbeit abschließen, die vor 1.0 nötig ist, und sie vor Ende 2026 stabilisieren, dann 1.0.0 mit dem Versprechen der [Stabilitätsseite](stability.md) veröffentlichen. Das sind Ziele, keine Garantien: Ein Release kann sich verschieben, schrumpfen oder geteilt werden, wenn eine Korrektur mehr Zeit braucht.

| Release | Ziel |
|---|---|
| 0.95.0 | Das letzte Release, das die API brechen darf. [UPGRADING.md](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md) listet jeden Bruch mit seiner Lösung. |
| 0.96.0 | Zuverlässigkeit von Migrationen und Jobs sowie Datenbank-Logins für Mandanten. |
| 0.97.0 | ORM-Auswertungen (Ausdrucks-Aggregate, Gruppierung nach Datum, Join-Projektionen), die Jobs-API und ein einheitliches Fehlerformat. |
| 0.98.0 | Dokumentation, Entwicklererfahrung und CI-Qualität. |
| 1.0.0 | axum 0.9 und das Einfrieren der API. |
| 1.1 | Berechtigungsquellen und gemeinsames Single Sign-on. |

Bis 1.0.0 kann eine 0.x-Minor-Version etwas brechen; pinne also eine Version, die du getestet hast.

## Funktionsstatus

Statuswerte:

- **done**: funktioniert auf den in der Notiz genannten Backends und ist in einer Anleitung beschrieben.
- **partial**: funktioniert, mit einer Lücke oder Grenze, die in der Notiz steht.
- **planned**: noch nicht gebaut; die Notiz sagt, wo es geplant ist.
- **not planned**: vorerst nicht geplant.

| Bereich | Funktion | Status | Notiz |
|---|---|---|---|
| ORM | Modelle, Relationen, Filter, Transaktionen, Soft Delete | done | PostgreSQL, MySQL 8 und SQLite aus einem Modell. Siehe die [ORM-Anleitung](orm.md). |
| ORM | Aggregate, Fensterfunktionen, SQL-Funktionen | done | Trigonometrische Funktionen fehlen; nutze den Raw-SQL-Ausweg. |
| ORM | Ausdrucks-Aggregate, Gruppierung nach Datum, Join-Projektionen | planned | 0.97.0. |
| ORM | JSON-Spalten | partial | `json_contains` geht auf PostgreSQL und MySQL, nicht auf SQLite. Ein Pfad-Extrakt ist auf jedem Backend Text, numerische Vergleiche laufen also über einen Cast. |
| Migrationen | Engine v2 (`dbmigrate`) | done | Empfohlen. PostgreSQL, SQLite und MySQL 8.0.16+. Siehe [Migrationen v2](migrations-v2.md). |
| Migrationen | Engine v1 (`makemigrations`, `migrate`) | done | Eingefroren: für MariaDB und noch nicht umgestellte Projekte; `dbmigrate adopt` stellt ein Projekt auf v2 um. |
| Migrationen | Arbeit an der Zuverlässigkeit | planned | 0.96.0. |
| Mandantenfähigkeit | Schema-Modus | done | Nur PostgreSQL; eine Login-Rolle pro Mandant. Siehe [Mandantenfähigkeit](tenancy.md). |
| Mandantenfähigkeit | Datenbank-Modus | done | PostgreSQL, MySQL und SQLite; Datenbanken und Logins auf einem gespeicherten Server (siehe [Mandanten-Datenbanken](tenant-databases.md)). |
| Mandantenfähigkeit | Schema-Aliase | done | Ein Modell kann in einem anderen Schema oder einer anderen Datenbank liegen; die Regel für bestehende Mandanten zu ändern wird nicht unterstützt. |
| Mandantenfähigkeit | Datenbank-Logins für Mandanten | partial | Logins gibt es heute; mehr Arbeit in 0.96.0. |
| REST | ViewSets, Serializer, Paginierung, Filter | done | Siehe [ViewSets](viewsets.md) und [Serializer](serializers.md). |
| REST | Ein Fehlerformat für die ganze API | partial | Geplant in 0.97.0. |
| REST | GraphQL | planned | 1.x oder später. |
| OpenAPI | Aus ViewSets erzeugte Spezifikation | done | Hinter dem Feature `openapi`. Siehe [OpenAPI](openapi.md). |
| Auth | Sessions, Passwörter, Login-Drosselung | done | Siehe [Sessions](auth-sessions.md) und [Passwörter](auth-passwords.md). |
| Auth | JWT: HS256 sowie RS256/ES256 mit JWKS | done | Die Public-Key-Formen sind optional (`jwt-asym`, `jwt-jwks`). Siehe [JWT](auth-jwt.md). |
| Auth | API-Schlüssel und HMAC | done | Siehe [API-Schlüssel](auth-api-keys.md) und [HMAC](auth-hmac.md). |
| Auth | Passkeys (WebAuthn) und TOTP | done | Hinter den Features `passkey` und `totp`. Siehe [Sicherheit](security.md). |
| Auth | SSO mit OIDC und eingebauten Anbietern | done | Siehe [SSO](sso.md). |
| Auth | Berechtigungsquellen, gemeinsames SSO | planned | 1.1. |
| Admin | Auto-Admin, Audit-Log, Berechtigungen | done | Betreiber einer mandantenfähigen App erhalten eine [Betreiberkonsole](operator-console.md). |
| Jobs | Queue (Speicher oder Datenbank) und Scheduler | done | Die Datenbank-Queue läuft auf PostgreSQL, MySQL 8 und SQLite. Siehe [Jobs](jobs.md). |
| Jobs | Änderungen an der Jobs-API | planned | 0.97.0. |
| Caching | Backends für Speicher, Redis und Datenbank | done | Redis liegt hinter `cache-redis`. Siehe [Caching](caching.md). |
| Storage | Lokale Platte, S3-kompatibel, Azure Blob | done | Siehe [Dateien](files.md). |
| E-Mail | Backends für Konsole, SMTP und Speicher | done | SMTP liegt hinter `email-smtp`. Siehe [E-Mail](email.md). |
| Webhooks | Signaturprüfung und Zustellung per Queue | done | Hinter `webhook` und `webhook-delivery`. |
| Rate Limiting | Pro IP, Benutzer, API-Schlüssel oder Header | done | Ein prozessübergreifendes Limit braucht den Redis-Cache. Siehe [Middleware](middleware.md). |
| i18n | Kataloge, Plurale, Locale-Auflösung | done | Siehe [i18n](i18n.md). |
| Templates | Serverseitig gerenderte Views | done | Tera-Templates. Siehe [HTML-Views](html-views.md). |
| Echtzeit | WebSockets und SSE | done | Siehe [WebSockets und SSE](websockets.md). |
| KI-Agenten | Eingebauter MCP-Server | done | Hinter dem Feature `mcp`. Siehe [MCP](mcp.md). |
| Testen | Test-Client, Factories, Datenbank-Helfer | done | Test-Client hinter `admin` oder `test-client`. Siehe [Testen](testing.md). |
| Deployment | Kubernetes-Hinweise | done | [Deployment auf Kubernetes](deploying-kubernetes.md): Job oder Migration beim Start, Probes, Exit-Codes, PgBouncer und Rollouts über viele Tenants, mit echten Replikas auf allen drei Backends getestet. Kein Helm-Chart. |
| Datenbanken | PostgreSQL | done | Das Standard-Backend. |
| Datenbanken | MySQL 8 | done | Engine v2 braucht 8.0.16 oder neuer. |
| Datenbanken | SQLite | done | 3.35 oder neuer, mitgeliefert. |
| Datenbanken | MariaDB | partial | Läuft über den MySQL-Treiber nur mit Migrations-Engine v1; Engine v2 lehnt sie ab. |
| Datenbanken | MongoDB | planned | Niedrige Priorität. |
| Modelle | Zur Laufzeit definierte Modelle | not planned | Modelle sind Rust-Typen, die zur Compile-Zeit geprüft werden. |

## Mitwirken

Issues und Feedback sind im [GitHub-Repository](https://github.com/ujeenet/rustango/issues) willkommen. Eine fehlende Funktion, eine falsche Zeile in der Tabelle oben oder eine Anleitung, die nicht zum Code passt, sind alle eine Meldung wert.
