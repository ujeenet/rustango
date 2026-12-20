# Roadmap und Funktionsstatus

Diese Seite sagt, wohin Rustango sich entwickelt, wie vollständig jede Funktion heute ist und wie es sich mit Django, Laravel und Cot vergleicht. Die Statustabelle ist gegen den Code und die Anleitungen dieses Releases geprüft; widersprechen sich eine Zeile und der Code, gilt der Code, und die Zeile ist ein Fehler, den du melden kannst.

## Roadmap

Das Ziel: die Arbeit abschließen, die vor 1.0 nötig ist, und sie stabilisieren, dann 1.0.0 mit dem Versprechen der [Stabilitätsseite](stability.md) veröffentlichen. Die Daten sind Ziele, keine Versprechen: Ein Release kann sich verschieben, schrumpfen oder geteilt werden, wenn eine Korrektur mehr Zeit braucht. 1.0.0 wartet außerdem auf axum 0.9, das noch nicht erschienen ist.

| Release | Zieldatum | Ziel |
|---|---|---|
| 0.95.0 | Veröffentlicht am 12. Dezember 2026 | Das letzte Release, das die API brechen darf. [UPGRADING.md](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md) listet jeden Bruch mit seiner Lösung. |
| 0.96.0 | Dezember 2026 (Ziel) | Zuverlässigkeit von Migrationen und Jobs sowie Datenbank-Logins für Mandanten. |
| 0.97.0 | Dezember 2026 (Ziel) | ORM-Auswertungen (Ausdrucks-Aggregate, Gruppierung nach Datum, Join-Projektionen), die Jobs-API und ein einheitliches Fehlerformat. |
| 0.98.0 | Januar 2027 (Ziel) | Geschwindigkeit, Dokumentation, Entwicklererfahrung, CI-Qualität und Koordination zwischen mehreren Servern. |
| 1.0.0 | Nach 0.98.0, sobald axum 0.9 erschienen ist | axum 0.9 und das Einfrieren der API. |
| 1.1.0 | Februar 2027 (Ziel) | Identität und Zugriff: Berechtigungsquellen, gemeinsames Single Sign-on, 2FA-Wiederherstellungscodes, fertige Seiten für Registrierung und Passwort-Reset. |
| 1.2.0 | April 2027 (Ziel) | Observability: OpenTelemetry-Export von Traces, Metriken und Logs, Spans für Abfragen und Jobs, Trace-Kontext bei ausgehenden Aufrufen, Fehlererfassung, Dashboards. |
| 1.3.0 | Juni 2027 (Ziel) | Jobs und Scheduling: Cron-Ausdrücke, Ketten und Batches, eine Redis-Queue, ein Queue-Dashboard. |
| 1.4.0 | August 2027 (Ziel) | ORM und Daten: zusammengesetzte Primärschlüssel, Volltextsuche auf MySQL und SQLite, Datenmigrationen in Rust. |
| 1.5.0 | Oktober 2027 (Ziel) | APIs: ein OAuth2-Autorisierungsserver und GraphQL. |
| 1.6.0 | Dezember 2027 (Ziel) | Betrieb und Entwicklererfahrung: eine interaktive Shell, Browsertests, ein Helm-Chart, Admin-Dashboards. |
| 1.7.0 | Februar 2028 (Ziel) | Echtzeit und Frontend: Presence- und private Kanäle mit einem JavaScript-Client, Template-Partials, `.po`-Dateien. |
| 2.0.0 | Zweite Hälfte 2028 (Ziel) | Das nächste brechende Release: Standardwerte, die 1.x nicht ändern kann, und die nächsten Hauptversionen von axum und sqlx. |

Nach 1.0.0 fügt jedes 1.x-Release nur hinzu: neues Verhalten ist opt-in, und nichts, was du nutzt, bricht vor 2.0.0.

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
| Mandantenfähigkeit | Schema-Aliase | done | Ein Modell kann in einem anderen Schema oder einer anderen Datenbank liegen; die Regel für bestehende Mandanten zu ändern wird nicht unterstützt (siehe [Schema-Aliase](schema-aliases.md)). |
| Mandantenfähigkeit | Datenbank-Logins für Mandanten | partial | Logins gibt es heute (siehe [Mandanten-Datenbanken](tenant-databases.md)); mehr Arbeit in 0.96.0. |
| REST | ViewSets, Serializer, Paginierung, Filter | done | Siehe [ViewSets](viewsets.md) und [Serializer](serializers.md). |
| REST | Ein Fehlerformat für die ganze API | partial | Geplant in 0.97.0. |
| REST | GraphQL | planned | 1.5.0. |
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
| Webhooks | Signaturprüfung und Zustellung per Queue | done | Hinter `webhook` und `webhook-delivery` (siehe [Sicherheit](security.md#webhooks-aus-webhook_delivery)). |
| Rate Limiting | Pro IP, Benutzer, API-Schlüssel oder Header | done | Ein prozessübergreifendes Limit braucht den Redis-Cache. Siehe [Middleware](middleware.md). |
| i18n | Kataloge, Plurale, Locale-Auflösung | done | Siehe [i18n](i18n.md). |
| Templates | Serverseitig gerenderte Views | done | Tera-Templates. Siehe [HTML-Views](html-views.md). |
| Echtzeit | WebSockets und SSE | done | Siehe [WebSockets und SSE](websockets.md). |
| KI-Agenten | Eingebauter MCP-Server | done | Hinter dem Feature `mcp`. Siehe [MCP](mcp.md). |
| Testen | Test-Client, Factories, Datenbank-Helfer | done | Test-Client hinter `admin` oder `test-client`. Siehe [Testen](testing.md). |
| Deployment | Kubernetes-Hinweise | done | [Deployment auf Kubernetes](deploying-kubernetes.md): Job oder Migration beim Start, Probes, Exit-Codes, PgBouncer und Rollouts über viele Tenants, mit echten Replikas auf allen drei Backends getestet. Helm-Chart: planned (1.6.0). |
| Observability | Request-Spans, Metriken, Request-IDs | partial | Spans tragen OpenTelemetry-Namen und schließen an einen eingehenden `traceparent` an; für den Export brauchst du eine eigene `tracing-opentelemetry`-Schicht. Eingebauter OpenTelemetry-Export, Spans für Abfragen und Jobs und Fehlererfassung: planned (1.2.0). Siehe [Logging](logging.md). |
| Datenbanken | PostgreSQL | done | Das Standard-Backend. |
| Datenbanken | MySQL 8 | done | Engine v2 braucht 8.0.16 oder neuer. |
| Datenbanken | SQLite | done | 3.35 oder neuer, mitgeliefert. |
| Datenbanken | MariaDB | partial | Läuft über den MySQL-Treiber nur mit Migrations-Engine v1; Engine v2 lehnt sie ab. |
| Datenbanken | MongoDB | planned | Niedrige Priorität. |
| Modelle | Zur Laufzeit definierte Modelle | not planned | Modelle sind Rust-Typen, die zur Compile-Zeit geprüft werden. |

## Vergleich mit anderen Frameworks

Die drei Tabellen unten vergleichen Rustango mit dem Framework, das du vielleicht stattdessen wählen würdest. Sie wurden im Dezember 2026 gegen Django 6.1 (und das LTS 5.2), Laravel 13.x und Cot 0.8.0 geprüft. Die Spalte des anderen Frameworks nennt seinen Kern oder das bekannte Paket, das die meisten Projekte nutzen, und sagt, welches. Wo das andere Framework voraus ist, sagt die Zeile das.

Statuswerte für den Vergleich:

- **done**: heute eingebaut.
- **partial**: eingebaut, mit einer Lücke, die in der Notiz steht.
- **planned (version)**: für das genannte Release geplant.
- **not planned**: vorerst nicht geplant; die Notiz sagt, was du stattdessen nutzt.

## Django-Parität

| Funktion | Django hat | Status | Notiz |
|---|---|---|---|
| Performance (gleicher Blog-Benchmark) | Django mit gunicorn: 697 req/s Index ohne Cache, 11 012 mit Cache; 224 MiB unter Last | done | Vorn: Rustango lieferte im selben Lauf (0.60.6) 6 341 / 200 167 req/s bei etwa 7 MiB, nach den Korrekturen aus Runde 2 17 401 req/s ohne Cache. Ein Laptop, leselastige Seiten; siehe [Benchmarks](benchmarks.md). |
| Model relations | ForeignKey, OneToOne, ManyToMany, generische Relationen | done | Dieselben vier, dazu polymorphes Many-to-many. Siehe [Modelle](models.md). |
| Composite primary keys | `CompositePrimaryKey` | planned (1.4.0) | Heute: ein Ersatzschlüssel plus `unique_together`. |
| Queries and expressions | Q, F, Case, Unterabfragen, Union | done | Typisierte Filter; in der strikten Variante kompiliert eine falsche Spalte nicht. Siehe [ORM-Anleitung](orm.md). |
| Aggregates and GROUP BY | `aggregate`, `annotate`, bedingte Aggregate | partial | Aggregate, bedingte Aggregate und HAVING funktionieren. Ausdrucks-Aggregate und Gruppierung nach Datum: planned (0.97.0). |
| Window functions | `Window`-Ausdrücke | done | Auf allen drei Backends. |
| Raw SQL | `raw()`, `connection.cursor()` | done | Ein Raw-SQL-Notausgang mit gebundenen Parametern. |
| Avoiding N+1 queries | `select_related`, `prefetch_related`, Fetch-Modi | done | Dieselben zwei Werkzeuge. Ein Fremdschlüssel wird nie heimlich geladen, also gibt es keine versteckte Lazy-Abfrage. |
| Databases | PostgreSQL, MySQL, MariaDB, SQLite, Oracle | partial | PostgreSQL, MySQL 8 und SQLite aus einem Modell. MariaDB nur mit der älteren Migrations-Engine. Kein Oracle (not planned). |
| Migrations: autodetect, rollback, squash | `makemigrations`, Rückwärts-Migrationen, `squashmigrations` | done | Vergleicht die Modelle, wie Django. Ein Rollback wird geplant und seine Daten werden geprüft, bevor er läuft. Siehe [Rollback](migrations-v2-rollback.md). |
| Zero-downtime migrations | Nicht im Kern (Drittpakete) | done | Voraus: Expand/Contract-Aufteilung, Datenschritte in Batches, die nach einem Absturz weiterlaufen, Mandanten-Flotten. Siehe [Migrationen v2](migrations-v2.md). |
| Admin | `django.contrib.admin` | done | Aus jedem Modell gebaut: Inlines, Aktionen, Filter, Suche, Autovervollständigung, Audit-Log, Anmeldung mit TOTP und SSO. Weniger Themes und Add-ons als Djangos Admin. |
| Forms and generic views | Form, ModelForm, Formsets, klassenbasierte Views | done | Form, ModelForm, Formsets, CSRF und List/Detail/Create/Update/Delete-Views. Siehe [HTML-Views](html-views.md). |
| Sessions and users | `django.contrib.auth`, Sessions | done | Dazu eine Geräteliste mit Widerruf, Login-Drosselung und Kontosperre. |
| Permissions | Modellrechte und Gruppen; Objektrechte über django-guardian | done | Rollen, Modellrechte und Objektrechte eingebaut. Die Rollentabellen kommen mit dem Feature `tenancy`. |
| Password reset | Fertige Views und Templates | partial | Signierte Tokens für Passwort-Reset, E-Mail-Bestätigung und Magic Link. Routen und Templates schreibst du selbst. Siehe [Auth-Abläufe](auth-flows.md). |
| Social login and SSO | django-allauth | done | OIDC- und OAuth2-Anbieter (Google, GitHub, Microsoft, Apple, GitLab, Discord, Facebook). Siehe [SSO](sso.md). |
| Two-factor auth | django-allauth MFA, django-otp | partial | TOTP und Passkeys. Noch keine Wiederherstellungscodes (planned, 1.1.0). |
| API tokens | DRF-Tokens, SimpleJWT | done | API-Schlüssel, JWT (HS256, RS256, ES256 mit JWKS) und HMAC. |
| REST framework | Django REST framework | done | ViewSets, Serializer, Filter, Paginierung, Drosselung, Versionierung, JSON:API. Keine durchklickbare HTML-API; Swagger UI deckt das Erkunden ab. |
| OpenAPI | drf-spectacular | done | Aus ViewSets erzeugt. Siehe [OpenAPI](openapi.md). |
| GraphQL | Graphene, Strawberry | planned (1.5.0) | Bis dahin async-graphql mit axum nutzen. |
| Multi-tenancy | django-tenants (PostgreSQL-Schemas) | done | Voraus: Schema pro Mandant auf PostgreSQL oder Datenbank pro Mandant auf allen drei Backends, mit einer Operator-Konsole. Siehe [Mandantenfähigkeit](tenancy.md). |
| Background jobs and scheduling | Tasks-Framework; Celery und Celery beat für Worker und Cron | partial | Speicher- und Datenbank-Queues mit Wiederholungen, Verzögerung, eindeutigen Jobs und einem Dead-Letter-Handler, dazu ein Scheduler mit festen Intervallen. Keine Ketten oder Gruppen, keine Cron-Ausdrücke (planned, 1.3.0), kein Monitor wie Flower. |
| Caching | Pro View, Fragment, Low-Level; Redis, Memcached, Datenbank, Datei | done | Speicher, Redis und Datenbank; Seiten- und Fragment-Cache. Kein Memcached. |
| Storage | `FileSystemStorage`, django-storages | done | Lokale Platte, S3-kompatibel und Azure Blob, dazu eine Medienbibliothek. |
| Email | SMTP-, Konsolen-, Datei- und In-Memory-Backends | done | Dieselben vier. Siehe [E-Mail](email.md). |
| i18n | gettext-`.po`-Dateien, `makemessages`, Zeitzonen | done | JSON-Kataloge mit Pluralformen, zur Laufzeit änderbare Überschreibungen, Zeitzonen. Keine `.po`-Dateien. |
| Templates | Django-Templates, Jinja2, Template-Partials | done | Tera. Kein Helfer, der nur einen Block eines Templates rendert. |
| Signals and events | Signals | done | Modell-Signals und ein typisierter Event-Bus. |
| Testing | TestCase, Test-Client, Fixtures, Selenium-Live-Server | partial | Test-Client, Rollback pro Test, Factories, eine Suite auf drei Backends. Kein Browser-Treiber. Browsertests: planned (1.6.0). |
| CLI | `manage.py`, `shell` | done | Manage-Befehle, `make:*`-Generatoren, `check --deploy`. Keine interaktive Shell. Siehe [manage](manage.md). Interaktive Shell: planned (1.6.0). |
| Real time | Channels (Paket) | partial | WebSockets und SSE eingebaut. Der Bus über Prozesse hinweg ist nur PostgreSQL; keine Presence. |
| Compile-time checks | Fehler zeigen sich zur Laufzeit | done | Voraus: Modelle, Abfragen und Feldnamen prüft der Compiler. |
| Ecosystem | Tausende Pakete, rund 20 Jahre Einsatz | partial | Viel kleiner. Jedes axum- oder tower-Crate funktioniert, aber es gibt wenige Pakete speziell für dieses Framework. |

## Laravel-Parität

| Funktion | Laravel hat | Status | Notiz |
|---|---|---|---|
| Performance (gleicher Blog-Benchmark) | Octane: 1 098 req/s Index ohne Cache, 5 884 mit Cache, 241 MiB; php-fpm: 518 / 3 326, 89 MiB | done | Vorn: Rustango lieferte im selben Lauf (0.60.6) 6 341 / 200 167 req/s bei etwa 7 MiB, nach Runde 2 17 401 req/s ohne Cache. Siehe [Benchmarks](benchmarks.md). |
| Model relations | Eloquent: One-to-one, One-to-many, Many-to-many, polymorph | done | Fremdschlüssel, One-to-one, Many-to-many, polymorphes Many-to-many und generische Relationen. |
| Query builder | Fluent Builder, Unterabfragen, Unions, Raw-Ausdrücke | done | Typisiert und in der strikten Variante zur Compile-Zeit geprüft. |
| Window functions | Nur Raw-Ausdrücke | done | Voraus: eine typisierte API auf allen drei Backends. |
| Casts, scopes, soft delete | Casts, Accessors, lokale und globale Scopes, `SoftDeletes` | done | Casts, Abfrage-Kürzel, globale Scopes und Soft Delete (standardmäßig aus Abfragen ausgeblendet). |
| Eager loading | `with()`, `preventLazyLoading` | done | `select_related` und Prefetch. Fremdschlüssel laden nie lazy. |
| Full-text search | `whereFullText` (MySQL, PostgreSQL), Scout | partial | Nur PostgreSQL. MySQL und SQLite: planned (1.4.0). |
| Migrations | Handgeschriebenes up/down, Rollback, `schema:dump`; kein Werkzeug für Zero-Downtime im Kern | done | Voraus: aus den Modellen erzeugt, Rollback vor dem Lauf geprüft, Squash, Expand/Contract-Aufteilung und fortsetzbare Datenschritte in Batches. |
| Admin panel | Nova (kostenpflichtig), Filament (Drittanbieter) | done | Eingebaut und aus den Modellen erzeugt. Keine Dashboard-Widgets oder Diagramme. |
| Validation | Validierungsregeln, Form Requests | done | Feld-Validatoren, Formulare und Validierung im Serializer. |
| Auth scaffolding | Starter Kits und Fortify: Seiten für Login, Registrierung, Reset und Bestätigung | partial | Sessions, Login-Drosselung und signierte Tokens für Reset, Bestätigung und Magic Link. Login-Seiten gibt es für Admin und Mandanten-Konsolen; Registrierungs- und Reset-Seiten schreibst du selbst. |
| Gates and policies | Gates, Policies | done | Rollenrechte und Objektrechte, gleich angewendet in Admin, ViewSets und HTML-Views. |
| Two-factor auth | Fortify: TOTP und Wiederherstellungscodes | partial | TOTP und Passkeys. Noch keine Wiederherstellungscodes (planned, 1.1.0). |
| Social login | Socialite | done | OIDC- und OAuth2-Anbieter eingebaut. |
| API tokens and SPA auth | Sanctum | done | API-Schlüssel, JWT, HMAC und Session-Cookies. |
| OAuth2 server | Passport | planned (1.5.0) | Heute nur die Client-Seite. |
| API resources | Eloquent API Resources, JSON:API Resources | done | Serializer und JSON:API. Siehe [Serializer](serializers.md). |
| OpenAPI | Pakete wie Scramble | done | Aus ViewSets erzeugt. |
| Multi-tenancy | Pakete; Teams in den Starter Kits | done | Voraus: Schema oder Datenbank pro Mandant, eingebaut. |
| Queues and dashboard | Treiber für Redis, SQS, Datenbank und Beanstalkd; Ketten und Batches; Horizon | partial | Speicher- und Datenbank-Queues. Kein Redis- oder SQS-Treiber, keine Ketten oder Batches, kein Dashboard (planned, 1.3.0). Änderungen an der Jobs-API: planned (0.97.0). |
| Task scheduling | Scheduler mit Cron-Ausdrücken und `onOneServer` | partial | Feste Intervalle und ein Helfer für verteilte Sperren. Keine Cron-Ausdrücke (planned, 1.3.0). |
| Cache | Datei, Redis, Memcached, Datenbank, DynamoDB; atomare Sperren | done | Speicher, Redis und Datenbank; verteilte Sperren; Feature-Flags wie Pennant. |
| Storage | Lokal, S3, FTP, SFTP | done | Lokale Platte, S3-kompatibel und Azure Blob. Kein FTP oder SFTP. |
| Mail and notifications | Mailables; Kanäle für Mail, Datenbank, Broadcast, Slack und SMS | partial | Kanäle für Mail, Datenbank und Slack. Kein SMS- oder Broadcast-Kanal. |
| Broadcasting | Reverb, Echo, private und Presence-Kanäle | partial | WebSockets, SSE und Events pro Benutzer. Keine Presence, kein Protokoll für private Kanäle, kein JavaScript-Client. |
| Events and observers | Events, Listener, Modell-Observer | done | Ein typisierter Event-Bus und Modell-Signals. |
| Front end | Blade, Livewire, Inertia-Starter-Kits | partial | Serverseitig gerenderte Tera-Views. Keine Schicht im Stil von Livewire oder Inertia. |
| Testing | Pest, HTTP-Tests, Fakes, Dusk-Browsertests | partial | Test-Client, ein In-Memory-Mailer, Factories, eine Suite auf drei Backends. Keine Browsertests. Browsertests: planned (1.6.0). |
| CLI | Artisan, `make:*`, Tinker | done | Manage-Befehle und `make:*`-Generatoren. Keine REPL wie Tinker. Interaktive Shell: planned (1.6.0). |
| Monitoring | Telescope, Pulse, Nightwatch | partial | Ein Debug-Panel für die Entwicklung, Prometheus-Metriken und Request-IDs. Kein Dashboard für die Produktion. OpenTelemetry-Export und eine Monitoring-Seite für die Produktion: planned (1.2.0). |
| AI tooling | AI SDK, Boost (MCP) | partial | Ein eingebauter MCP-Server, der Mandanten kennt. Kein LLM-SDK (not planned: nutze ein Rust-Crate). |
| Deployment | Forge, Vapor, Cloud, Octane | partial | Eine Binärdatei und ein erzeugtes Dockerfile. Kein Hosting-Produkt (not planned). |
| Ecosystem | Großes Angebot an offiziellen und Community-Paketen | partial | Viel kleiner. |

## Cot-Parität

Cot ist das Rust-Framework mit der ähnlichsten Form: ebenfalls mit Batterien, mit ORM, Migrationen und Admin. Beide sind jung, 0.x und haben kleine Communities.

| Funktion | Cot hat | Status | Notiz |
|---|---|---|---|
| Performance (gleicher Blog-Benchmark) | 2 018 req/s Index ohne Cache, 9 282 Detail, 190 245 mit Cache; 22,6 MiB | done | Vorn: Rustango (actix) lieferte in derselben Runde 17 401 / 27 292 / 231 975 req/s bei 6,3 MiB. Cot brauchte mehr Abfragen pro Seite und einen Pool mit 10 Verbindungen (nicht einstellbar). Siehe [Benchmarks](benchmarks.md). |
| Databases | SQLite, PostgreSQL, MySQL | done | Dieselben drei. MariaDB läuft nur mit der älteren Migrations-Engine. |
| Model relations | `ForeignKey` mit `on_delete` und `on_update` | done | Fremdschlüssel, One-to-one, Many-to-many und generische Relationen. |
| Queries | Filter, Sortierung, Mustersuche, Ausdrücke | done | Dazu Aggregate, Window-Funktionen, Unterabfragen, CASE und Unions. |
| Raw SQL | Ein Raw-SELECT-Notausgang | done | Beide haben einen. |
| Transactions | Transaktionen | done | Beide haben sie. Siehe [Transaktionen](transactions.md). |
| Bulk writes and upsert | Bulk Insert, Insert-or-Update | done | Bulk Insert, Update und Delete, dazu Upsert. |
| Migrations: autodetect | Als Rust-Quelldateien erzeugt | done | Beide erzeugen Migrationen aus den Modellen. |
| Migrations: rollback | Rollback mit Probelauf | done | Ein Rollback wird geplant und seine Daten werden geprüft, bevor er läuft. |
| Migrations: squash and zero downtime | Eigene Operationen | done | Voraus: Squash, Expand/Contract-Aufteilung, fortsetzbare Datenschritte, Mandanten-Flotten. |
| Admin | Eingebaut; jedes Modell braucht die Derives `AdminModel` und `Form` und eine Registrierung | done | Voraus: Jedes Modell ist ohne extra Code im Admin; Inlines, Massenaktionen, Audit-Log. |
| Forms | `#[derive(Form)]`, CSRF | done | Beide. |
| Templates | Askama, zur Compile-Zeit geprüft | done | Tera, zur Laufzeit geladen. Hier ist Cot voraus: Ein Tippfehler im Template ist in Cot ein Compile-Fehler. |
| Sessions and login | Sessions (Speicher, Datenbank, Datei, Redis), Datenbank-Benutzer | done | Sessions in Speicher oder Redis, Benutzer, Login-Drosselung. |
| Permissions | Nicht in der Anleitung | done | Voraus: Rollen, Modell- und Objektrechte. |
| 2FA, SSO, JWT, API keys | Nicht in der Anleitung | done | Voraus: TOTP, Passkeys, OIDC, JWT, API-Schlüssel, HMAC. |
| REST layer | JSON-Antworten | done | Voraus: ViewSets, Serializer, Filter, Paginierung. |
| OpenAPI | Erzeugt (aide), mit Swagger UI | done | Beide, mit Swagger UI. |
| Cache | Speicher, Redis | done | Speicher, Redis und Datenbank. |
| Email | Konsole, SMTP | done | Konsole, SMTP, In-Memory und Datei. |
| Static files | Eingebaut | done | Beide. Hier mit gehashten Namen und SRI. |
| Multi-tenancy | Keine | done | Voraus. |
| Jobs and scheduling | Keine | done | Voraus: Queues und ein Scheduler. |
| i18n | Keine | done | Voraus. |
| Real time | Keine | done | Voraus: WebSockets und SSE. |
| Testing | Test-Client, Request-Builder, Testdatenbank, Fake-Daten | done | Test-Client, Factories, Rollback pro Test, eine Suite auf drei Backends. |
| CLI | `cot new`, Migrationsbefehle, Projektbefehle | done | `cargo rustango new`, Manage-Befehle, `make:*`-Generatoren. |
| Routing | Eigener Router auf hyper, URL-Umkehrung | done | axum-Routing mit benannten URLs und `reverse`. Siehe [URLs](urls.md). |
| Speed and memory | Siehe den Benchmark | done | Nebeneinander gemessen auf der [Benchmark-Seite](benchmarks.md). |

## Mitwirken

Issues und Feedback sind im [GitHub-Repository](https://github.com/ujeenet/rustango/issues) willkommen. Eine fehlende Funktion, eine falsche Zeile in der Tabelle oben oder eine Anleitung, die nicht zum Code passt, sind alle eine Meldung wert.
