# Empfohlene Zusatz-Crates

Rustango bringt viel mit. Manches ist als eigene Crate besser aufgehoben: Nicht jede App braucht es, und ein Fix kann am
selben Tag erscheinen. Eine **Crate** ist ein Rust-Paket. Du schreibst eine Zeile in `Cargo.toml`, und Cargo holt sie von
[crates.io](https://crates.io), dem öffentlichen Laden für Rust-Pakete (alles ist kostenlos, also ein sehr guter Laden).

Stell dir rustango als Küche vor. Herd und Kühlschrank sind eingebaut. Ein Waffeleisen ist ein Zusatz: toll, wenn du
Waffeln machst, sonst steht es im Weg.

## Die Liste

| Crate | Was du bekommst | Version | Passt zu rustango |
|---|---|---|---|
| [`rustango-oidc-provider`](https://crates.io/crates/rustango-oidc-provider) | „Anmelden mit *Deiner App*“: andere Apps nutzen die Konten deiner App | 0.1 | 0.97 |
| [`rustango-schedules`](https://crates.io/crates/rustango-schedules) | Jobs zu festen Zeiten, in der Datenbank gespeichert, mit Admin-Seiten zum Ansehen und Ändern | 0.1 | 0.98 |
| [`rustango-dynmodels`](https://crates.io/crates/rustango-dynmodels) | Dynamische Modelle: Tabellen abfragen, schreiben und ausliefern, die dein Code beim Kompilieren nicht kennt | 0.1 | 0.99 |
| [`rustango-telemetry`](https://github.com/ujeenet/rustango/tree/main/crates/rustango-telemetry) | Traces, Metriken und Logs, gesendet an einen OpenTelemetry-Collector | 0.1, noch nicht veröffentlicht | 0.98 |
| [`rustango-cms`](https://crates.io/crates/rustango-cms) | Ein Seiteneditor für Inhaltsseiten: Seitenbaum, Live-Vorschau, Headless-API | 0.5 | 0.69 |

**Sieh zuerst in die letzte Spalte.** Ein Zusatz muss für die rustango-Version deiner App gebaut sein. Sind die Versionen
verschieden, lädt Cargo beide Kopien von rustango, und deine Modelle passen nicht zur Kopie des Zusatzes: Der Build bricht
mit Typfehlern ab.

## rustango-oidc-provider

**Nimm es, wenn** du eine App mit Nutzern hast und andere Apps diese Konten mitnutzen sollen, etwa ein Dashboard, eine
Mobil-App oder ein Werkzeug wie Grafana. Deine App wird der Ort, an dem sich alle anmelden, wie der Knopf „Mit Google
anmelden“, nur mit deinem Namen.

Es spricht OpenID Connect (OIDC), den üblichen Standard dafür, also brauchen die anderen Apps nichts Besonderes. Jeder
Tenant hat eigene Einstellungen für die Anmeldung, eine eigene Liste von Apps und eigene Schlüssel.

```toml
[dependencies]
rustango-oidc-provider = { version = "0.1", features = ["postgres"] }
```

Nimm dieselbe Datenbank wie deine App: `postgres`, `mysql` oder `sqlite`. Folge dann der
[Schritt-für-Schritt-Anleitung](https://github.com/ujeenet/rustango-oidc-provider/blob/main/docs/guide.md) der Crate
(auf Englisch).

**Willst du die andere Richtung**, also dass sich deine Nutzer *mit* Google oder Microsoft anmelden? Dafür brauchst du
keinen Zusatz: siehe [Single Sign-on](sso.md).

## rustango-schedules

**Nimm es, wenn** ein Job immer wieder laufen muss: jeden Morgen ein Bericht, alle 15 Minuten ein Aufräumen. Dein Code
sagt, welche Jobs laufen dürfen. Die Zeiten ändert man im Admin, ohne neues Release. Jeder Lauf startet einmal, auch bei
zehn Servern.

```toml
[dependencies]
rustango-schedules = { version = "0.2", features = ["postgres", "admin-staff"] }
```

Folge der Anleitung: [Zeitpläne](schedules.md). **Soll ein Job nur einmal laufen**, jetzt oder morgen? Dafür brauchst du
keinen Zusatz: siehe [Hintergrund-Jobs](jobs.md).

## rustango-dynmodels

**Nimm es, wenn** deine Kunden eigene Tabellen oder Felder anlegen („Custom Objects“) oder deine App mit der Tabelle eines
anderen Programms arbeiten muss. Es liest die Spalten aus der Datenbank, während die App läuft. Dann filterst und schreibst
du die Tabelle und gibst sie als JSON aus, ohne Struct und ohne SQL.

```toml
[dependencies]
rustango-dynmodels = { version = "0.1", features = ["postgres", "admin"] }
```

Folge der Anleitung: [Laufzeit-Modelle](runtime-models.md). **Kennst du die Spalten schon beim Schreiben des Codes?** Dann
brauchst du keinen Zusatz: Schreibe ein normales [Modell](models.md).

## rustango-telemetry

**Nimm es, wenn** du sehen willst, wo die Zeit einer langsamen Anfrage bleibt, oder eine Anfrage durch mehrere Dienste
verfolgen willst. Es sendet einen Eintrag pro Anfrage, mit deinen eigenen Schritten darin, und zählt Anfragen und ihre
Dauer. Es passt zu jedem Monitoring-Dienst, der OpenTelemetry spricht, die gemeinsame Sprache dafür.

```toml
[dependencies]
rustango-telemetry = "0.1"
```

Folge der Anleitung: [Telemetry](https://rustango.com/docs/guides/telemetry) (auf Englisch). **Willst du nur lesen, was passiert ist?** Dann brauchst du keinen
Zusatz: siehe [Logging](logging.md).

## rustango-cms

**Nimm es, wenn** Redakteure die Seiten schreiben und nicht Entwickler. Es bringt einen Seitenbaum, typisierte
Seitenblöcke, Live-Vorschau und eine API für getrennte Frontends. Siehe [cms.rustango.com](https://cms.rustango.com).

Die veröffentlichte Version braucht rustango 0.69. Beginne eine Inhaltsseite also mit dieser Version oder warte auf die
nächste CMS-Version.

## Bevor du eine Crate hinzufügst

1. Sieh nach, zu welcher rustango-Version sie passt.
2. Lies ihr Changelog und ihre offenen Issues.
3. Führe [`cargo audit`](https://crates.io/crates/cargo-audit) aus. Es meldet bekannte Sicherheitsprobleme in deinen
   Abhängigkeiten.

Jede Crate für [axum](https://docs.rs/axum) oder [tower](https://docs.rs/tower) geht auch, denn eine rustango-App ist eine
axum-App.

Hast du einen Zusatz gebaut? Öffne ein Issue auf [GitHub](https://github.com/ujeenet/rustango/issues), und wir sehen ihn
uns für diese Liste an.
