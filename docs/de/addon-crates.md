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
