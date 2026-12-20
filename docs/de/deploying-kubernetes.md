# Deployment auf Kubernetes

Diese Seite beschreibt, wie eine rustango-App mit Migrations-Engine v2 auf Kubernetes läuft: wer migriert, wie die
Probes das sehen und wie ein Job die Exit-Codes liest. Das Verhalten hier deckt eine Testsuite ab, die echte Replikas
gegen PostgreSQL, MySQL und SQLite laufen lässt: mehrere Replikas starten gleichzeitig, das migrierende wird mitten in
einem Batch getötet oder gestoppt, der Wartemodus, und eine Flotte aus 20 Tenants, deren Start mittendrin getötet wird.

## Wer migriert

Es gibt drei Wege. Wähle einen pro Deploy.

| Weg | Wie | Passt für |
|---|---|---|
| Migration beim Start | `[migrate] boot = "migrate"` (Standard). Jeder Pod startet `runserver`; einer nimmt die Migrationssperre und migriert, die anderen warten. | Kleine Apps, ein Deployment, Migrationen, die weit vor der Rollout-Frist fertig sind. |
| Job | Ein Job vor dem Deploy (ein Helm-`pre-upgrade`-Hook, ein Argo-CD-`PreSync`-Hook oder ein Pipeline-Schritt) führt `manage dbmigrate apply` aus. Die Pods laufen mit `boot = "wait"`. | Die meisten Produktions-Apps. Lange Datenschritte, eine Flotte von Tenants oder ein Migrator-Login, das nicht das der App ist. |
| initContainer | Jeder Pod führt `manage dbmigrate apply` in einem initContainer aus, dann die App mit `boot = "wait"` oder `"off"`. | Wenn es keinen Hook gibt. Jeder neue Pod wiederholt den Lauf; alle bis auf einen finden nichts zu tun. |

Der Job braucht eine eigene Session: Setze [`[migrate] database_url`](migrations-v2.md#migrate-einstellungen), wenn die App über einen Pooler im Transaction-Modus verbindet. Ein Engine-v1-Projekt wechselt zuerst: siehe
[Wechsel von Engine v1 zu v2](migrations-v2-switch.md).

Bei der Migration beim Start wartet ein Pod, der das Rennen um die Sperre verliert, solange der Heartbeat des Halters
frisch ist. Wird der Halter getötet, übernimmt ein wartender Pod den Lauf und setzt ihn an der Einheit fort, an der er
stand. Kein Batch läuft zweimal.

## Boot-Modi

`[migrate] boot` in `config/default.toml` (oder `RUSTANGO__MIGRATE__BOOT`) sagt `runserver`, was es tun soll:

| Modus | Was der Start tut |
|---|---|
| `"migrate"` | Wendet ausstehende Migrationen an und öffnet dann. |
| `"wait"` | Migriert nie. Antwortet auf `/health` mit 200 und auf `/ready` mit 503, bis die Datenbank jede Migration dieses Binarys hat, und öffnet dann. Er wartet auch auf jede konfigurierte Datenbank, auf die eine `database`-Datei zielt, und unter Tenancy auf die Registry und jeden Tenant. |
| `"off"` | Migriert nicht und wartet nicht. |

```toml
[migrate]
engine = "v2"                # ein fehlendes Migrationsverzeichnis verweigert den Start, statt Engine v1 zu nutzen
boot = "wait"
boot_stale_after_secs = 120  # ein Wartender gibt einen Halter mit älterem Heartbeat auf
fleet_parallel = 4           # Tenancy: so viele Tenants migriert der Start gleichzeitig
```

Details stehen in [manage.md](manage.md#runserver--run-server), die Engine-Seite in
[migrations-v2.md](migrations-v2.md#boot-modi).

## Probes

Ein Engine-v2-Server bindet, bevor er migriert. Bis der Start fertig ist, antwortet `/health` mit 200, `/ready` und jede
andere Route mit 503 und `Retry-After`. Beide bindet `Cli::with_health()` ein.

- **Liveness:** `/health`. Bleibt 200, während der Pod migriert oder wartet, daher wird eine lange Migration nie neu gestartet.
- **Readiness:** `/ready`. Der Service schickt keinen Verkehr an einen Pod, der noch migriert oder wartet.
- **Startup:** für Migrationen nicht nötig, denn `/health` antwortet von Anfang an.

```yaml
livenessProbe:
  httpGet: { path: /health, port: 8080 }
  periodSeconds: 10
readinessProbe:
  httpGet: { path: /ready, port: 8080 }
  periodSeconds: 5
```

Ein Pod, der nur `run-workers` ausführt, hat keinen Web-Port. Starten Sie ihn mit `--probe-addr 0.0.0.0:8081` und
prüfen Sie diesen Port genauso: siehe [Probes für `run-workers`](jobs.md#probes-für-run-workers).

Ein Rollout wartet auf `/ready`. Können Migrationen länger dauern als `progressDeadlineSeconds` des Deployments
(standardmäßig 600 s), erhöhe den Wert, sonst markiert Kubernetes den Rollout als fehlgeschlagen, während der Pod noch
arbeitet. `helm upgrade --wait` hat ein eigenes `--timeout` (standardmäßig 5 min). Ein Job als pre-upgrade-Hook läuft,
bevor diese Uhr startet; ein Grund mehr, lange Migrationen in einen Job zu verlegen.

Bei SIGTERM nimmt der Server nichts mehr an, gibt offenen Anfragen `[server] shutdown_timeout_secs` (20 s) und beendet
sich. Halte das unter `terminationGracePeriodSeconds` (30 s).

## Erst erweitern, dann verkleinern

Ein Rolling Deploy lässt alte und neue Pods nebeneinander laufen. Ein Release, das eine Spalte ändert, bringt daher zwei
Dateien: eine `expand`-Datei, mit der der alte Code leben kann (neue Spalte anlegen, befüllen), und eine `contract`-Datei,
die entfernt, was nur der alte Code nutzte. Liefere die Contract-Datei ein Release später, wenn kein alter Pod mehr läuft.

Die Migration beim Start weiß nicht, welches Release deine alten Pods ausführen. Der erste neue Pod wendet jede
ausstehende Datei an, Contract-Dateien eingeschlossen, während alte Pods noch bedienen. Kommen beide Dateien in einem
Release, brechen die alten Pods.

- Mit Migration beim Start nie die Contract-Datei in dem Release liefern, das ihre Expand-Datei braucht.
- Mit einem Job auf einer einzelnen Datenbank `dbmigrate apply <expand id>` vor dem Rollout ausführen und
  `dbmigrate apply` danach.
- Unter Tenancy hält `dbmigrate apply --phase expand` vor der ersten Contract-Datei an; ein einfaches `apply` führt
  Contract-Dateien erst aus, wenn jeder Tenant seinen Expand-Head erreicht hat.

Siehe [migrations-v2.md](migrations-v2.md#einzelne-datenbank-erst-expand-dann-contract).

## Exit-Codes

`manage dbmigrate apply`, `down`, die Flotte und ein fehlgeschlagener Start enden mit einem Code pro Ergebnis. Dein
`main` muss `rustango::manage::exit_code(&*e)` zurückgeben, wie es ein generiertes Projekt tut; ein `main`, das
`ExitCode::FAILURE` zurückgibt, endet immer mit 1.

| Code | Bedeutung | Job |
|---|---|---|
| 0 | Alles angewendet. | Fertig. |
| 1 | Ein anderer Fehler: ein fehlgeschlagener Datenschritt, eine verlorene Verbindung. | Einige Male erneut versuchen, dann alarmieren. |
| 65 | Verweigert oder ungültige Eingabe: eine geänderte angewendete Datei, Drift, ein fehlendes Migrationsverzeichnis. Ein neuer Lauf ändert nichts. | Nicht erneut versuchen. Korrigieren und neu ausrollen. |
| 69 | Die Migrationssperre ging verloren, das Warten auf sie lief ab, oder ihr Halter hängt. | Erneut versuchen. |
| 75 | Mit offener Arbeit gestoppt: SIGTERM, `--max-duration`, `max_batches_per_run`. Der nächste Lauf setzt fort. | Erneut versuchen. |

Die Klassen sind Werte von `rustango::migrate::MigrateExit`; siehe [Exit-Codes](migrations-v2.md#exit-codes). Nach dem Upgrade auf 0.95.0 wendet der Job auch den Systemschritt `rustango_tenancy_role_managed` an; führe danach für jede Rolle, die deine Seeds nennen, `manage adopt-role <tenant> <name>` aus.

`backoffLimit` eines Jobs zählt jeden Fehlschlag gleich. Nutze eine `podFailurePolicy`, damit eine Verweigerung den Job
sofort scheitern lässt und die anderen Codes die Wiederholungen nutzen:

```yaml
apiVersion: batch/v1
kind: Job
metadata:
  name: migrate
  annotations:
    helm.sh/hook: pre-upgrade,pre-install
spec:
  backoffLimit: 6
  podFailurePolicy:
    rules:
      - action: FailJob
        onExitCodes: { operator: In, values: [65] }
  template:
    spec:
      restartPolicy: Never
      containers:
        - name: migrate
          image: registry.example.com/shop:1.4.0
          args: ["dbmigrate", "apply", "--max-duration", "900"]
          env:
            - name: DATABASE_URL
              valueFrom: { secretKeyRef: { name: shop-db-direct, key: url } }
```

`--max-duration` lässt einen langen Backfill sauber zwischen zwei Batches mit 75 anhalten, und der nächste Versuch setzt
ihn fort.

## PgBouncer

Die Migrationssperre ist eine Sitzungssperre (PostgreSQL-Advisory-Lock, MySQL `GET_LOCK`), und ein Lauf behält
Sitzungseinstellungen wie `statement_timeout`. PgBouncer im Transaction- oder Statement-Pooling gibt jede Transaktion an
eine andere Server-Verbindung, also hält beides nicht. Lass den Migrator direkt auf die Datenbank zeigen:

- Gib dem Job eine eigene `DATABASE_URL`, die an PgBouncer vorbeigeht, und starte die Pods mit `boot = "wait"`.
- Bei der Migration beim Start migrieren die Pods über ihre eigene URL; sie muss also direkt sein oder über PgBouncer im
  Session-Modus laufen.

## TCP-Keepalive

Ein Migrator, dessen Verbindung still stirbt (ein Knoten ist weg, ein NAT-Eintrag verfallen), behält seine Sperre auf dem
Server, bis der Server den toten Socket bemerkt. Wartende warten, solange sein Heartbeat frisch ist, und geben nach
`boot_stale_after_secs` auf. Lass den Server es früher merken:

- PostgreSQL: `tcp_keepalives_idle = 60`, `tcp_keepalives_interval = 10`, `tcp_keepalives_count = 6`.
- MySQL: ein kleineres `wait_timeout` für das Migrator-Login oder Keepalive-Sysctls auf dem Datenbank-Host.
- Load Balancer und Proxys zwischen Pod und Datenbank kappen untätige Verbindungen oft nach ein paar Minuten: setze ihr
  Idle-Timeout über die längste Einheit, die du ausführst.

## Statement-Timeouts

Eine Schema-Einheit läuft ohne Statement-Timeout (PostgreSQL `statement_timeout = 0`, MySQL `max_execution_time = 0`),
damit ein Standard der Rolle oder der Datenbank keinen langen Indexaufbau abbricht. Das Statement eines Datenschritts
läuft höchstens 300 s; teile ihn in Batches, wenn er länger braucht. Jede Einheit wartet höchstens
`[migrate] table_lock_timeout_secs` (5 s) auf eine Tabellensperre, dann stoppt der Lauf und der nächste setzt fort.
Siehe [migrations-v2.md](migrations-v2.md#statement-timeouts).

## Rollouts über eine Flotte

Unter Tenancy migriert ein Lauf die Registry und dann jeden Tenant, unter einer Flotten-Sperre.

- `dbmigrate apply --parallel K` migriert K Tenants gleichzeitig; beim Start `[migrate] fleet_parallel`. Jeder laufende
  Tenant hält etwa drei Verbindungen; plane die Datenbank danach.
- `--canary a,b` (beim Start: `fleet_canaries`) migriert diese Tenants zuerst; ein Fehler dort stoppt die Flotte.
- `--max-failures N` und `--fail-fast` begrenzen, wie weit sich ein schlechtes Release ausbreitet.
- Ein fehlgeschlagener Tenant antwortet mit 503, bis ein Lauf ihn anwendet; die anderen bedienen.
- Ein getöteter Lauf lässt seinen Flotten-Eintrag auf `running`. Der nächste Lauf mit demselben Plan setzt ihn fort;
  fertige Tenants bleiben fertig.

Eine Flotte vieler Tenants passt selten in eine Rollout-Frist. Führe sie als Job aus und die Pods mit `boot = "wait"`.

## Schreibgeschützte Dateisysteme

Der Start legt kein Verzeichnis an und schreibt nichts neben das Binary, daher funktioniert
`readOnlyRootFilesystem: true`. Liefere die Migrationsdateien im Image mit oder bette sie mit `embed_migrations!` ein und
führe sie mit `migrate_embedded_v2` aus ([migrations-v2.md](migrations-v2.md#einbetten)). Fehlt das
Migrationsverzeichnis, während die Datenbank einen Engine-v2-Ledger hat, verweigert der Start mit 65, statt Engine v1
auszuführen. SQLite braucht ein beschreibbares Volume für die Datenbank, ihre Sperrdateien und ihre Heartbeat-Datei.
