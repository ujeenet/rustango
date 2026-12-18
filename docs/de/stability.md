# Stabilitätsversprechen

Ab 1.0.0 folgt Rustango der [semantischen Versionierung](https://semver.org). Diese Seite sagt, was das abdeckt und was nicht.

## Was eine Versionsnummer bedeutet

- **Patch** (1.0.x): nur Fehlerbehebungen. Keine neuen öffentlichen Elemente, keine Verhaltensänderungen, auf die du reagieren müsstest.
- **Minor** (1.x.0): neue Funktionen, neue optionale Elemente, Deprecations. Code, der mit 1.0 baut, baut weiter und verhält sich gleich.
- **Major** (x.0.0): Breaking Changes. Jede steht mit ihrer Lösung in [UPGRADING.md](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md).

Ein als deprecated markiertes Element bleibt bis zum nächsten Major-Release. In einem Minor wird es nie entfernt.

## Was abgedeckt ist

- Jedes öffentliche Element, das du über einen dokumentierten Pfad erreichst: Typen, Funktionen, Traits, Makros und ihre Signaturen.
- Derive- und Attribut-Makros: die Attribute, die sie annehmen, und der Code, den sie dich schreiben lassen.
- Beide ORM-Varianten ([ORM-Leitfaden](orm.md#strikte-und-lockere-variante)). Strikt: die typisierten Spaltenkonstanten und ihre `Column`-Methoden (`eq`, `set`, `set_expr`, `f`, `asc`, `desc`, …), `TypedFilter`, `TypedExpr`, `TypedAssignment`, `TypedOrder`, `TypedNullsOrder`, `ModelExpr` und die Traits, die die Builder nehmen (`IntoOrderBy`, `IntoWindowOrder`, `IntoModelExpr`, `ColumnRef`, `ColumnOf`, `RelatedField`, `ForeignKeyOf`, `ForeignKeyValue`). Ein strikter Aufruf, der kompiliert, kompiliert weiter, und eine Spalte des falschen Models scheitert weiter. Locker: die String-Formen (`filter("title__icontains", ..)`, `order_by(&[("id", true)])`, `F("col")`) und der `QueryError`, den sie liefern.
- Feature-Namen. Ein Feature wird in einem Minor nie umbenannt oder entfernt. Sein Inhalt kann wachsen.
- Formate, die du speicherst oder sendest: Session- und Signed-Cookie-Formate, das Passwort-Hash-Format, das Migrationsdatei-Format, die Ledger-Tabellen der Migrationen, und die Hülle versiegelter Job-Payloads `{"$rustango_sealed":1,"kid":"…","ct":"…"}` (Version 1; `kid` benennt den Schlüssel, eine spätere Version bekommt eine neue Nummer, und ein Release, das sie nicht lesen kann, lässt die Zeile für eines, das es kann). Die Hülle bindet die Zeilen-ID nicht: Wer Schreibzugriff auf die Tabelle hat, kann eine versiegelte Zeile wiederholen.
- Das JSON eines ViewSets: die Listen-Hüllen (Seite, Cursor, limit/offset), die `error`-Codes und der HTTP-Status, auf den jeder abbildet. Ein Cursor-Token aus einem älteren 1.x-Release wird weiter angenommen. Eine Antwort kann neue Schlüssel bekommen.
- Die Fehlerformate der Framework-Antworten ([API-Konventionen](api-conventions.md#ein-fehlerformat)): die `Rustango`-Schlüssel `error`, `message`, `status`, `details` und die RFC-7807-Felder `type`, `title`, `status`, `detail`, `instance`, `details`. `type` ist standardmäßig `about:blank`; eine App kann über einen eigenen Renderer pro Fehler ihren eigenen setzen. `instance` ist der Request-Pfad, nie die Query. Neue Schlüssel können dazukommen.
- CLI-Befehle und ihre Flags unter `manage` und `cargo rustango`.
- Der Soft-Delete-Standard, eingefroren: Die Querysets eines `#[rustango(soft_delete)]`-Models und die darauf gebauten `Model`-Shortcuts blenden soft-gelöschte Zeilen aus, außer die Abfrage ruft `.with_trashed()` auf (oder hebt den Global Scope `"soft_delete"` auf). Lookups von einer Zeile, die du schon hast — die Instanzmethoden über den Primärschlüssel, ein Vorwärts-`ForeignKey`, `select_related` — sehen sie weiterhin. Siehe [Soft Delete](orm.md#soft-delete).

## Was nicht abgedeckt ist

Diese Teile können sich in einem Minor-Release ändern:

- **Alles mit `#[doc(hidden)]` oder einem Namen, der mit `__` beginnt**, etwa `rustango::__rt`: versteckte Module, Re-Exports, Funktionen und Trait-Methoden (die meisten `Dialect`-Methoden, die Interna von Engine v1 in `migrate`). Sie existieren für die Makros und das Framework; nutze sie nicht direkt.
- **Treiber-Notausgänge**: jedes Element, dessen Signatur einen sqlx-Typ nennt — `rustango::sql::sqlx`, `Pool::as_postgres` / `as_mysql` / `as_sqlite`, die `Pool`-Varianten, `Pool::connect_postgres` und Verwandte, `PoolConn::conn` / `PoolTx::conn` und jedes weitere, das einen nimmt oder liefert, etwa `TenantPools::new` oder `Tenant::pool_conn`. Sie geben dir die Typen des Treibers und folgen deshalb seinen Versionen (siehe unten).
- **Features, die mit `_` beginnen**, etwa `_axum` oder `_tera`. Das ist interne Verdrahtung; schalte stattdessen das öffentliche Feature ein.
- **Der genaue Text** von Fehlermeldungen, Log-Zeilen, Admin-HTML und Standard-Templates. Prüfe Fehler-Varianten, nicht ihren Text.
- **Welcher Treiberfehler ein „keine Zeile“ ist.** Prüfe `ExecError::is_not_found()`, den stabilen Test; das darin verpackte `sqlx::Error::RowNotFound` folgt dem Treiber.
- **Das SQL, das Rustango erzeugt.** Die Ergebnisse bleiben gleich; die genauen Anweisungen können sich ändern.
- **Standardwerte, die Sicherheitsgrenzen sind** (Timeouts, Größenlimits, Rate-Limits), können in einem Minor strenger werden, wenn ein Sicherheitsfix das braucht. Die Änderung steht im CHANGELOG.

## Traits, die du implementierst

Wenn wir einem öffentlichen Trait, den du implementierst (etwa ein Storage-, Cache- oder Auth-Backend), eine Methode hinzufügen, hat die neue Methode immer einen Standard-Body. Deine Implementierung baut weiter. Eine eigene Job-Queue implementiert `JobRegistry`, `JobSink` und `JobQueue`.

Versiegelte Traits (`Dialect`, `TenantDb`, `TenantPoolInvalidator`, `TenantProvisioner`, `TenantBound`) lassen sich außerhalb von Rustango nicht implementieren und können daher in einem Minor-Release Methoden bekommen.

## Model-Methoden

`#[derive(Model)]` hält diese Methoden inhärent, eingefroren für 1.x: `objects`, `insert` / `insert_on` / `insert_tx`, `save` / `save_on` / `save_tx`, `save_if` / `save_if_on`, `delete` / `delete_on` / `delete_tx` und die versteckten `__rustango_*`-Hooks. Ein Feld mit einem dieser Namen ist ein Compile-Fehler.

Jede andere Model-Methode liegt auf den Prelude-Traits `ModelShortcuts`, `PkShortcuts` und `SoftDeleteShortcuts`, die nur das Derive implementiert. Sie können in einem Minor-Release Methoden bekommen. Ein eigenes Feld oder eine eigene inhärente Methode gleichen Namens gewinnt, und der Shortcut bleibt als `<Post as ModelShortcuts>::count(&pool)` erreichbar. Kollidiert ein neuer Shortcut mit einer Methode eines anderen Traits im Scope (Fehler E0034), ruf ihn ebenso auf.

## Abhängigkeiten in der öffentlichen API

Die öffentliche API von Rustango zeigt Typen aus **axum**, **sqlx** und **Tera**, und `indexmap::IndexMap` im OpenAPI-Modell. Eine neue Major-Version einer dieser Bibliotheken ist für dich eine Breaking Change und kommt deshalb nur in einer neuen **Major**-Version von Rustango.

Andere Abhängigkeiten sind privat. Wir aktualisieren sie in jedem Release.

## Minimale Rust-Version (MSRV)

- Rustango 1.0 braucht **Rust 1.94** oder neuer.
- Die MSRV steigt nur in einem **Minor**-Release, nie in einem Patch, und die Release-Notes sagen es.
- Wir bleiben mindestens zwei Rust-Versionen hinter dem aktuellen Stable.

## Namen, die als Paar bleiben

Ein Verhalten hat einen Namen. Diese Paare unterscheiden sich mit Absicht:

- `QuerySet::only(cols)` und `defer(cols)`: Einschluss- und Ausschlussform einer Projektion, beide liefern ein `ValuesQuerySet`; `only` ist dieselbe IR wie `values_dict`.
- `order_by_asc(col)` / `order_by_desc(col)` und `order_by(&[(col, desc)])`: die ersten beiden sind Einspalten-Kürzel, die an dieselbe Liste anhängen.
- `reorder(items)` und `order_by(items)`: `reorder` ersetzt die Liste, `order_by` hängt an.

## Typen, die wachsen können

- Jedes öffentliche Enum und die reinen Ausgabe-Structs (Berichte, Ergebnisse, Ereignisse) sind `#[non_exhaustive]`. Eine neue Variante oder ein neues Feld ist kein Breaking Change. Beende ein `match` darauf mit `_`. Einige Enums bleiben geschlossen.
- Structs, die du baust (Config, Optionen, Einstellungen und Datensätze wie `Operator`, `TenantContext`, `WebhookState`, `PendingEntry`, `ProvisionPayload`), sind ebenfalls `#[non_exhaustive]`. Baue sie mit `new` oder `Default` und den `with_*`-Settern, zum Beispiel `Operator::new` oder `ConflictClause::do_update`. [UPGRADING.md](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md) listet jeden Typ und seinen Konstruktor.
- Die reqwest-Hooks in `rustango::http::reqwest` (`client_builder`, `client`, `ClientConfig`, `FromReqwest`, `WithHttp`, `WithClientConfig`) sind von Semver ausgenommen. Sie folgen der reqwest-Version.

## Vor 1.0

Releases vor 1.0.0 (0.x) folgen diesen Regeln nicht: ein 0.x-Minor kann Dinge brechen. [UPGRADING.md](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md) listet jeden Bruch und seine Lösung.
