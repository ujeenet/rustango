# Zeitpläne

Manche Arbeit muss zu festen Zeiten passieren: jeden Morgen ein Bericht, alle 15 Minuten ein Aufräumen, am Ersten des
Monats eine Rechnung. Ein **Zeitplan** ist eine Zeile in deiner Datenbank. Sie sagt: „Starte diesen Job zu diesen Zeiten.“
Die Zusatz-Crate `rustango-schedules` liest diese Zeilen und startet die Jobs. Sie bringt auch Admin-Seiten mit, auf denen
du sie ansiehst und änderst.

Denk an einen Wecker. Der **Job** ist das, was du tust, wenn er klingelt. Der **Worker** ist der Mensch, der aufsteht. Der
**Zeitplan** ist die eingestellte Uhrzeit. Diese Crate ist die Uhr. (Eine Schlummertaste gibt es nicht. Wir haben
nachgesehen.)

> **Ein Begriff hier neu für dich?** *Cron-Ausdruck*, *Zeitzone*, *Payload*, *Job-Queue*, *Worker* — siehe das
> [Glossar](glossary.md).

> **Quelle:** die Crate [`rustango-schedules`](https://github.com/ujeenet/rustango/tree/main/crates/rustango-schedules)
> (`Schedules`, `Schedule`, `Draft`, `Error`).
>
> **Ausführbare Version:** der Code unten stammt aus der
> [Beispiel-App](https://github.com/ujeenet/rustango/tree/main/crates/rustango-schedules/examples/app). Sie braucht keinen
> Datenbankserver: Sie legt eine SQLite-Datei an.

## Inhaltsverzeichnis

- [Zuerst vier Wörter](#zuerst-vier-wörter)
- [Wann du es nimmst und wann nicht](#wann-du-es-nimmst-und-wann-nicht)
- [Einrichten](#einrichten)
- [Die Beispiel-App ausprobieren](#die-beispiel-app-ausprobieren)
- [Eine Zeit wählen](#eine-zeit-wählen)
- [Zeitzonen und Zeitumstellung](#zeitzonen-und-zeitumstellung)
- [Wem gehört was: Code und Admin](#wem-gehört-was-code-und-admin)
- [Die Admin-Seiten](#die-admin-seiten)
- [Wann lief er?](#wann-lief-er)
- [Jetzt starten](#jetzt-starten)
- [Verpasste Läufe](#verpasste-läufe)
- [Rechte](#rechte)
- [Das Audit-Log](#das-audit-log)
- [Webserver und Worker](#webserver-und-worker)
- [Mehrere Tenants](#mehrere-tenants)
- [Zeitpläne aus eigenem Code ändern](#zeitpläne-aus-eigenem-code-ändern)
- [Optionen](#optionen)
- [Fehler und was du tun kannst](#fehler-und-was-du-tun-kannst)

---

## Zuerst vier Wörter

- **Task** — ein Job, den ein Zeitplan starten darf. Es ist ein normaler rustango-[Job](jobs.md). Dein Code listet die
  Tasks auf. Darum kann im Admin niemand etwas anderes starten.
- **Payload** — die Eingabe des Jobs, als JSON geschrieben. Zum Beispiel `{"to": "team@example.com", "top": 10}`.
- **Cron-Ausdruck** — fünf kleine Felder, die eine wiederkehrende Zeit beschreiben. `0 7 * * 1-5` heißt „07:00, Montag bis
  Freitag“. Du musst das nicht lernen: Im Admin gibt es auch einfache Auswahlfelder.
- **Zeitzone** — der Name eines Ortes, dessen Uhr du meinst, etwa `Europe/Berlin`. „07:00“ sagt nichts, solange du nicht
  sagst, wo.

---

## Wann du es nimmst und wann nicht

**Nimm es, wenn**

- ein Job immer wieder laufen muss: alle 15 Minuten, jede Nacht, jeden Montag;
- du mehrere Server hast und jeder Lauf nur einmal starten darf;
- Menschen die Zeiten sehen, pausieren oder ändern sollen, ohne neues Release.

**Nimm etwas anderes, wenn**

| Du willst | Nimm |
|---|---|
| Einen Job einmal starten, jetzt oder später | `dispatch` oder `dispatch_at` der [Job-Queue](jobs.md#verzögerte-abbrechbare-und-eindeutige-jobs) |
| Etwas öfter als einmal pro Minute tun | Eine eigene Schleife: Der kürzeste Zeitplan hat 60 Sekunden |
| Einen Start auf die Sekunde genau | Nichts von hier. Ein Job startet, sobald ein Worker frei ist, also etwas nach seiner Zeit |
| Eine Aufgabe in jedem Server, etwa einen Cache im Speicher leeren | `Cli::scheduler`, siehe [Jobs](jobs.md#die-worker-laufen-lassen-cli--produktion) |

Zeitpläne brauchen die Job-Queue in der Datenbank (`DatabaseJobQueue`). Die Queue im Arbeitsspeicher geht nicht.

---

## Einrichten

### 1. Die Crate hinzufügen

```toml
[dependencies]
rustango-schedules = { version = "0.1", features = ["sqlite", "admin-staff"] }
```

Wähle die Datenbank deiner App und die Seiten, die du willst:

| Feature | Was es bringt |
|---|---|
| `postgres`, `mysql`, `sqlite` | Die Datenbank. Nimm dieselbe wie deine App |
| `admin` | Die Seiten im Admin |
| `admin-staff` | Die Seiten, dazu Logins für Mitarbeiter, die keine Superuser sind |
| `tenancy` | Zeitpläne für jeden Tenant |

Kein Feature ist von selbst an.

### 2. Die Jobs schreiben

Ein Job ist ein Struct mit der Eingabe und eine Funktion `run` mit der Arbeit:

```rust
#[derive(Serialize, Deserialize)]
struct SendDigest {
    to: String,
    top: u32,
}

impl Job for SendDigest {
    const NAME: &'static str = "send_digest";

    async fn run(&self) -> Result<(), JobError> {
        println!("digest: the top {} posts go to {}", self.top, self.to);
        Ok(())
    }
}
```

### 3. Sagen, was laufen darf und wann

```rust
fn schedules() -> Schedules {
    Schedules::new()
        // What may run: the admin offers these two jobs and no others.
        .task::<SendDigest>()
        .task::<CleanUp>()
        // When it runs, until someone changes it in the admin.
        .seed(
            "morning-digest",
            Schedule::cron("0 7 * * 1-5").zone("Europe/Berlin"),
            &SendDigest {
                to: "team@example.com".into(),
                top: 10,
            },
        )
        .seed(
            "clean-up",
            Schedule::every(Duration::from_secs(15 * 60)),
            &CleanUp {
                older_than_days: 30,
            },
        )
}
```

`task` setzt einen Job auf die Liste der erlaubten Jobs. `seed` legt einen Zeitplan im Code fest: einen **Key** (seinen
festen Namen), eine Zeit und die Payload. Du brauchst keine Seeds: Du kannst nur Tasks auflisten und jeden Zeitplan im Admin
anlegen.

### 4. In der Queue installieren

```rust
async fn queue(init: JobsInit) -> Result<DatabaseJobQueue, JobsInitError> {
    // Keeps when each job ran, so the schedule's page can show it.
    let queue = DatabaseJobQueue::new(init.pool().clone()).run_history(RunHistory::new());
    queue.register::<SendDigest>().await;
    queue.register::<CleanUp>().await;
    schedules()
        .install(&queue)
        .await
        .map_err(JobsInitError::other)?;
    Ok(queue)
}
```

Registriere jeden Job in der Queue **und** liste ihn mit `task` auf. Die Queue weiß, wie er läuft. Die Liste sagt, dass ein
Zeitplan ihn starten darf.

### 5. Die Funktion deiner App geben

```rust
Cli::new()
    .migrations_dir(MIGRATIONS)
    .jobs(queue)
    .nest_with("/admin", admin)
    .run()
    .await
```

Ein normales Projekt lässt `migrations_dir` weg: Der Standardordner ist `migrations`. `admin` baut den
[Admin](admin.md#einbinden) wie immer. Die Seiten für Zeitpläne erscheinen darin von selbst.

### 6. Die Tabellen anlegen

```bash
cargo run -- schedules sync     # schreibt die Migrationen der Crate nach sched/migrations
cargo run -- dbmigrate apply    # legt die Tabellen an
```

Committe die neuen Dateien. Führe `schedules sync` nach jedem Update der Crate wieder aus. Liegen deine Migrationen nicht in
`migrations`, nenne den Ordner: `schedules sync pfad/zu/migrations`.

Die Tabellen brauchen die [Migrations-Engine v2](migrations-v2.md). In einem Projekt mit Engine v1 sagt dir der Befehl, dass
du zuerst `dbmigrate adopt` ausführen sollst.

---

## Die Beispiel-App ausprobieren

Hol dir den Quellcode von rustango, dann:

```bash
cd crates/rustango-schedules
cargo run --example app --features sqlite,admin-staff -- dbmigrate apply
cargo run --example app --features sqlite,admin-staff -- create-admin root --superuser
cargo run --example app --features sqlite,admin-staff -- runserver
```

Öffne <http://localhost:8080/admin>, melde dich als `root` an und klicke auf **Schedules**. Drücke bei `clean-up` auf **Run
now** und sieh ins Terminal: Der Job gibt eine Zeile aus.

Für PostgreSQL oder MySQL änderst du das Feature und setzt `DATABASE_URL`:

```bash
export DATABASE_URL=postgres://user:password@localhost:5432/demo
cargo run --example app --features postgres,admin-staff -- dbmigrate apply
```

---

## Eine Zeit wählen

Es gibt zwei Arten von Zeiten.

**Ein Intervall** wiederholt sich nach einer festen Dauer: `Schedule::every(Duration::from_secs(15 * 60))`. Es folgt einem
festen Raster, nicht dem Start deiner App. Alle 15 Minuten heißt :00, :15, :30 und :45. Das Raster beginnt am 1970-01-01 um
00:00 UTC. „Alle 24 Stunden“ heißt also Mitternacht UTC. Ein Intervall dauert 60 Sekunden bis 366 Tage.

**Ein Cron-Ausdruck** nennt die Zeiten: `Schedule::cron("0 7 * * 1-5")`. Lies seine fünf Felder von links nach rechts:

```text
┌───────── Minute         0-59
│ ┌─────── Stunde         0-23
│ │ ┌───── Tag im Monat   1-31
│ │ │ ┌─── Monat          1-12
│ │ │ │ ┌─ Wochentag      0-6, 0 ist Sonntag (7 ist auch Sonntag)
0 7 * * 1-5
```

`*` heißt „jede“. `1-5` ist ein Bereich, `1,15` eine Liste, und `*/10` heißt „jede zehnte“.

| Ausdruck | Wann |
|---|---|
| `0 3 * * *` | Jeden Tag um 03:00 |
| `*/10 * * * *` | Alle 10 Minuten |
| `0 7 * * 1-5` | Montag bis Freitag um 07:00 |
| `30 9 1 * *` | Am ersten Tag jedes Monats um 09:30 |
| `0 0 1 1 *` | Am 1. Januar um Mitternacht |
| `0 3 31 * *` | Am 31. um 03:00. Monate ohne 31. fallen aus |

**Eine Falle:** Setzt du einen Tag im Monat und einen Wochentag, läuft der Zeitplan, wenn **einer von beiden** passt.
`0 3 1 * 1` läuft am 1. und an jedem Montag.

**Im Admin** wählst du eine von fünf Möglichkeiten und füllst den Rest aus. Die Seite schreibt den Ausdruck für dich:

| Auswahl | Du füllst aus |
|---|---|
| Every so often (alle paar …) | Eine Zahl, dazu Minuten, Stunden oder Tage |
| Every day (jeden Tag) | Uhrzeit, Zeitzone |
| Every week (jede Woche) | Tag, Uhrzeit, Zeitzone |
| Every month (jeden Monat) | Tag 1 bis 31, Uhrzeit, Zeitzone |
| Cron expression (Cron-Ausdruck) | Die fünf Felder, Zeitzone |

Der Knopf **Preview** zeigt die nächsten fünf Läufe, bevor du speicherst. Nutze ihn. Das ist billiger, als bis 3 Uhr nachts
zu warten.

---

## Zeitzonen und Zeitumstellung

Ein Cron-Ausdruck wird in UTC gelesen, wenn du keine Zone nennst: `.zone("Europe/Berlin")`. Nimm Namen wie `Europe/Berlin`
oder `America/New_York`. Der Admin zeigt jede Zeit in der Zone des Zeitplans, mit UTC daneben. Ein Intervall hat keine Zone,
denn 15 Minuten sind überall 15 Minuten.

Viele Orte stellen zweimal im Jahr die Uhr um. In einer Nacht fehlt eine Stunde. In einer anderen Nacht gibt es eine Stunde
zweimal. Das macht dein Zeitplan, am Beispiel Berlin 2026:

| Zeitplan | Die fehlende Stunde (29. März, 02:00 bis 03:00) | Die doppelte Stunde (25. Oktober, 02:00 bis 03:00) |
|---|---|---|
| Nennt seine Stunden: `30 2 * * *` | Läuft um 03:00, der nächsten Minute, die es gibt | Läuft einmal, beim ersten Mal |
| `*` als Stunde: `*/30 * * * *` | Folgt der echten Zeit: alle 30 Minuten, ohne Lücke | Folgt der echten Zeit: alle 30 Minuten |
| Ein Intervall | Folgt der echten Zeit | Folgt der echten Zeit |

Ein nächtlicher Job läuft also jede Nacht einmal, auch in diesen beiden Nächten.

---

## Wem gehört was: Code und Admin

| | Code | Admin |
|---|---|---|
| Welche Jobs laufen dürfen | ja | nein, er wählt aus der Liste |
| Was ein Job tut | ja | nein |
| Zeit, Zone, Name, Payload eines Seeds | die erste Fassung | ja |
| An oder aus | nein, ein Seed beginnt eingeschaltet | ja |
| Zeitpläne, die nicht im Code stehen | mit `Schedules::create` | ja |
| Der Key | ja, bei einem Seed | nur beim Anlegen, danach steht er fest |

Ein Seed folgt dem Code: Ändere ihn, deploye, und seine Zeile ändert sich mit. Das endet, wenn jemand den Zeitplan im Admin
bearbeitet. Ab dann gewinnt der Admin, und die Seite zeigt **Differs from code**. **Reset to code** holt die Fassung aus dem
Code zurück. Ein- und Ausschalten ist keine Bearbeitung. Das nächste Deploy lässt den Schalter also in Ruhe.

**Willst du einen Key umbenennen**, lass den alten daneben stehen. Sonst bekommst du einen zweiten Zeitplan:

```rust
let renamed = Schedules::new()
    .task::<SendDigest>()
    .seed("weekly-digest", Schedule::cron("0 7 * * 1"), &digest)
    .renamed_from("digest");
```

**Willst du einen Seed entfernen**, lösche ihn im Code, deploye, und lösche dann den Zeitplan im Admin. Nur den Code zu
löschen hält ihn nicht an: Die Zeile bleibt und läuft weiter. Solange der Code einen Zeitplan festlegt, löscht der Admin ihn
nicht, denn der nächste Start brächte ihn nur zurück.

---

## Die Admin-Seiten

[![Die Liste der Zeitpläne: Name, Zustand, wie oft er läuft, der nächste und der letzte Lauf](../img/schedules-list.png)](../img/schedules-list.png)

Die Liste zeigt jeden Zeitplan mit einem Zustand:

| Zustand | Was er bedeutet | Was du tust |
|---|---|---|
| **On** (an) | Er läuft wie geplant | Nichts |
| **Off** (aus) | Jemand hat ihn ausgeschaltet | Schalte ihn ein, wenn du ihn brauchst |
| **Late** (verspätet) | Seine Zeit ist seit mehr als 5 Minuten vorbei, und nichts hat ihn gestartet | Prüfe, ob die Worker laufen |
| **Failed** (fehlgeschlagen) | Sein letzter Job ist endgültig gescheitert, oder Payload oder Zeit sind nicht lesbar | Öffne ihn und lies den Fehler |
| **Task missing** (Task fehlt) | Der Code listet seinen Job nicht auf | Liste den Job mit `task` auf, oder lösche den Zeitplan |

Öffne einen Zeitplan. Dort siehst du den Grund für den Zustand, die nächsten fünf Läufe, den letzten Job, die Payload und den
Verlauf.

[![Ein Zeitplan: sein Zustand, die nächsten fünf Läufe, der Job mit seiner Payload und der Verlauf](../img/schedules-detail.png)](../img/schedules-detail.png)

---

## Wann lief er?

Die letzten Läufe eines Zeitplans sind zurzeit nur auf Englisch beschrieben:
[When did it run?](https://github.com/ujeenet/rustango/blob/main/docs/schedules.md#when-did-it-run)

---

## Jetzt starten

**Run now** startet den Job einmal, sofort. Das geht auch, wenn der Zeitplan aus ist. Der nächste geplante Lauf bleibt, wo er
ist.

Ein Doppelklick startet einen Job. Die Seite merkt sich, wie viele Jobs sie gesehen hat. Der zweite Klick wird abgelehnt mit
„This schedule started since you looked“ (er ist gestartet, seit du nachgesehen hast).

Der neue Job wartet in der Queue wie jeder andere. Läuft kein Worker, dann wartet er.

---

## Verpasste Läufe

Deine Server waren eine Weile aus. Was passiert mit den Läufen dazwischen?

- **Weniger als eine Periode zu spät:** Der Job startet trotzdem, sobald ein Worker zurück ist. Ein täglicher Job um 03:00
  startet um 03:40, wenn der Server 40 Minuten weg war.
- **Mehr als eine Periode zu spät:** Der alte Lauf fällt aus. Nach drei Tagen Pause hilft der Bericht von gestern niemandem.
  Der nächste Lauf kommt zu seiner normalen Zeit.
- **Mit `catch_up(true)`:** Er startet **einmal**, sobald es geht, dann läuft alles normal weiter. Er startet nie einen Job
  für jeden verpassten Lauf. Im Admin heißt das **Run once when late**.

**Noch zwei Dinge:**

- Ein Zeitplan wartet nicht, bis sein letzter Job fertig ist. Dauert ein Job 20 Minuten und startet alle 15, laufen zwei
  gleichzeitig.
- Jede Periode *startet* einen Job. Nach einem Fehler oder Absturz kann die Queue ihn noch einmal ausführen, wie jeden
  [Job](jobs.md#retries-und-backoff). Schreib Jobs so, dass ein zweiter Lauf nicht schadet.

---

## Rechte

Ein Superuser darf alles. Andere brauchen diese Rechte, die du über eine Rolle gibst. Vor dem Punkt steht die Tabelle:

| Recht | Was es erlaubt |
|---|---|
| `sched_schedule.view` | Die Liste und jeden Zeitplan sehen. Nötig für jede Seite |
| `sched_schedule.view_payload` | Die Payload sehen, und den Text eines Fehlers (er kann die Payload zitieren) |
| `sched_schedule.change` | Name und Zeit ändern, ein- und ausschalten |
| `sched_schedule.edit_task` | Den Job und seine Payload ändern |
| `sched_schedule.run` | Jetzt starten |
| `sched_schedule.delete` | Einen Zeitplan löschen, den der Code nicht festlegt |
| `sched_schedule.add` **und** `edit_task` | Einen Zeitplan anlegen |
| `change` **und** `edit_task` | Auf den Code zurücksetzen |

`edit_task` ist mit Absicht getrennt. Wer einen Bericht von 7:00 auf 8:00 verschieben darf, soll nicht auch entscheiden, wer
ihn bekommt.

Mit dem Feature `admin-staff` legst du so eine Rolle an:

```bash
cargo run -- create-admin-role operators --perm auth.access_admin \
  --perm sched_schedule.view --perm sched_schedule.run
cargo run -- create-admin alice --role operators
```

Ohne `view` sieht ein Nutzer die Seiten gar nicht. In einem Admin, der nur lesen darf, kann hier niemand etwas ändern oder
starten.

**Die Payload wird als Klartext gespeichert.** Schreib kein Passwort und keinen Schlüssel hinein. Ein
[versiegelter Job](jobs.md#die-persistente-queue-produktion) (einer mit verschlüsselter Payload) kann kein Task sein: Deine
App kompiliert dann nicht.

---

## Das Audit-Log

Jede Aktion schreibt eine Zeile ins [Audit-Log](admin.md#prüfpfad), in derselben Transaktion wie die Änderung. Es gibt also
keine Änderung ohne Zeile und keine Zeile ohne Änderung.

| Aktion | Zeile |
|---|---|
| Anlegen, löschen | `create`, `delete`, mit den Werten |
| Bearbeiten, ein- oder ausschalten | `update`, mit dem, was sich geändert hat |
| Auf den Code zurücksetzen | eine Aktion namens `reset_to_code` |
| Jetzt starten | eine Aktion namens `run_now`, mit der ID des Jobs |

Die Payload ist im Log verborgen. Seeds schreiben keine Zeile, denn kein Mensch hat etwas getan. Die Seite des Zeitplans
zeigt seine letzten 10 Zeilen allen, die das Audit-Log lesen dürfen.

Auch Zeilen, die die *Jobs* schreiben, haben eine Quelle: `schedule:morning-digest`, wenn die Uhr den Job gestartet hat, und
den Menschen, wenn jemand **Run now** gedrückt hat.

---

## Webserver und Worker

Du musst keinen extra Prozess starten. `runserver` startet die Worker, und einer davon trägt die Uhr: einen kleinen wartenden
Job, der alles Fällige startet und dann die nächste Uhr einreiht. Die Datenbank sorgt dafür, dass nur eine Uhr gilt. Auch zehn
Server starten jeden Lauf also nur einmal.

Du kannst die Arbeit auch in einen eigenen Prozess legen:

```bash
cargo run -- run-workers    # Jobs und Zeitpläne, keine Webseiten
```

Siehe [`run-workers`](jobs.md#run-workers-dasselbe-binary-ohne-http). Aktualisiere alle Server kurz nacheinander. Kennt ein
älterer Server einen neuen Job noch nicht, fällt dieser Lauf aus, und die Seite zeigt bis zum nächsten Lauf **Task missing**.

---

## Mehrere Tenants

Mit [Tenancy](tenancy.md) hat jeder Tenant eigene Zeitpläne, eine eigene Uhr und eigene Seiten in seinem eigenen Admin. Nichts
wird geteilt, und nichts wird in die Registry geschrieben. Nimm `install_tenant` und schalte das Feature `tenancy` ein:

```rust
let jobs = TenantJobs::new();
jobs.register::<SendDigest>().await;
jobs.register::<CleanUp>().await;
schedules().install_tenant(&jobs).await?;

Cli::new().tenancy().tenant_jobs(jobs).run().await
```

Jeder Tenant bekommt die Seeds, auch einer, den du erst nächsten Monat anlegst. Die Rechte kommen aus den
[eigenen Rollen des Tenants](auth-backends.md#berechtigungen-require_perm).

**Tausend Tenants um 03:00** heißt tausend Jobs um 03:00. Verteile sie:

```rust
let nightly = Schedule::cron("0 3 * * *").spread(Duration::from_secs(3600));
```

Jeder Tenant hat jetzt seinen eigenen festen Moment zwischen 03:00 und 04:00. Es ist jede Nacht derselbe.

Nach einem ruhigen Tenant wird seltener gesehen. Eine Änderung auf einem anderen Server zählt erst nach bis zu 5 Minuten.
Siehe [wie Worker Tenants finden](jobs.md#wie-worker-tenants-finden).

---

## Zeitpläne aus eigenem Code ändern

Die Admin-Seiten nutzen Funktionen, die auch du aufrufen kannst. `Home` sagt, welche Datenbank du meinst. In einem Handler
nimmst du die Queue aus `Extension<Arc<DatabaseJobQueue>>`:

```rust
async fn pause_all(queue: Arc<DatabaseJobQueue>) -> Result<(), rustango_schedules::Error> {
    let home = Home::from(queue);
    let rows = ScheduleRow::objects().fetch(home.pool()).await?;
    for row in rows {
        let id = *row.id.get().expect("a stored row has an id");
        schedules()
            .set_enabled(&home, id, false, Utc::now())
            .await?;
    }
    Ok(())
}
```

Es gibt `create`, `update`, `set_enabled`, `reset`, `delete` und `run_now`. Jede schreibt ihre Audit-Zeile. Sie prüfen keine
Rechte: Das muss dein Handler tun. Schreib nicht selbst in die Tabelle, denn die Uhr würde es nicht merken.

---

## Optionen

**An einem Zeitplan:**

| Aufruf | Standard | Was er tut |
|---|---|---|
| `Schedule::every(duration)` | | Ein Intervall, 60 Sekunden bis 366 Tage, ganze Sekunden |
| `Schedule::cron(text)` | | Ein Cron-Ausdruck mit fünf Feldern |
| `.zone(name)` | `UTC` | Die Zeitzone eines Cron-Ausdrucks |
| `.catch_up(true)` | `false` | Einmal starten, wenn er mehr als eine Periode zu spät ist |
| `.spread(duration)` | keine | Tenants starten in dieser Zeit an ihrem eigenen Moment, höchstens 366 Tage. Ohne Tenants ohne Wirkung |

**An `Schedules`:**

| Aufruf | Was er tut |
|---|---|
| `.task::<T>()` | Ein Zeitplan darf Job `T` starten |
| `.seed(key, schedule, &payload)` | Einen Zeitplan festlegen |
| `.renamed_from(old_key)` | Der letzte Seed hatte vorher diesen Key |
| `.install(&queue)` | Für die eine Datenbank der App nutzen |
| `.install_tenant(&jobs)` | Für jeden Tenant nutzen. Aufrufen, bevor die Worker starten |

Ein Key hat 1 bis 100 Zeichen: `a-z`, `0-9`, `.`, `_` und `-`.

---

## Fehler und was du tun kannst

**Beim Start der App oder aus eigenem Code** (`rustango_schedules::Error`):

| Fehler | Warum | Was du tust |
|---|---|---|
| `NoDatabase` | Es ist die Queue im Arbeitsspeicher | Nimm `DatabaseJobQueue` |
| `Schedule(…)` | Die Zeit ist falsch | Siehe die nächste Tabelle |
| `UnknownTask` | Der Job steht nicht auf der Liste | Ergänze `.task::<YourJob>()` |
| `Payload` | Das JSON passt nicht zum Struct des Jobs | Korrigiere das Feld, das die Meldung nennt |
| `Key` | Der Key hat andere Zeichen oder ist zu lang | Nimm `a-z`, `0-9`, `.`, `_`, `-`, höchstens 100 |
| `Taken` | Ein anderer Zeitplan hat diesen Key | Wähle einen anderen Key |
| `NotFound` | Der Zeitplan wurde gelöscht | Geh zurück zur Liste |
| `Seeded` | Der Code legt ihn fest, er ist nicht löschbar | Schalte ihn aus, oder entferne zuerst den Seed |
| `NotSeeded` | „Reset to code“, aber der Code hat keinen solchen Seed | Bearbeite den Zeitplan von Hand |
| `AlreadyStarted` | Ein anderer Start war schneller: ein Doppelklick oder die Uhr | Sieh dir die Seite neu an, dann entscheide |
| `Refused` | Die Queue kennt den Job nicht | Ergänze `queue.register::<YourJob>()` |
| `Setup` | Ein Fehler in den Deklarationen, etwa zwei Seeds mit einem Key; oder die Zeitpläne sind in dieser Datenbank nicht installiert | Lies die Meldung: Sie nennt den Seed oder den fehlenden Schritt |
| `Store` | Die Datenbank hat abgelehnt. Oft fehlen die Tabellen | Führe `schedules sync` aus, dann `dbmigrate apply` |

**Eine falsche Zeit** (`ScheduleError`):

| Fehler | Warum | Was du tust |
|---|---|---|
| `Interval` | Kürzer als 60 Sekunden oder länger als 366 Tage | Wähle eine Dauer dazwischen |
| `Fraction` | Ein Teil einer Sekunde, etwa 90,5 Sekunden | Nimm ganze Sekunden |
| `Spread` | Länger als 366 Tage oder ein Teil einer Sekunde | Nimm eine kürzere, ganze Zahl |
| `Cron` | Der Ausdruck ist nicht lesbar | Prüfe, ob er fünf Felder hat; die Meldung nennt das Problem |
| `Zone` | Diese Zeitzone gibt es nicht | Nimm einen Namen wie `Europe/Berlin` |
| `Never` | Das Datum gibt es nicht, etwa `0 0 30 2 *` (30. Februar) | Wähle ein echtes Datum |

**Auf den Seiten:**

| Du siehst | Warum | Was du tust |
|---|---|---|
| „You need the permission …“ (403) | Deine Rolle hat das Recht nicht | Bitte einen Admin um das genannte Recht |
| „This server runs no schedules for this database“ (503) | Die App hat nie `install` aufgerufen, oder mit Tenants nie `install_tenant` | Mach Schritt 4 von [Einrichten](#einrichten) |
| „The database refused this“ (500) | Oft fehlen die Tabellen | Lies das Log; führe `schedules sync` aus, dann `dbmigrate apply` |
| „The stored payload does not fit …“ | Das Struct des Jobs hat sich geändert, nachdem der Zeitplan gespeichert wurde | Bearbeite die Payload, oder gib dem neuen Feld mit `#[serde(default)]` einen Standardwert |
| Ein gelber Kasten, „1 schedule is late“ | Nichts hat gestartet, was fällig war | Starte die Worker: `runserver` oder `run-workers` |

## Siehe auch

- [Hintergrund-Jobs](jobs.md): wie ein Job läuft, sich wiederholt und scheitert
- [Der Admin](admin.md): Logins, Mitarbeiter und das Audit-Log
- [Empfohlene Zusatz-Crates](addon-crates.md)
