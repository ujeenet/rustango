# Horarios

Hay trabajo que debe ocurrir a horas fijas: un informe cada mañana, una limpieza cada 15 minutos, una factura el primer día
del mes. Un **horario** es una fila en tu base de datos que dice «inicia este trabajo a estas horas». La crate complementaria
`rustango-schedules` lee esas filas e inicia los trabajos. También te da páginas en el admin para verlos y cambiarlos.

Piensa en un despertador. El **trabajo** es lo que haces cuando suena. El **worker** es la persona que se levanta. El
**horario** es la hora que marcaste. Esta crate es el reloj. (No tiene botón de «cinco minutos más». Lo hemos comprobado.)

> **¿Un término nuevo aquí?** *expresión cron*, *zona horaria*, *payload*, *cola de jobs*, *worker* — ver el
> [glosario](glossary.md).

> **Fuente:** la crate [`rustango-schedules`](https://github.com/ujeenet/rustango/tree/main/crates/rustango-schedules)
> (`Schedules`, `Schedule`, `Draft`, `Error`).
>
> **Versión ejecutable:** el código de abajo viene de la
> [app de ejemplo](https://github.com/ujeenet/rustango/tree/main/crates/rustango-schedules/examples/app). No necesita un
> servidor de base de datos: crea un archivo SQLite.

## Tabla de contenidos

- [Primero, cuatro palabras](#primero-cuatro-palabras)
- [Cuándo usarlo y cuándo no](#cuándo-usarlo-y-cuándo-no)
- [Configurarlo](#configurarlo)
- [Probar la app de ejemplo](#probar-la-app-de-ejemplo)
- [Elegir una hora](#elegir-una-hora)
- [Zonas horarias y cambios de hora](#zonas-horarias-y-cambios-de-hora)
- [Quién manda en qué: el código y el admin](#quién-manda-en-qué-el-código-y-el-admin)
- [Las páginas del admin](#las-páginas-del-admin)
- [¿Cuándo se ejecutó?](#cuándo-se-ejecutó)
- [Ejecutar ahora](#ejecutar-ahora)
- [Ejecuciones perdidas](#ejecuciones-perdidas)
- [Permisos](#permisos)
- [El registro de auditoría](#el-registro-de-auditoría)
- [Servidores web y workers](#servidores-web-y-workers)
- [Varios tenants](#varios-tenants)
- [Cambiar horarios desde tu código](#cambiar-horarios-desde-tu-código)
- [Opciones](#opciones)
- [Errores y qué hacer](#errores-y-qué-hacer)

---

## Primero, cuatro palabras

- **Tarea (task)** — un trabajo que un horario puede iniciar. Es un [trabajo](jobs.md) normal de rustango. Tu código hace la
  lista de tareas, así que nadie puede iniciar otra cosa desde el admin.
- **Payload** — los datos de entrada del trabajo, escritos en JSON. Por ejemplo `{"to": "team@example.com", "top": 10}`.
- **Expresión cron** — cinco campos pequeños que describen una hora que se repite. `0 7 * * 1-5` significa «07:00, de lunes a
  viernes». No hace falta aprenderlo: el admin tiene también opciones sencillas.
- **Zona horaria** — el nombre de un lugar cuyo reloj quieres usar, como `Europe/Berlin`. «07:00» no dice nada hasta que dices
  dónde.

---

## Cuándo usarlo y cuándo no

**Úsalo cuando**

- un trabajo debe ejecutarse una y otra vez: cada 15 minutos, cada noche, cada lunes;
- tienes varios servidores y cada ejecución debe empezar una sola vez;
- las personas deben poder ver, pausar o cambiar las horas sin publicar una versión nueva.

**Usa otra cosa cuando**

| Quieres | Usa |
|---|---|
| Ejecutar un trabajo una vez, ahora o más tarde | `dispatch` o `dispatch_at` de la [cola de trabajos](jobs.md#trabajos-retrasados-cancelables-y-únicos) |
| Hacer algo más de una vez por minuto | Un bucle propio: el horario más corto es de 60 segundos |
| Empezar en el segundo exacto | Nada de aquí. Un trabajo empieza cuando un worker está libre, un poco después de su hora |
| Una tarea dentro de cada servidor, como vaciar una caché en memoria | `Cli::scheduler`, mira [trabajos](jobs.md#ejecutar-los-workers-cli--producción) |

Los horarios necesitan la cola de trabajos que vive en la base de datos (`DatabaseJobQueue`). La cola en memoria no sirve.

---

## Configurarlo

### 1. Añadir la crate

```toml
[dependencies]
rustango-schedules = { version = "0.1", features = ["sqlite", "admin-staff"] }
```

Elige la base de datos de tu app y las páginas que quieras:

| Feature | Qué añade |
|---|---|
| `postgres`, `mysql`, `sqlite` | La base de datos. Elige la misma que tu app |
| `admin` | Las páginas en el admin |
| `admin-staff` | Las páginas, y además acceso para personal que no es superusuario |
| `tenancy` | Horarios para cada tenant |

Ninguna feature está activa por defecto.

### 2. Escribir los trabajos

Un trabajo es un struct con los datos de entrada y una función `run` con el trabajo:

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

### 3. Decir qué se puede ejecutar y cuándo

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

`task` pone un trabajo en la lista de trabajos permitidos. `seed` declara un horario: una **clave** (su nombre fijo), una hora
y el payload. No necesitas seeds: puedes solo listar tareas y crear todos los horarios en el admin.

### 4. Instalarlos en la cola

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

Registra cada trabajo en la cola **y** ponlo en la lista con `task`. La cola sabe cómo ejecutarlo. La lista dice que un horario
puede iniciarlo.

### 5. Dar la función a tu app

```rust
Cli::new()
    .migrations_dir(MIGRATIONS)
    .jobs(queue)
    .nest_with("/admin", admin)
    .run()
    .await
```

Un proyecto normal no necesita `migrations_dir`: la carpeta por defecto es `migrations`. `admin` construye el
[admin](admin.md#montarlo) como siempre. Las páginas de horarios aparecen en él solas.

### 6. Crear las tablas

```bash
cargo run -- schedules sync     # escribe las migraciones de la crate en sched/migrations
cargo run -- dbmigrate apply    # crea las tablas
```

Haz commit de los archivos nuevos. Ejecuta `schedules sync` otra vez cada vez que actualices la crate. Si tus migraciones no
están en `migrations`, di la carpeta: `schedules sync ruta/a/migrations`.

Las tablas necesitan el [motor de migraciones v2](migrations-v2.md). En un proyecto con el motor v1, el comando te dice que
ejecutes antes `dbmigrate adopt`.

---

## Probar la app de ejemplo

Descarga el código fuente de rustango y después:

```bash
cd crates/rustango-schedules
cargo run --example app --features sqlite,admin-staff -- dbmigrate apply
cargo run --example app --features sqlite,admin-staff -- create-admin root --superuser
cargo run --example app --features sqlite,admin-staff -- runserver
```

Abre <http://localhost:8080/admin>, entra como `root` y haz clic en **Schedules**. Pulsa **Run now** en `clean-up` y mira la
terminal: el trabajo escribe una línea.

Para PostgreSQL o MySQL, cambia la feature y define `DATABASE_URL`:

```bash
export DATABASE_URL=postgres://user:password@localhost:5432/demo
cargo run --example app --features postgres,admin-staff -- dbmigrate apply
```

---

## Elegir una hora

Hay dos tipos de hora.

**Un intervalo** se repite tras una duración fija: `Schedule::every(Duration::from_secs(15 * 60))`. Sigue una rejilla fija, no
el momento en que arrancaste la app. Cada 15 minutos significa :00, :15, :30 y :45. La rejilla empieza el 1970-01-01 a las
00:00 UTC, así que «cada 24 horas» significa medianoche UTC. Un intervalo dura entre 60 segundos y 366 días.

**Una expresión cron** dice las horas: `Schedule::cron("0 7 * * 1-5")`. Lee sus cinco campos de izquierda a derecha:

```text
┌───────── minuto             0-59
│ ┌─────── hora               0-23
│ │ ┌───── día del mes        1-31
│ │ │ ┌─── mes                1-12
│ │ │ │ ┌─ día de la semana   0-6, 0 es domingo (7 también es domingo)
0 7 * * 1-5
```

`*` significa «cada». `1-5` es un rango, `1,15` es una lista y `*/10` significa «cada diez».

| Expresión | Cuándo |
|---|---|
| `0 3 * * *` | Cada día a las 03:00 |
| `*/10 * * * *` | Cada 10 minutos |
| `0 7 * * 1-5` | De lunes a viernes a las 07:00 |
| `30 9 1 * *` | El primer día de cada mes a las 09:30 |
| `0 0 1 1 *` | El 1 de enero a medianoche |
| `0 3 31 * *` | El día 31 a las 03:00. Los meses sin día 31 se saltan |

**Una trampa:** si pones un día del mes y también un día de la semana, el horario se ejecuta cuando **uno de los dos** encaja.
`0 3 1 * 1` se ejecuta el día 1 y todos los lunes.

**En el admin** eliges una de cinco opciones y rellenas el resto. La página escribe la expresión por ti:

| Opción | Rellenas |
|---|---|
| Every so often (cada cierto tiempo) | Un número, y minutos, horas o días |
| Every day (cada día) | Hora, zona horaria |
| Every week (cada semana) | Día, hora, zona horaria |
| Every month (cada mes) | Día 1 a 31, hora, zona horaria |
| Cron expression (expresión cron) | Los cinco campos, zona horaria |

El botón **Preview** muestra las próximas cinco ejecuciones antes de guardar. Úsalo. Sale más barato que esperar hasta las 3
de la madrugada.

---

## Zonas horarias y cambios de hora

Una expresión cron se lee en UTC si no dices una zona: `.zone("Europe/Berlin")`. Usa nombres como `Europe/Berlin` o
`America/New_York`. El admin muestra cada hora en la zona del horario, con UTC al lado. Un intervalo no tiene zona, porque 15
minutos son 15 minutos en todas partes.

Muchos lugares cambian la hora dos veces al año. Una noche falta una hora. Otra noche, una hora ocurre dos veces. Esto es lo
que hace tu horario, con Berlín en 2026 como ejemplo:

| Horario | La hora que falta (29 de marzo, de 02:00 a 03:00) | La hora doble (25 de octubre, de 02:00 a 03:00) |
|---|---|---|
| Dice sus horas: `30 2 * * *` | Se ejecuta a las 03:00, el siguiente minuto que existe | Se ejecuta una vez, la primera |
| `*` como hora: `*/30 * * * *` | Sigue el tiempo real: cada 30 minutos, sin hueco | Sigue el tiempo real: cada 30 minutos |
| Un intervalo | Sigue el tiempo real | Sigue el tiempo real |

Así que un trabajo nocturno se ejecuta una vez cada noche, también en esas dos noches.

---

## Quién manda en qué: el código y el admin

| | Código | Admin |
|---|---|---|
| Qué trabajos se pueden ejecutar | sí | no, elige de la lista |
| Qué hace un trabajo | sí | no |
| Hora, zona, nombre y payload de un seed | la primera versión | sí |
| Encendido o apagado | no, un seed empieza encendido | sí |
| Horarios que no están en el código | con `Schedules::create` | sí |
| La clave | sí, en un seed | solo al crearlo, después es fija |

Un seed sigue al código: cámbialo, despliega, y su fila cambia también. Eso termina cuando alguien edita el horario en el
admin. Desde ese momento gana el admin, y la página muestra **Differs from code**. **Reset to code** recupera la versión del
código. Encender o apagar un horario no es una edición, así que el próximo despliegue no toca el interruptor.

**Para cambiar el nombre de una clave**, deja la antigua al lado. Sin esto tendrás un segundo horario:

```rust
let renamed = Schedules::new()
    .task::<SendDigest>()
    .seed("weekly-digest", Schedule::cron("0 7 * * 1"), &digest)
    .renamed_from("digest");
```

**Para quitar un seed**, bórralo del código, despliega y después borra el horario en el admin. Quitar solo el código no lo
para: la fila se queda y sigue ejecutándose. Mientras el código declare un horario, el admin no lo borra, porque el próximo
arranque lo traería de vuelta.

---

## Las páginas del admin

[![La lista de horarios: nombre, estado, cada cuánto se ejecuta, la próxima ejecución y la última](../img/schedules-list.png)](../img/schedules-list.png)

La lista muestra cada horario con un estado:

| Estado | Qué significa | Qué hacer |
|---|---|---|
| **On** (encendido) | Se ejecuta según lo previsto | Nada |
| **Off** (apagado) | Alguien lo apagó | Enciéndelo cuando lo necesites |
| **Late** (tarde) | Su hora pasó hace más de 5 minutos y nada lo inició | Comprueba que los workers funcionan |
| **Failed** (fallido) | Su último trabajo falló del todo, o no se puede leer su payload o su hora | Ábrelo y lee el error |
| **Task missing** (falta la tarea) | El código no tiene su trabajo en la lista | Añade el trabajo con `task`, o borra el horario |

Abre un horario para ver por qué tiene ese estado, sus próximas cinco ejecuciones, su último trabajo, su payload y su
historial.

[![Un horario: su estado, las próximas cinco ejecuciones, el trabajo con su payload y el historial](../img/schedules-detail.png)](../img/schedules-detail.png)

---

## ¿Cuándo se ejecutó?

Las últimas ejecuciones de una programación solo están descritas en inglés por
ahora: [When did it run?](https://github.com/ujeenet/rustango/blob/main/docs/schedules.md#when-did-it-run)

---

## Ejecutar ahora

**Run now** inicia el trabajo una vez, al momento. También funciona con el horario apagado. La próxima ejecución prevista no se
mueve.

Un doble clic inicia un solo trabajo. La página recuerda cuántos trabajos ha visto, y el segundo clic se rechaza con «This
schedule started since you looked» (empezó después de que miraras).

El trabajo nuevo espera en la cola como cualquier otro. Si no hay workers en marcha, espera.

---

## Ejecuciones perdidas

Tus servidores estuvieron apagados un rato. ¿Qué pasa con las ejecuciones de ese tiempo?

- **Menos de un periodo tarde:** el trabajo empieza igualmente, en cuanto vuelve un worker. Un trabajo diario de las 03:00
  empieza a las 03:40 si el servidor faltó 40 minutos.
- **Más de un periodo tarde:** la ejecución antigua se salta. Después de tres días, el informe de ayer no ayuda a nadie. La
  próxima ocurre a su hora normal.
- **Con `catch_up(true)`:** empieza **una vez** en cuanto puede y después sigue normal. Nunca inicia un trabajo por cada
  ejecución perdida. En el admin es **Run once when late**.

**Dos cosas más:**

- Un horario no espera a que termine su último trabajo. Si un trabajo tarda 20 minutos y empieza cada 15, habrá dos a la vez.
- Cada periodo *inicia* un trabajo. La cola puede ejecutarlo otra vez tras un error o una caída, como cualquier
  [trabajo](jobs.md#reintentos-y-backoff). Escribe los trabajos para que una segunda ejecución no haga daño.

---

## Permisos

Un superusuario puede hacer todo. Las demás personas necesitan estos permisos, que das con un rol. Antes del punto va la
tabla:

| Permiso | Qué permite |
|---|---|
| `sched_schedule.view` | Ver la lista y cada horario. Hace falta para todas las páginas |
| `sched_schedule.view_payload` | Ver el payload y el texto de un error (puede citar el payload) |
| `sched_schedule.change` | Cambiar nombre y hora, encender y apagar |
| `sched_schedule.edit_task` | Cambiar el trabajo y su payload |
| `sched_schedule.run` | Ejecutar ahora |
| `sched_schedule.delete` | Borrar un horario que el código no declara |
| `sched_schedule.add` **y** `edit_task` | Añadir un horario |
| `change` **y** `edit_task` | Volver a la versión del código |

`edit_task` está separado a propósito. Quien puede mover un informe de las 7:00 a las 8:00 no debería decidir también quién lo
recibe.

Con la feature `admin-staff` puedes crear un rol así:

```bash
cargo run -- create-admin-role operators --perm auth.access_admin \
  --perm sched_schedule.view --perm sched_schedule.run
cargo run -- create-admin alice --role operators
```

Un usuario sin `view` no ve las páginas. En un admin de solo lectura nadie puede cambiar ni ejecutar nada aquí.

**El payload se guarda como texto sin cifrar.** No pongas en él una contraseña ni una clave secreta. Un
[trabajo sellado](jobs.md#la-cola-persistente-producción) (con el payload cifrado) no puede ser una tarea: tu app no compila.

---

## El registro de auditoría

Cada acción escribe una fila en el [registro de auditoría](admin.md#registro-de-auditoría), en la misma transacción que el
cambio. Así no hay cambio sin fila, ni fila sin cambio.

| Acción | Fila |
|---|---|
| Añadir, borrar | `create`, `delete`, con los valores |
| Editar, encender o apagar | `update`, con lo que cambió |
| Volver a la versión del código | una acción llamada `reset_to_code` |
| Ejecutar ahora | una acción llamada `run_now`, con el id del trabajo |

El payload está oculto en el registro. Los seeds no escriben filas, porque no los hizo ninguna persona. La página del horario
muestra sus últimas 10 filas a quien puede leer el registro de auditoría.

Las filas que escriben los *trabajos* también tienen un origen: `schedule:morning-digest` cuando el reloj inició el trabajo, y
la persona cuando alguien pulsó **Run now**.

---

## Servidores web y workers

No hay que arrancar ningún proceso extra. `runserver` arranca los workers, y uno de ellos lleva el reloj: un pequeño trabajo en
espera que inicia lo que toca y después pone en la cola el siguiente reloj. La base de datos se asegura de que solo vale un
reloj, así que diez servidores siguen iniciando cada ejecución una sola vez.

También puedes llevar el trabajo a su propio proceso:

```bash
cargo run -- run-workers    # trabajos y horarios, sin páginas web
```

Mira [`run-workers`](jobs.md#run-workers-el-mismo-binario-sin-http). Actualiza todos los servidores con poco tiempo entre
ellos. Si un servidor antiguo aún no conoce un trabajo nuevo, esa ejecución se pierde y la página muestra **Task missing** hasta
la siguiente.

---

## Varios tenants

Con [tenancy](tenancy.md), cada tenant tiene sus propios horarios, su propio reloj y sus propias páginas en su propio admin. No
se comparte nada y no se escribe nada en el registry. Usa `install_tenant` y activa la feature `tenancy`:

```rust
let jobs = TenantJobs::new();
jobs.register::<SendDigest>().await;
jobs.register::<CleanUp>().await;
schedules().install_tenant(&jobs).await?;

Cli::new().tenancy().tenant_jobs(jobs).run().await
```

Cada tenant recibe los seeds, también uno que crees el mes que viene. Los permisos vienen de los
[roles propios del tenant](auth-backends.md#permisos-require_perm).

**Mil tenants a las 03:00** son mil trabajos a las 03:00. Repártelos:

```rust
let nightly = Schedule::cron("0 3 * * *").spread(Duration::from_secs(3600));
```

Ahora cada tenant tiene su propio momento fijo entre las 03:00 y las 04:00. Es el mismo cada noche.

A un tenant tranquilo se le mira menos a menudo. Un cambio hecho en otro servidor puede tardar hasta 5 minutos en contar. Mira
[cómo encuentran los workers a los tenants](jobs.md#cómo-encuentran-los-workers-a-los-tenants).

---

## Cambiar horarios desde tu código

Las páginas del admin usan funciones que tú también puedes llamar. `Home` dice a qué base de datos te refieres. Dentro de un
handler, toma la cola de `Extension<Arc<DatabaseJobQueue>>`:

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

Hay `create`, `update`, `set_enabled`, `reset`, `delete` y `run_now`. Cada una escribe su fila de auditoría. No preguntan por
los permisos: eso lo debe hacer tu handler. No escribas tú en la tabla, porque el reloj no se enteraría.

---

## Opciones

**En un horario:**

| Llamada | Por defecto | Qué hace |
|---|---|---|
| `Schedule::every(duration)` | | Un intervalo, de 60 segundos a 366 días, segundos enteros |
| `Schedule::cron(text)` | | Una expresión cron de cinco campos |
| `.zone(name)` | `UTC` | La zona horaria de una expresión cron |
| `.catch_up(true)` | `false` | Iniciar una vez cuando va más de un periodo tarde |
| `.spread(duration)` | nada | Cada tenant empieza en su propio momento dentro de este tiempo, como mucho 366 días. Sin tenants no tiene efecto |

**En `Schedules`:**

| Llamada | Qué hace |
|---|---|
| `.task::<T>()` | Un horario puede iniciar el trabajo `T` |
| `.seed(key, schedule, &payload)` | Declarar un horario |
| `.renamed_from(old_key)` | El último seed tenía antes esta clave |
| `.install(&queue)` | Usarlos en la única base de datos de la app |
| `.install_tenant(&jobs)` | Usarlos para cada tenant. Llámalo antes de que arranquen los workers |

Una clave tiene de 1 a 100 caracteres: `a-z`, `0-9`, `.`, `_` y `-`.

---

## Errores y qué hacer

**Al arrancar la app, o desde tu código** (`rustango_schedules::Error`):

| Error | Por qué | Qué hacer |
|---|---|---|
| `NoDatabase` | La cola es la de memoria | Usa `DatabaseJobQueue` |
| `Schedule(…)` | La hora está mal | Mira la tabla siguiente |
| `UnknownTask` | El trabajo no está en la lista | Añade `.task::<YourJob>()` |
| `Payload` | El JSON no encaja con el struct del trabajo | Corrige el campo que dice el mensaje |
| `Key` | La clave tiene otros caracteres o es muy larga | Usa `a-z`, `0-9`, `.`, `_`, `-`, como mucho 100 |
| `Taken` | Otro horario tiene esta clave | Elige otra clave |
| `NotFound` | El horario fue borrado | Vuelve a la lista |
| `Seeded` | El código lo declara, así que no se puede borrar | Apágalo, o quita antes el seed |
| `NotSeeded` | «Reset to code», pero el código no tiene ese seed | Edita el horario a mano |
| `AlreadyStarted` | Otro inicio llegó antes: un doble clic, o el reloj | Mira la página otra vez y decide |
| `Refused` | La cola no conoce el trabajo | Añade `queue.register::<YourJob>()` |
| `Setup` | Un error en las declaraciones, como dos seeds con una clave; o los horarios no están instalados en esta base de datos | Lee el mensaje: nombra el seed o el paso que falta |
| `Store` | La base de datos dijo que no. A menudo faltan las tablas | Ejecuta `schedules sync` y después `dbmigrate apply` |

**Una hora incorrecta** (`ScheduleError`):

| Error | Por qué | Qué hacer |
|---|---|---|
| `Interval` | Menos de 60 segundos o más de 366 días | Elige una duración intermedia |
| `Fraction` | Una parte de un segundo, como 90,5 segundos | Usa segundos enteros |
| `Spread` | Más de 366 días, o una parte de un segundo | Usa un número menor y entero |
| `Cron` | No se puede leer la expresión | Comprueba que tiene cinco campos; el mensaje dice el problema |
| `Zone` | Esa zona horaria no existe | Usa un nombre como `Europe/Berlin` |
| `Never` | La fecha no existe, como `0 0 30 2 *` (30 de febrero) | Elige una fecha real |

**En las páginas:**

| Ves | Por qué | Qué hacer |
|---|---|---|
| «You need the permission …» (403) | Tu rol no tiene ese permiso | Pide a un admin el permiso que se nombra |
| «This server runs no schedules for this database» (503) | La app nunca llamó a `install`, o a `install_tenant` con tenants | Haz el paso 4 de [Configurarlo](#configurarlo) |
| «The database refused this» (500) | A menudo faltan las tablas | Lee el log; ejecuta `schedules sync` y después `dbmigrate apply` |
| «The stored payload does not fit …» | El struct del trabajo cambió después de guardar el horario | Edita el payload, o da al campo nuevo un valor por defecto con `#[serde(default)]` |
| Un cuadro amarillo, «1 schedule is late» | Nada inició lo que tocaba | Arranca los workers: `runserver` o `run-workers` |

## Véase también

- [Trabajos en segundo plano](jobs.md): cómo un trabajo se ejecuta, se reintenta y falla
- [El admin](admin.md): accesos, personal y el registro de auditoría
- [Crates complementarias recomendadas](addon-crates.md)
