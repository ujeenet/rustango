# Desplegar en Kubernetes

Esta página explica cómo ejecutar una app rustango en Kubernetes con el motor de migraciones v2: quién migra, qué ven
las sondas y cómo lee un Job los códigos de salida. Lo que se describe aquí lo cubre una suite de tests que lanza
réplicas reales contra PostgreSQL, MySQL y SQLite: varias réplicas que arrancan a la vez, la que migra matada o parada
a mitad de un batch, el modo `wait`, y una flota de 20 tenants cuyo arranque se mata a medio camino.

## Quién ejecuta las migraciones

Hay tres formas. Elija una por despliegue.

| Forma | Cómo | Encaja con |
|---|---|---|
| Migración al arrancar | `[migrate] boot = "migrate"` (por defecto). Cada pod ejecuta `runserver`; uno toma el bloqueo de migración y migra, los demás esperan. | Apps pequeñas, un Deployment, migraciones que terminan mucho antes del plazo del despliegue. |
| Job | Un Job previo al despliegue (un hook `pre-upgrade` de Helm, un hook `PreSync` de Argo CD o un paso del pipeline) ejecuta `manage dbmigrate apply`. Los pods corren con `boot = "wait"`. | La mayoría de las apps en producción. Pasos de datos largos, una flota de tenants, o un login de migración distinto del de la app. |
| initContainer | Cada pod ejecuta `manage dbmigrate apply` en un initContainer y luego la app con `boot = "wait"` u `"off"`. | Cuando no hay hook. Cada pod nuevo repite la ejecución; todos menos uno no tienen nada que hacer. |

El Job necesita una sesión propia: fije [`[migrate] database_url`](migrations-v2.md#ajustes-de-migrate) cuando la app se conecta por un pooler en modo transacción. Un proyecto del motor v1 cambia primero: vea
[Pasar del motor v1 al v2](migrations-v2-switch.md).

Con la migración al arrancar, un pod que pierde la carrera por el bloqueo espera mientras el latido del dueño sea
reciente. Si se mata al dueño, un pod que espera toma la ejecución y la reanuda desde la unidad donde se quedó. Ningún
batch corre dos veces.

## Modos de arranque

`[migrate] boot` en `config/default.toml` (o `RUSTANGO__MIGRATE__BOOT`) dice a `runserver` qué hacer:

| Modo | Qué hace el arranque |
|---|---|
| `"migrate"` | Aplica las migraciones pendientes y luego abre. |
| `"wait"` | Nunca migra. Responde 200 en `/health` y 503 en `/ready` hasta que la base tenga todas las migraciones de este binario, y luego abre. También espera a cada base configurada a la que apunta un archivo `database` y, con tenancy, al registro y a cada tenant. |
| `"off"` | Ni migra ni espera. |

```toml
[migrate]
engine = "v2"                # si falta el directorio de migraciones, el arranque se niega en vez de usar el motor v1
boot = "wait"
boot_stale_after_secs = 120  # quien espera abandona a un dueño con un latido más antiguo
fleet_parallel = 4           # tenancy: tenants migrados a la vez al arrancar
```

Los detalles están en [manage.md](manage.md#runserver--run-server), el lado del motor en
[migrations-v2.md](migrations-v2.md#modos-de-arranque).

## Sondas

Un servidor con motor v2 escucha antes de migrar. Hasta que termina el arranque, `/health` responde 200, y `/ready` y
cualquier otra ruta responden 503 con `Retry-After`. `Cli::with_health()` monta las dos.

- **Liveness:** `/health`. Sigue en 200 mientras el pod migra o espera, así que una migración larga nunca se reinicia.
- **Readiness:** `/ready`. El Service no manda tráfico a un pod que todavía migra o espera.
- **Startup:** no hace falta para las migraciones, porque `/health` responde desde el principio.

```yaml
livenessProbe:
  httpGet: { path: /health, port: 8080 }
  periodSeconds: 10
readinessProbe:
  httpGet: { path: /ready, port: 8080 }
  periodSeconds: 5
```

Un pod que solo ejecuta `run-workers` no tiene puerto web. Arráncalo con `--probe-addr 0.0.0.0:8081` y sondea ese
puerto igual: ver [Sondas para `run-workers`](jobs.md#sondas-para-run-workers).

Un despliegue espera a `/ready`. Si las migraciones pueden durar más que `progressDeadlineSeconds` del Deployment
(600 s por defecto), súbalo, o Kubernetes marca el despliegue como fallido mientras el pod sigue trabajando.
`helm upgrade --wait` tiene su propio `--timeout` (5 min por defecto). Un Job como hook pre-upgrade corre antes de que
empiece ese reloj: otra razón para llevar las migraciones largas a un Job.

Con SIGTERM el servidor deja de aceptar, da `[server] shutdown_timeout_secs` (20 s) a las peticiones abiertas y termina.
Manténgalo por debajo de `terminationGracePeriodSeconds` (30 s).

## Expand, luego contract

Un despliegue gradual hace convivir pods viejos y nuevos. Por eso una versión que cambia una columna trae dos archivos:
un archivo `expand` con el que el código viejo puede vivir (añadir la columna nueva, rellenarla) y un archivo `contract`
que quita lo que solo usaba el código viejo. Entregue el archivo contract una versión después, cuando no quede ningún
pod viejo.

La migración al arrancar no sabe qué versión ejecutan sus pods viejos. El primer pod nuevo aplica todos los archivos
pendientes, contract incluidos, mientras los pods viejos siguen sirviendo. Si los dos archivos van en la misma versión,
los pods viejos se rompen.

- Con migración al arrancar, nunca entregue el archivo contract en la versión que necesita su archivo expand.
- Con un Job sobre una sola base, ejecute `dbmigrate apply <expand id>` antes del despliegue y `dbmigrate apply` después.
- Con tenancy, `dbmigrate apply --phase expand` para antes del primer archivo contract; un `apply` simple ejecuta los
  archivos contract solo cuando cada tenant llegó a su cabeza expand.

Vea [migrations-v2.md](migrations-v2.md#base-de-datos-única-primero-expand-luego-contract).

## Códigos de salida

`manage dbmigrate apply`, `down`, la flota y un arranque que falla terminan con un código por resultado. Su `main` debe
devolver `rustango::manage::exit_code(&*e)`, como hace un proyecto generado; un `main` que devuelve
`ExitCode::FAILURE` termina siempre con 1.

| Código | Significado | Job |
|---|---|---|
| 0 | Todo aplicado. | Hecho. |
| 1 | Otro error: un paso de datos que falló, una conexión perdida. | Reintentar unas veces y luego avisar. |
| 65 | Rechazado o entrada no válida: un archivo aplicado editado, deriva, un directorio de migraciones que falta. Repetir no cambia nada. | No reintentar. Corregir y volver a desplegar. |
| 69 | Se perdió el bloqueo de migración, la espera expiró, o su dueño está colgado. | Reintentar. |
| 75 | Parado con trabajo pendiente: SIGTERM, `--max-duration`, `max_batches_per_run`. La siguiente ejecución reanuda. | Reintentar. |

Las clases son valores de `rustango::migrate::MigrateExit`; vea [Códigos de salida](migrations-v2.md#códigos-de-salida). Tras actualizar a 0.95.0, el Job aplica también el paso del sistema `rustango_tenancy_role_managed`; ejecute después `manage adopt-role <tenant> <name>` para cada rol que nombran sus seeds.

El `backoffLimit` de un Job cuenta igual cada fallo. Use una `podFailurePolicy` para que un rechazo haga fallar el Job
enseguida y los demás códigos usen los reintentos:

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

`--max-duration` hace que un backfill largo pare limpio entre dos batches con 75, y el siguiente intento lo reanuda.

## PgBouncer

El bloqueo de migración es un bloqueo de sesión (advisory lock de PostgreSQL, `GET_LOCK` de MySQL), y una ejecución
mantiene ajustes de sesión como `statement_timeout`. PgBouncer en modo transaction o statement da cada transacción a otra
conexión del servidor, así que ninguno de los dos se sostiene. Apunte el migrador directamente a la base:

- Dé al Job su propia `DATABASE_URL` que no pase por PgBouncer, y arranque los pods con `boot = "wait"`.
- Con la migración al arrancar, los pods migran por su propia URL: debe ser directa o pasar por PgBouncer en modo
  session.

## Keepalive TCP

Un migrador cuya conexión muere en silencio (un nodo que desaparece, una entrada NAT caducada) conserva su bloqueo en el
servidor hasta que el servidor nota el socket muerto. Quienes esperan siguen esperando mientras su latido sea reciente
y abandonan tras `boot_stale_after_secs`. Haga que el servidor lo note antes:

- PostgreSQL: `tcp_keepalives_idle = 60`, `tcp_keepalives_interval = 10`, `tcp_keepalives_count = 6`.
- MySQL: un `wait_timeout` más bajo para el login de migración, o sysctls de keepalive en el host de la base.
- Los balanceadores y proxys entre el pod y la base suelen cortar conexiones inactivas a los pocos minutos: ponga su
  timeout de inactividad por encima de la unidad más larga que ejecute.

## Timeouts de sentencias

Una unidad de esquema corre sin timeout de sentencia (PostgreSQL `statement_timeout = 0`, MySQL `max_execution_time = 0`),
para que un valor por defecto del rol o de la base no mate la creación de un índice largo. La sentencia de un paso de
datos corre como mucho 300 s; divídalo en batches si necesita más. Cada unidad espera como mucho
`[migrate] table_lock_timeout_secs` (5 s) un bloqueo de tabla; luego la ejecución para y la siguiente reanuda.
Vea [migrations-v2.md](migrations-v2.md#timeouts-de-sentencias).

## Despliegues en una flota

Con tenancy, una ejecución migra el registro y luego cada tenant, bajo un solo bloqueo de flota.

- `dbmigrate apply --parallel K` migra K tenants a la vez; al arrancar, `[migrate] fleet_parallel`. Cada tenant en curso
  usa unas tres conexiones: dimensione la base para ello.
- `--canary a,b` (al arrancar: `fleet_canaries`) migra esos tenants primero; un fallo en ellos detiene la flota.
- `--max-failures N` y `--fail-fast` limitan hasta dónde llega una mala versión.
- Un tenant que falló responde 503 hasta que una ejecución lo aplique; los demás sirven.
- Una ejecución matada deja su registro de flota en `running`. La siguiente con el mismo plan la reanuda; los tenants
  terminados siguen terminados.

Una flota de muchos tenants rara vez cabe en el plazo de un despliegue. Ejecútela como Job y los pods con
`boot = "wait"`.

## Sistemas de archivos de solo lectura

El arranque no crea directorios ni escribe nada junto al binario, así que `readOnlyRootFilesystem: true` funciona.
Entregue los archivos de migración en la imagen, o incrústelos con `embed_migrations!` y ejecútelos con
`migrate_embedded_v2` ([migrations-v2.md](migrations-v2.md#embeber)). Si falta el directorio de migraciones mientras la
base tiene un ledger del motor v2, el arranque se niega con 65 en vez de usar el motor v1. SQLite necesita un volumen
con escritura para la base, sus archivos de bloqueo y su archivo de latido.
