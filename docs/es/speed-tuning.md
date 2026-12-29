# Hacer Rustango rápido en axum

Primero la buena noticia: una aplicación Rustango es rápida desde el inicio. No
necesita ajustar nada para atender decenas de miles de peticiones por segundo.

Esta página es para el día en que quiera más. Muestra los pocos ajustes que de
verdad importan, qué da cada uno y cómo medirlo usted mismo. Spoiler: casi
siempre el límite es la base de datos, no su código Rust.

> **¿Un término nuevo?** *pool*, *middleware*, *capa*: vea el
> [glosario](glossary.md). Las cifras junto a otros frameworks están en
> [Benchmarks](benchmarks.md).

## Tabla de contenidos

- [Primero, medir](#primero-medir)
- [El allocator: mimalloc](#el-allocator-mimalloc)
- [El pool: cuando el límite es la base de datos](#el-pool-cuando-el-límite-es-la-base-de-datos)
- [Pregunta una vez, no en un bucle](#pregunta-una-vez-no-en-un-bucle)
- [Threads workers](#threads-workers)
- [SQLite para desarrollo](#sqlite-para-desarrollo)
- [Middleware: qué cuesta y qué conservar](#middleware-qué-cuesta-y-qué-conservar)
- [Una lista corta](#una-lista-corta)
- [Cifras medidas](#cifras-medidas)
- [Vea también](#vea-también)

---

## Primero, medir

Nunca ajuste a ojo. Mida, cambie una sola cosa, vuelva a medir.

Importan tres cifras:

- **Peticiones por segundo (rps):** cuántas peticiones responde la aplicación
  cada segundo.
- **Latencia:** cuánto tarda una petición. Mire p50 (una petición normal) y
  p99 (la más lenta de cada 100). Los usuarios notan el p99.
- **CPU por petición:** cuánto trabajo cuesta cada petición. Menos CPU es más
  sitio en el mismo servidor y una factura de la nube más pequeña.

Una herramienta de carga sencilla es [oha](https://github.com/hatoo/oha).
Instálela una vez:

```bash
cargo install oha
```

Luego compile su aplicación en modo release y ataque un endpoint:

```bash
cargo build --release
RUST_LOG=warn ./target/release/myapp &

# 64 clients at once, for 10 seconds.
oha -z 10s -c 64 http://127.0.0.1:8080/api/products
```

oha imprime las peticiones por segundo y el reparto de la latencia. Ejecútelo
tres veces y quédese con el resultado del medio. Una sola ejecución puede tener
ruido.

Consejos para no engañarse:

- **Siempre `--release`.** Un build debug es como cronometrar a un velocista
  con botas de esquí. Las cifras no dicen nada.
- **Caliente primero.** Los primeros segundos abren conexiones y llenan
  cachés. Ejecute oha una vez y tire ese resultado.
- **Mire la CPU mientras corre** (`top` o `htop`). Si su aplicación está al
  100 % en cada núcleo, el límite es la aplicación. Si no, es otra cosa: a
  menudo la base de datos o el pool.
- **Cuidado con los logs.** El log de acceso escribe una línea por petición en
  el nivel `info`. `RUST_LOG=warn` lo apaga para la prueba. En producción
  normalmente quiere el log, así que mida las dos formas.

## El allocator: mimalloc

Todo programa Rust pide trocitos de memoria todo el rato: aquí un string, allí
una lista. El **allocator** es la parte que los reparte y los recoge.

Piense en una cocina llena que reparte platos. El allocator por defecto es una
sola estantería de platos para todos los cocineros. Se chocan delante de ella.
**mimalloc** da a cada cocinero su propia pila pequeña de platos. Menos
choques, servicio más rápido.

**Cómo activarlo.** Un proyecto creado con `cargo rustango new` ya lo tiene.
Mire su `Cargo.toml`:

```toml
[dependencies]
mimalloc = { version = "0.1", optional = true }

[features]
default = ["postgres", "mimalloc"]
mimalloc = ["dep:mimalloc"]
```

y el principio de `src/main.rs`:

```rust
// The `mimalloc` feature (on by default) swaps in a faster allocator.
#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;
```

Un proyecto más antiguo puede copiar estas líneas. Fíjese en que `mimalloc` es
una feature de **su** aplicación, no de Rustango.

Para volver al allocator del sistema, compile sin ella:

```bash
cargo build --release --no-default-features --features postgres
```

**Qué le da:**

- Más peticiones por segundo donde su aplicación hace el trabajo ella misma
  (texto plano, JSON, lecturas rápidas de SQLite): un 7–12 % más, más o menos.
- Más o menos las mismas rps donde el límite es la base de datos. Pero cada
  petición usa menos CPU (un 11–21 % menos), así que el servidor tiene más
  sitio para otras cosas.
- Cuesta un poco de memoria: unos pocos MiB más por proceso.

Así que déjelo activado. Es una de las mejoras más baratas que hay.

## El pool: cuando el límite es la base de datos

Un **pool** es un conjunto de conexiones abiertas a la base de datos que
comparten las peticiones. Imagine una parada de taxis. Una petición toma un
taxi (una conexión), va a la base de datos y devuelve el taxi. Abrir una
conexión nueva es lento, así que el pool deja algunos taxis esperando.

Cuando todos los taxis están fuera, la siguiente petición hace cola. Eso es lo
que significa «**el pool es el límite**»: la aplicación podría trabajar más,
pero no tiene conexión con la que hacerlo.

Cómo notarlo: la CPU no está llena, pero la latencia sube al añadir clientes.
En nuestro benchmark, el pool no tenía ninguna conexión libre el 59–76 % del
tiempo en los endpoints con base de datos. Y tres pilas web distintas tocaron
el mismo techo de unas 36.000 rps. El límite era la base de datos, no el
código.

**Qué hacer:**

1. **Hacer menos consultas por petición.** Es, de lejos, la mayor mejora.
   Traiga las filas relacionadas en una consulta en vez de una por fila (vea
   [El ORM](orm.md)). Una consulta menos gana a cualquier ajuste de esta
   página.
2. **Dimensionar el pool.** Ponga `pool_max_size` en `[database]`, o
   `RUSTANGO_DB_MAX_CONNECTIONS` en el entorno:

   ```toml
   [database]
   pool_max_size = 16
   ```

   Una buena primera estimación es más o menos el doble de núcleos de CPU del
   servidor de **base de datos**. Luego mida. Un pool más grande no siempre es
   más rápido: a partir de cierto punto la base de datos solo hace malabares
   con más conexiones a la vez.
3. **Contar cada réplica.** La base de datos tiene su propio límite
   (PostgreSQL: a menudo 100). Diez servidores de aplicación con un pool de 16
   necesitan 160 conexiones. Vea
   [`pool_max_size`](database-tuning.md#pool_max_size).

**Con multi-tenancy (modo esquema),** cada tenant tiene su propio pool
pequeño: 3 conexiones por defecto (`scoped_pool_max_connections` en
`TenantPoolsConfig`). Un tenant muy activo puede tocar ese techo mucho antes de
que la base de datos esté ocupada. Los ajustes de los pools de tenant están en
[manage](manage.md).

**Asegúrese de que los ajustes se aplican.** `Cli::with_settings(...)` y
`Cli::with_settings_from_env()` aplican `[database]` a cada pool. Si su `Cli`
no tiene settings (la plantilla de API sencilla), llame a esto lo primero de
todo en `run()`:

```rust
rustango::sql::configure_pools(rustango::sql::PoolTuning::default());
```

También apaga las estadísticas de memoria de SQLite (vea las secciones
siguientes). Las variables de entorno funcionan en los dos casos.

## Pregunta una vez, no en un bucle

Tiene una lista de ids y quiere sus filas. No lance una consulta por id. Cada
consulta es un viaje de ida y vuelta a la base de datos.

Es como hacer la compra: lleve la lista entera a la tienda una vez. No vuelva a
casa después de cada tomate.

```rust
// Slow: 50 ids, 50 trips to the database.
let mut products = Vec::new();
for id in &ids {
    products.extend(Product::objects().where_(Product::id.eq(*id)).fetch(&pool).await?);
}

// Fast: 50 ids, one trip.
let products = Product::objects().where_(Product::id.is_in(ids)).fetch(&pool).await?;
```

Las filas pueden llegar en cualquier orden: añada `.order_by(...)` si le
importa. Una lista vacía es válida y no devuelve filas. Para filas relacionadas,
use `select_related` o `prefetch_related`: vea [el ORM](orm.md).

## Threads workers

Un **thread worker** es uno de los threads que ejecutan sus handlers.
`#[rustango::main]` arranca uno por núcleo de CPU. Normalmente es lo correcto.

Para cambiar el número, ponga una variable de entorno:

```bash
TOKIO_WORKER_THREADS=4 ./target/release/myapp
```

Cuándo cambiarlo:

- **En un contenedor con límite de CPU.** Ajústelo al límite. Cuatro threads
  peleando por dos núcleos son como cuatro personas para dos sillas.
- **Cuando la base de datos está en la misma máquina.** Déjele algunos
  núcleos.

Más threads que núcleos no hace la aplicación más rápida. Solo añade cambios
de contexto.

## Un runtime por núcleo

Esta sección existe por ahora solo en inglés:
[One runtime per core](https://github.com/ujeenet/rustango/blob/main/docs/speed-tuning.md#one-runtime-per-core).

## SQLite para desarrollo

SQLite es genial para desarrollo y tests: sin servidor, solo un archivo.
Rustango ya lo prepara para ir rápido:

- **Modo WAL** para una base de datos en archivo. Los lectores no bloquean al
  escritor.
- **`synchronous = NORMAL`** con WAL. Un commit se salta la escritura lenta en
  disco. Un fallo de la aplicación no pierde nada. Un corte de luz puede perder
  los últimos commits.
- **Estadísticas de memoria apagadas.** Encendidas, cada reserva de memoria de
  SQLite toma un candado para todo el proceso. Un endpoint de lista con mucho
  uso pasa entonces casi todo su tiempo esperando. `configure_pools` las apaga
  al arrancar (vea
  [la sección del pool](#el-pool-cuando-el-límite-es-la-base-de-datos)).
  Deje `sqlite_memory_stats` en `false`.
- **Un checkpoint del WAL cada segundo,** para que el archivo WAL no crezca sin
  fin.

Recuerde: SQLite tiene **un solo escritor a la vez**, sea cual sea el tamaño
del pool. Un pool más grande ayuda a leer, nunca a escribir. Para producción
con muchas escrituras, use PostgreSQL o MySQL. Los detalles están en
[Ajuste de la base de datos](database-tuning.md#los-backends-no-son-iguales).

## Middleware: qué cuesta y qué conservar

El **middleware** es código que se ejecuta alrededor de cada petición: antes de
su handler y después. Cada pieza es una **capa**. Más capas, más trabajo por
petición. La lista completa está en [Middleware](middleware.md).

Medimos toda la pila que monta `Cli`, no cada capa por separado. En endpoints
sin trabajo de base de datos, la pila es una parte real del coste de CPU. En
endpoints que hablan con la base de datos, es poca cosa al lado de la consulta.

**Conserve estas.** Son baratas y le protegen. Quitarlas para ganar un
benchmark es como quitarle los frenos a un coche para que pese menos.

| Capa | Por qué conservarla |
|---|---|
| Cabeceras de seguridad | Frenan el clickjacking, el sniffing y compañía. Vea [Cabeceras de seguridad](middleware.md#cabeceras-de-seguridad). |
| Id de petición | Une todas las líneas de log de una misma petición. |
| Formato de error | Toda respuesta de error tiene la misma forma, panics incluidos. |
| Protección contra panics | Un panic en un handler se convierte en un 500, no en una conexión cortada. |
| Límite de body, timeout de petición | Evitan que una subida enorme o una petición colgada se coman el servidor. |
| Hosts permitidos, CSRF | Bloquean peticiones falsificadas. |

**Revise estas.** Cuestan más, o solo ayudan a algunas aplicaciones.

| Capa | Qué saber |
|---|---|
| Log de acceso | Una línea de log por petición. Consérvelo en producción, pero saque los logs rápido (stdout, no un archivo lento). `[logging] access_log = false` lo apaga. Vea [El log de acceso](logging.md#el-log-de-acceso). |
| Compresión | Cuesta CPU en cada respuesta grande. A menudo es mejor hacerla en el proxy (nginx, una CDN). |
| ETag | Calcula un hash del body de la respuesta. Solo ayuda si los clientes envían `If-None-Match`. |
| Nonce CSP | Con la feature `admin`, `Cli` lo añade a cada respuesta. Una aplicación que solo es API puede compilar sin `admin`. |
| Panel de debug, recarga en vivo | Solo para desarrollo. Nunca en producción. |

## Una lista corta

1. Compile con `--release`. Siempre.
2. Deje mimalloc activado.
3. Cuente las consultas por petición. Quite las que no necesite.
4. Ajuste el pool a la base de datos, y cuente cada réplica.
5. Asegúrese de que `configure_pools` corre antes de abrir el primer pool.
6. Ajuste los threads workers a la CPU que de verdad tiene.
7. Conserve las capas de seguridad. Quite solo las de desarrollo.
8. Vuelva a medir. Celébrelo. Quizá con un café (uno rápido).

<!-- measured-version -->
## Cifras medidas

Estas cifras vienen de una sola ejecución del benchmark, medida con la versión
0.97.1 el 2026-12-19. Máquina: Apple M3 Pro, 4 threads workers, un pool de 16
(SQLite: 10), oha en la misma máquina, cada cifra es la mediana de 3
ejecuciones. Cambian un poco de una versión a otra. Las tablas completas están
en la página [Benchmarks](benchmarks.md).

**Peticiones por segundo, 64 clientes, mimalloc activado:**

| Endpoint | PostgreSQL | MySQL | SQLite |
|---|--:|--:|--:|
| Texto plano | 192.690 | 193.865 | 194.490 |
| JSON | 193.102 | 194.262 | 194.359 |
| Una fila por id | 35.888 | 34.325 | 137.513 |
| Lista de 50 filas | 30.815 | 16.337 | 58.414 |
| Crear una fila | 22.458 | 7.979 | 29.698 |

**mimalloc frente al allocator del sistema:**

| | Texto plano / JSON | Una fila | Lista | Crear | CPU por petición (una fila, lista) |
|---|--:|--:|--:|--:|--:|
| PostgreSQL | +7 % | +1 % | +2 % | -1 % | -11 % |
| MySQL | +8 % | +1 % | +2 % | 0 % | -14 a -21 % |
| SQLite | +8 % | +12 % | +10 % | -1 % | -11 % |

El pico de memoria (RSS) subió 2–4 MiB por proceso con mimalloc.

**El pool:** en PostgreSQL, con un pool de 16, el pool no tenía ninguna
conexión libre el 59–76 % del tiempo en los endpoints con base de datos. Cada
llamada al ORM fue un solo viaje de ida y vuelta a la base de datos.

**La pila de middleware:** el mismo ORM servido por actix-web, sin las capas de
`Cli`, usó un 22 % menos de CPU por petición en texto plano, más o menos, con
las mismas rps. Vea [Rustango con actix-web](actix-web.md#cifras-medidas).

## Vea también

- [Ajuste de la base de datos](database-tuning.md): todos los ajustes del pool.
- [Middleware](middleware.md): todas las capas integradas.
- [Logging](logging.md): el log de acceso y los niveles de log.
- [Benchmarks](benchmarks.md): Rustango junto a otros frameworks.
- [Rustango con actix-web](actix-web.md): el ORM sin axum.
