# Häufige Aufgaben

Kurze Antworten auf „Wie mache ich …?". Jede Antwort ist eine Zeile und verlinkt
die Seite mit dem Code. Die Seiten gehen von der App aus
[Erste Schritte](getting-started.md) aus.

## Inhaltsverzeichnis

- [Aufgaben](#aufgaben)
- [Mehr Rezepte: das Kochbuch](#mehr-rezepte-das-kochbuch)

## Aufgaben

| Aufgabe | Antwort | Lesen |
|---|---|---|
| Einen Benutzer registrieren | Prüfe das Passwort mit `passwords::strength_score`, hashe es mit `passwords::hash` und speichere den Hash in der Benutzerzeile. | [Erste Schritte, Schritt 14](getting-started.md#schritt-14-registrierung-login-und-jwt-authentifizierung) · [Hashen bei der Registrierung](auth-passwords.md#hashen-bei-der-registrierung) |
| Anmelden | Prüfe das Passwort mit `passwords::verify` und starte dann eine Session oder gib ein JWT aus. | [Erste Schritte, Schritt 14](getting-started.md#schritt-14-registrierung-login-und-jwt-authentifizierung) · [Prüfen bei der Anmeldung](auth-passwords.md#prüfen-bei-der-anmeldung) · [Sessions](auth-sessions.md) |
| Ein Passwort zurücksetzen | `PasswordReset::issue` erzeugt einen signierten Link für die E-Mail. `confirm_password_reset_single_use_into` prüft ihn einmalig und speichert den neuen Hash in Ihrer Benutzertabelle. | [Passwort-Zurücksetzung](auth-flows.md#passwort-zurücksetzung) · [Vollständiges Beispiel](auth-flows.md#vollständiges-beispiel-eine-datenbank) |
| Eine E-Mail-Adresse verifizieren | `EmailVerification::issue` erzeugt einen signierten Link. Beim Klick liefert `verify_single_use` die Benutzer-ID und die Adresse zurück; die Spalte „verifiziert" setzen Sie selbst. | [E-Mail-Verifizierung](auth-flows.md#e-mail-verifizierung) · [Vollständiges Beispiel](auth-flows.md#vollständiges-beispiel-eine-datenbank) |
| Mit einem Einmalcode anmelden | Den 6-stelligen Code aus einer Authenticator-App prüfen Sie mit `totp::verify`. Für einen Ein-Klick-Link per E-Mail nutzen Sie `MagicLink` und `verify_single_use`. | [Zwei-Faktor-Authentifizierung (TOTP)](security.md#zwei-faktor-authentifizierung-hinzufügen-totp) · [Magic-Link-Anmeldung](auth-flows.md#magic-link-anmeldung) |
| Vom Browser zu S3 hochladen | `MediaManager::begin_upload` liefert ein vorsigniertes PUT. Der Browser sendet die Datei direkt an den Bucket, mit allen Headern aus `ticket.headers`; die CORS-Regel des Buckets muss sie erlauben. | [Die Mediathek](files.md#die-mediathek) · [S3-kompatibler Speicher](files.md#produktion-s3-kompatibler-speicher) |
| Eine Datei hochladen | `save_uploads` prüft die Datei und schreibt sie in ein `Storage`; du speicherst den zurückgegebenen Key in einem Model. | [Ein Avatar-Upload von Anfang bis Ende](files.md#ein-avatar-upload-von-anfang-bis-ende) |
| Eine E-Mail senden | Baue eine `Email`, wähle einen Mailer und rufe `email.send(&mailer)` auf. | [E-Mails senden](email.md#schritt-1--eine-e-mail-bauen) |
| Einen Hintergrundjob ausführen | Implementiere `Job`, registriere ihn an einer Queue, starte die Queue und rufe `dispatch` aus einem Handler auf. | [Hintergrundjobs](jobs.md#schritt-1--einen-job-definieren) |
| Eine View testen | Pack deinen Router in einen `TestClient` und sende Requests im Prozess, ohne Server. | [Testen](testing.md#schritt-1--steuere-deine-app-mit-testclient-an) |
| Die App schneller machen | Lass mimalloc an, passe den Pool an die Datenbank an und miss vorher und nachher mit `oha`. | [Rustango auf axum schnell machen](speed-tuning.md) · [Datenbank-Tuning](database-tuning.md) |
| Das ORM aus actix-web nutzen | Schalte die Standard-Features ab, ruf `configure_pools` vor `Pool::connect` auf und teile einen `Pool` über `web::Data`. | [Rustango mit actix-web](actix-web.md) |
| Deployen | Setze `RUSTANGO_ENV=prod`, führe `dbmigrate apply` und `check --deploy` aus und baue dann mit `cargo build --release`. | [Erste Schritte, Schritt 18](getting-started.md#schritt-18-in-die-produktion-deployen) · [Vor dem Deploy auditieren](security.md#vor-dem-deploy-auditieren) · [Auf Kubernetes deployen](deploying-kubernetes.md) |

## Mehr Rezepte: das Kochbuch

Das [Kochbuch](https://github.com/ujeenet/rustango/blob/main/crates/rustango/examples/cookbook_blog/COOKBOOK.md)
(auf Englisch) ist eine lauffähige Blog-App mit Rezepten für Models, das ORM,
Migrationen, den Admin, REST-APIs, Multi-Tenancy und mehr. Die Rezepte sind durch
Tests abgesichert. Für Multi-Tenancy selbst beginne mit
[Multi-Tenancy](tenancy.md).
