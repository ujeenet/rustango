# Bases de datos de tenant en un servidor guardado

Un tenant en modo base de datos puede traer su propia URL de base de datos, o
rustango puede crearle la base de datos. Esta página recorre el segundo camino
de principio a fin: guardar un servidor, probarlo, crear tenants en él, gestionar
sus logins y purgarlos.

rustango crea para cada tenant una base de datos con el nombre del slug y un
login propio, con permisos solo sobre esa base de datos. Registra ambos en
`rustango_tenant_databases`. La contraseña del login se deriva, no se guarda
(ver [5](#5-el-login-propio-de-un-tenant)). rustango solo elimina una base de datos registrada.

Cómo encajan los dos modos de almacenamiento, los pools y el enrutado está en
[Multi-tenancy](tenancy.md).

## Tabla de contenidos

- [Antes de empezar](#antes-de-empezar)
- [Permisos](#permisos)
- [1. Configurar la clave secreta](#1-configurar-la-clave-secreta)
- [2. Guardar el servidor](#2-guardar-el-servidor)
- [3. Probarlo](#3-probarlo)
- [4. Crear un tenant](#4-crear-un-tenant)
- [5. El login propio de un tenant](#5-el-login-propio-de-un-tenant)
- [6. Purgar un tenant](#6-purgar-un-tenant)
- [7. Crear un tenant desde su nombre](#7-crear-un-tenant-desde-su-nombre)
- [8. Nombres de base: `[tenancy.provision]`](#8-nombres-de-base-tenancyprovision)
- [9. Setup de la app tras crearlo](#9-setup-de-la-app-tras-crearlo)
- [10. El admin del registro](#10-el-admin-del-registro)
- [La clave secreta: copia de seguridad y rotación](#la-clave-secreta-copia-de-seguridad-y-rotación)
- [Copia de seguridad y restauración](#copia-de-seguridad-y-restauración)
- [Notas sobre PostgreSQL](#notas-sobre-postgresql)
- [Notas sobre MySQL](#notas-sobre-mysql)
- [Cambiar la regla](#cambiar-la-regla)
- [Nombres desde datos guardados](#nombres-desde-datos-guardados)
- [Desarrollo local con Docker](#desarrollo-local-con-docker)

## Antes de empezar

- El servidor usa el backend del registry. Un registry Postgres crea tenants
  Postgres, y así con los demás.
- **PostgreSQL 15 o posterior.** Antes de la 15, cualquier login puede crear
  tablas en el esquema `public` de cualquier base de datos, incluida la del
  registry. `test-db-server` rechaza servidores más antiguos.
- El login de administración necesita estos permisos:

| Backend | Permisos |
|---|---|
| PostgreSQL | `CREATEDB` y `CREATEROLE`, o superusuario |
| MySQL / MariaDB | `CREATE`, `DROP` y `CREATE USER` globales, y todos los privilegios de base de datos `WITH GRANT OPTION` |
| SQLite | un directorio con escritura; los tenants son `<dir>/<slug>.db` |

Los permisos que vienen de roles de MySQL cuentan cuando el rol está activo
por defecto (`SET DEFAULT ROLE`). Consulta [Permisos](#permisos) para el
panorama completo.

## Permisos

Cada forma de crear un tenant usa un login distinto y necesita permisos
distintos. **Test connection**, `test-db-server` y la propia creación
comprueban la misma lista, nombran lo que falta e imprimen las sentencias que
lo arreglan. Una creación se rechaza antes de crear nada.

| Opción | Dónde viven los datos | Login usado | Login propio del tenant | Permisos necesarios |
|---|---|---|---|---|
| Base de datos nueva en un servidor guardado | una base de datos nueva con el nombre del slug | el login de administración del servidor, una vez | sí | crear bases de datos, crear logins, conceder permisos |
| Base de datos, URL existente | la base de datos de la URL | el login de la URL | el de la URL | ninguno: no se crea nada; el login debe poder crear tablas |
| Base de datos en el servidor del registry | una base de datos existente allí | el del registry (`DATABASE_URL`), compartido | no, sin aislamiento | ninguno: no se crea nada |
| Esquema (solo PostgreSQL) | un esquema en la base de datos del registry | el del registry (`DATABASE_URL`), para crearlo | sí, un rol propio por defecto (ver [tenancy](tenancy.md)) | `CREATE` sobre la base de datos del registry, y `CREATEROLE` |

Para dar los permisos a un login, ejecuta como administrador. MySQL / MariaDB,
como `root`:

```sql
GRANT CREATE, DROP, CREATE USER ON *.* TO 'rustango'@'%';
GRANT ALL PRIVILEGES ON *.* TO 'rustango'@'%' WITH GRANT OPTION;
```

PostgreSQL, como superusuario:

```sql
ALTER ROLE rustango CREATEDB CREATEROLE;
-- schema mode: the registry's login
GRANT CREATE ON DATABASE app TO rustango;
```

El login MySQL `rustango` del docker-compose generado solo tiene permisos
sobre su propia base de datos: guarda el servidor con `root` como login de
administración. Cuando el servidor no dice qué puede hacer un login, la
comprobación informa "unknown" y deja que la creación lo intente. O sáltate
todo esto: usa la URL de una base de datos existente.

## 1. Configurar la clave secreta

Las contraseñas de los servidores y las URLs de los tenants nuevos se guardan
selladas (`enc:v1:`), con una clave derivada de `RUSTANGO_SECRET_KEY`. Usa 32
o más bytes aleatorios:

```bash
export RUSTANGO_SECRET_KEY="$(openssl rand -base64 48)"
```

En PowerShell:

```powershell
$bytes = New-Object byte[] 48
[Security.Cryptography.RandomNumberGenerator]::Create().GetBytes($bytes)
$env:RUSTANGO_SECRET_KEY = [Convert]::ToBase64String($bytes)
```

Sin clave, o con una en blanco, la contraseña de un servidor se rechaza y la
URL de un tenant se guarda sin sellar con una advertencia (se rechaza con
`RUSTANGO_REQUIRE_SEALED_SECRETS=1`). Las páginas de servidores de bases de
datos de la consola y su página **New tenant** muestran un aviso mientras la
clave falta o es corta.

En los tiers dev y test (`RUSTANGO_ENV` sin definir, `dev` o `test`) una clave
sin definir recurre a una guardada en `var/.rustango_secret.key`, en cada binario
que sella o abre. El archivo se busca desde el directorio de trabajo hacia arriba
hasta la raíz del workspace de Cargo (el directorio más cercano con `Cargo.lock`);
uno nuevo se crea en esa raíz, o en el directorio de trabajo fuera de un proyecto
Cargo. Cuando definas `RUSTANGO_SECRET_KEY`, abre los valores que el archivo selló:

```bash
export RUSTANGO_SECRET_KEY_PREVIOUS="$(base64 < var/.rustango_secret.key | tr -d "\n")"
```

En PowerShell:

```powershell
$env:RUSTANGO_SECRET_KEY_PREVIOUS = [Convert]::ToBase64String([IO.File]::ReadAllBytes((Resolve-Path "var/.rustango_secret.key")))
```

y luego vuelve a sellarlos como en [rotación](#la-clave-secreta-copia-de-seguridad-y-rotación).

## 2. Guardar el servidor

Consola: **Organizations → Database servers**. CLI:

```bash
cargo run -- add-db-server main --host db.internal --user admin --tls require
```

La contraseña se pide en un prompt oculto y se guarda sellada. TLS es
`require` por defecto. Consulta [manage.md](manage.md) para todas las opciones.

## 3. Probarlo

```bash
cargo run -- test-db-server main
```

Inicia sesión e informa la versión del servidor y, una línea por cada uno, si
el administrador puede crear bases de datos, crear logins y conceder permisos.
Cuando falta uno, lo nombra e imprime las sentencias que lo arreglan (ver
[Permisos](#permisos)). En la página **New tenant** de la consola, **Test
connection** con un slug también ejecuta todas las comprobaciones que hace una
creación antes de cualquier DDL: slug libre, enrutamiento libre y ninguna base
de datos ni login con ese nombre.

## 4. Crear un tenant

Consola: **Organizations → New tenant**, modo base de datos, **Create a new
database on a saved server**. CLI:

```bash
cargo run -- create-tenant acme --server main
```

La ejecución crea la base de datos, el login y el permiso, inicia sesión con
el login nuevo, registra el tenant, ejecuta sus migraciones y lo activa. Un
fallo después de que exista la base de datos elimina lo que creó la ejecución.
La URL del tenant contiene el login nuevo, sin contraseña: cada pod la deriva
(ver [5](#5-el-login-propio-de-un-tenant)).

El `backend_kind` del tenant es el backend del registro, guardado como
`postgres`, `mysql` o `sqlite`. Las filas antiguas con `pg`, `postgresql`, `mariadb`
o `sqlite3` se siguen leyendo; `check-tenants` las lista y `repair-tenant` las
reescribe.

Para darle al tenant su primer administrador, rellena el email del
administrador en el formulario (el nombre de usuario es opcional; por defecto
es el email), o en la CLI:

```bash
cargo run -- create-tenant acme --server main --admin-email admin@example.com
```

La ejecución crea un superusuario sin contraseña utilizable antes de que el
tenant entre en servicio. El administrador fija su propia contraseña con un
enlace que funciona una sola vez, durante 72 horas y solo en este tenant. Con
`Builder::first_admin_mailer` se le envía por correo; si no, la consola lo
muestra **una vez** tras enviar el formulario, y la CLI lo imprime. Cópialo en
ese momento. Para un enlace perdido o caducado:
`cargo run -- set-password-link acme admin@example.com`. Detalles:
[Primer administrador](operator-console.md#primer-administrador).

## 5. El login propio de un tenant

Un tenant en modo base de datos inicia sesión con un login propio en
PostgreSQL y MySQL / MariaDB. Su contraseña nunca se escribe ni se guarda. Cada
pod la deriva de `RUSTANGO_TENANT_ROLE_SECRET` (base64, 32 bytes o más:
`openssl rand -base64 32`, igual en cada proceso) y del `login_generation` del
tenant. La URL del tenant contiene el nombre del login y ninguna contraseña. Un
tenant SQLite no tiene login: su aislamiento es su archivo.

`ensure-tenant-roles` gestiona estos logins. Elige una acción, o ninguna para
crear y refrescar cada login propio:

```bash
cargo run -- ensure-tenant-roles --check                    # solo lectura; código distinto de cero mientras un tenant esté compartido
cargo run -- ensure-tenant-roles --adopt --tenant acme      # pasar acme a su propio login
cargo run -- ensure-tenant-roles --rotate-generation --tenant acme
cargo run -- ensure-tenant-roles --rotate                   # tras un secreto nuevo
cargo run -- ensure-tenant-roles --discard-old              # tras quitar _PREVIOUS
```

- `--check` no cambia nada. Imprime una línea por tenant y sale con código
  distinto de cero mientras un tenant esté compartido o sin aislar.
- `--adopt` pasa sin interrupción un tenant de antes de 0.96, o en un login
  compartido, a su propio login: se crea y se autoriza el login nuevo, las
  vistas, rutinas, triggers y eventos de MySQL se recrean bajo él, la URL se
  cambia (compare-and-set), y cuando los demás pods la han leído, los objetos y
  permisos del login antiguo se traspasan. Un login de antes de 0.96 se elimina;
  uno compartido conserva todo lo que tiene en otro sitio. Una referencia
  `env://` o una URL de `url_template` se rechaza: cámbiala allí. Necesita
  `--tenant`.
- `--rotate-generation` da una contraseña nueva a un tenant. Necesita
  `--tenant`. En MySQL 8.0.14+ la antigua sigue siendo válida dos intervalos de
  sondeo; en PostgreSQL y MariaDB otros pods pueden fallar al abrir conexiones
  nuevas hasta un intervalo de sondeo.
- `--rotate` y `--discard-old` siguen a un secreto de flota nuevo, abajo.

**Rotar el secreto de la flota.**

1. Pon el valor nuevo en `RUSTANGO_TENANT_ROLE_SECRET` y el antiguo en
   `RUSTANGO_TENANT_ROLE_SECRET_PREVIOUS`, en cada proceso. Reinicia cada pod.
   Los pools inician sesión con el que funcione.
2. Ejecuta `ensure-tenant-roles --rotate`. Cada login propio recibe la
   contraseña nueva. En MySQL 8.0.14+ se conserva la antigua.
3. Quita `RUSTANGO_TENANT_ROLE_SECRET_PREVIOUS` y reinicia cada pod otra vez.
4. Ejecuta `ensure-tenant-roles --discard-old`. Se rechaza mientras el secreto
   anterior siga definido.

**Un login compartido es decisión tuya.** Un tenant en una URL con login y
contraseña, o en un `url_template` con usuario, está compartido: rustango nunca
lo cambia y nunca se niega a arrancar por él. `--check` lo lista como `shared`.
Pásalo a `--adopt` cuando quieras aislamiento.

**MySQL y `log_bin_trust_function_creators`.** Con el registro binario activado
(valor por defecto en MySQL 8), un login sin `SUPER` no puede crear triggers ni
funciones. `--adopt` se rechaza cuando debe recrear uno, y `--check` lo avisa.
Ejecuta `SET PERSIST log_bin_trust_function_creators = ON` (o ponlo en el grupo
de parámetros) y luego `--adopt` otra vez.

**Ejecuciones registradas.** `--adopt` y `--rotate-generation` son ejecuciones
registradas. Un adopt conserva el SQL original de cada vista, rutina, trigger y
evento que recrea, y el nombre del login antiguo: un paso fallido se informa con
el cuerpo del objeto, y una nueva ejecución continúa desde el registro. Esos
cuerpos se quedan en el registry con la ejecución.

## 6. Purgar un tenant

Consola: la página del tenant, **Purge** (escribe el slug, marca **drop the
database**). CLI:

```bash
cargo run -- purge-tenant acme --confirm acme --purge-database
```

Con una consola de aprovisionamiento, la purga es una ejecución registrada que
se sigue en vivo en su página de ejecución; la CLI imprime los mismos pasos.
Todos los rechazos van primero, en `check`, así que una purga rechazada no
cambia nada:

- la URL del tenant ya no nombra la base de datos o el login registrados, por
  ejemplo tras `edit-tenant --database-url` o `migrate-tenant-storage`. No se
  elimina nada: restaura la URL, o elimina esa base de datos a mano y borra su
  fila de `rustango_tenant_databases`;
- la URL de otro tenant nombra la misma base de datos, o no se puede leer para
  descartarlo (en MySQL y SQLite cada una se comprueba contra el servidor y el
  archivo reales, así que un alias cuenta), o es la del registry;
- hay otra purga o cambio de contraseña en curso para el tenant;
- el administrador no es dueño de la base de datos (Postgres: la creó otro
  administrador), o no puede eliminar el login (ver
  [Notas sobre PostgreSQL](#notas-sobre-postgresql)); en MySQL necesita `DROP`
  y `CREATE USER` globales;
- hay abierta en la base de datos una sesión que no abrieron los pools de este
  tenant (un operador, una copia de seguridad).

Después: `deactivate`, `purge_media`, `drop_database` (terminando antes las
sesiones propias de este tenant en cada pod), `drop_login`, `remove_org`,
`delete_record`. Un reintento tras un paso fallido se salta lo que ya no
existe. SQLite borra el archivo del tenant y sus archivos `-wal`, `-shm` y
`-journal`.

Una base de datos que trajo el operador no tiene registro. Se elimina a través
de su propia URL en todos los backends: Postgres y MySQL eliminan la base, SQLite
borra el archivo y sus archivos auxiliares. Antes se aplican los mismos rechazos:
la base del registro, una que nombra la URL de otro tenant (comprobado en el
servidor o el archivo reales) y, en Postgres, una sesión ajena. El login de la URL
necesita permiso para eliminarla. Una base SQLite en memoria no tiene nada que
eliminar.

**Bases hermanas.** Con
[`[tenancy.schema_aliases]`](schema-aliases.md#nombres-por-tenant-tenancyschema_aliases), una purga también borra las hermanas que la regla da
al tenant: MySQL `DROP DATABASE IF EXISTS`, Postgres en modo schema
`DROP SCHEMA … CASCADE` (modo base de datos: se van con la base). Solo se borran
las hermanas que el tenant reclamó en `rustango_tenant_siblings`, antes de la
fila del tenant; un nombre que la regla le da y que aún no reclamó se reclama
primero. Una hermana compartida nunca se reclama ni se borra. `check` rechaza
cuando otro tenant reclamó alguna, cuando una reclamación nombra un nombre
compartido o el del registry, o cuando la regla da ahora otro nombre que el
reclamado; en modo schema, cada esquema hermano pasa las mismas comprobaciones
que el esquema del tenant (esquema de otro tenant, objetos fuera de él). Una base
MySQL traída por el operador se deja en su sitio, pero sus hermanas se borran con
el login propio del tenant. Las hermanas de una base MySQL registrada las borra
el admin del servidor. MySQL las borra en una sola conexión con
`FOREIGN_KEY_CHECKS = 0`: las FK entre la base del tenant y sus hermanas van en
ambos sentidos, así que ningún orden pasaría las comprobaciones. El informe las
lista en `siblings_dropped`. Las
reclamaciones se van en la transacción que borra la fila del tenant, así que una
purga fallida las conserva.

`migrate-tenant-storage` desde una base registrada borra su registro con el
traslado. La base antigua y su login siguen en el servidor; el comando nombra
ambos, para borrarlos a mano cuando la nueva ubicación funcione.

## 7. Crear un tenant desde su nombre

Esta sección solo está descrita en inglés por ahora:
[Create a tenant from its name](https://github.com/ujeenet/rustango/blob/main/docs/tenant-databases.md#7-create-a-tenant-from-its-name).

## 8. Nombres de base: `[tenancy.provision]`

Esta sección solo está descrita en inglés por ahora:
[Database names](https://github.com/ujeenet/rustango/blob/main/docs/tenant-databases.md#8-database-names-tenancyprovision).

## 9. Setup de la app tras crearlo

Esta sección solo está descrita en inglés por ahora:
[App setup after a create](https://github.com/ujeenet/rustango/blob/main/docs/tenant-databases.md#9-app-setup-after-a-create).

## 10. El admin del registro

Esta sección solo está descrita en inglés por ahora:
[The registry admin](https://github.com/ujeenet/rustango/blob/main/docs/tenant-databases.md#10-the-registry-admin).

## La clave secreta: copia de seguridad y rotación

**Haz copia de `RUSTANGO_SECRET_KEY` junto con la del registry.** Sin ella no
se abre ninguna URL de tenant ni contraseña de servidor sellada, y todos los
tenants de un servidor guardado quedan inaccesibles hasta que se vuelva a
introducir cada URL.

Para cambiar la clave:

1. Pon la clave antigua en `RUSTANGO_SECRET_KEY_PREVIOUS` y la nueva en
   `RUSTANGO_SECRET_KEY`, en cada proceso, y reinicia. La clave antigua sigue
   abriendo lo que selló.
2. `cargo run -- reseal-tenant-secrets` lista lo que cambiaría.
3. `cargo run -- reseal-tenant-secrets --apply` vuelve a sellar con la clave
   nueva las URLs de los tenants, las contraseñas de los servidores, los
   secretos TOTP de los operadores, los client secrets de SSO y cada columna
   `Cast<EncryptedString>` de los modelos (registro y tenants).
4. Quita `RUSTANGO_SECRET_KEY_PREVIOUS` y reinicia.

El comando reconoce una columna sellada por el tipo de campo que ve el derive
del modelo: `Cast<EncryptedString>` u `Option<Cast<EncryptedString>>`, escrito
completo. El derive rechaza cualquier otra forma, como un alias de tipo, así que
no se pierde ninguna columna. Cada modelo necesita una clave primaria de una sola
columna; uno sin ella se informa como fallo. Un valor que ninguna clave abre se
informa y se deja como está.

Los valores sellados con una clave en blanco, de antes de que se rechazaran
las claves en blanco, siguen abriéndose cuando `RUSTANGO_SECRET_KEY_PREVIOUS`
está definida y vacía; vuelve a sellarlos del mismo modo.

## Copia de seguridad y restauración

Un volcado de la base de datos de un tenant no incluye su login: los roles de
Postgres y los usuarios de MySQL viven fuera de cualquier base de datos
concreta. Para restaurar un tenant en otro servidor:

- Postgres: restaura primero los roles (`pg_dumpall --roles-only`), o crea el
  login del tenant, restaura la base de datos y ejecuta
  `ensure-tenant-roles --tenant <slug>`, que le concede permisos y fija su
  contraseña derivada.
- MySQL: restaura la base de datos y luego `ensure-tenant-roles --tenant <slug>`.

Restaura el registry junto con sus filas de `rustango_tenant_databases`, y
apunta el servidor guardado al host nuevo con `edit-db-server`.

## Notas sobre PostgreSQL

- **Las bases de datos nuevas copian `template1`.** Su codificación, su locale
  y cualquier objeto o extensión que contenga llegan a todos los tenants.
  Mantén `template1` en `UTF8`.
- **Extensiones.** El login del tenant tiene todos los permisos sobre su base
  de datos, pero no es superusuario. Puede hacer `CREATE EXTENSION` de
  extensiones *trusted* (`pgcrypto`, `citext`, `hstore`, `pg_trgm`,
  `uuid-ossp`, `unaccent`, `ltree` y otras marcadas como trusted). Una no
  trusted, como PostGIS, la debe instalar un superusuario: en `template1`
  antes de crear el tenant, o en la base de datos del tenant después.
- **Cambiar el login de administración (PostgreSQL 16+).** Un login
  `CREATEROLE` solo puede modificar o eliminar roles sobre los que tiene
  `ADMIN OPTION`, y solo el administrador que creó el login de un tenant la
  tiene. Tras cambiar un servidor a otro administrador, la rotación y la purga
  de los tenants anteriores se rechazan con el `GRANT … WITH ADMIN OPTION` que
  hay que ejecutar. Una purga también necesita que el administrador sea dueño
  de la base de datos (o superusuario).
- **Terminar sesiones.** Los pools de tenant se conectan con
  `application_name=rustango-tenant:<id>`. Una purga termina esas sesiones, lo
  que requiere un superusuario, pertenencia al rol del tenant o
  `pg_signal_backend`; sin ello, la purga se rechaza mientras haya sesiones de
  ese tipo abiertas.

## Notas sobre MySQL

- El login del tenant es `'<login>'@'%'`: puede conectarse desde cualquier host
  que permita la red del servidor. Limítalo con la red o con el `bind-address`
  del servidor; aún no se ofrecen logins por host.
- Las bases de datos de tenant son `utf8mb4` con la collation de la base de
  datos del registry. Los pools de tenant fijan la collation de la conexión en
  `utf8mb4_unicode_ci`; un `collation=` en la URL prevalece.
- **TLS es obligatorio en MySQL 8.** Cada login de tenant nuevo usa
  `caching_sha2_password`, que rustango solo puede enviar por TLS. Guarda el
  servidor con `--tls prefer` o `require`. Con `--tls disable`, `add-db-server`,
  `test-db-server` y la consola avisan, y crear un tenant falla cuando el login
  nuevo inicia sesión. MariaDB no se ve afectada.
- Las contraseñas dobles necesitan MySQL 8.0.14+; MariaDB rota sin ellas.
- Los triggers y las funciones necesitan `log_bin_trust_function_creators = ON`
  cuando el registro binario está activado; ver [5](#5-el-login-propio-de-un-tenant).
- Con `[tenancy.schema_aliases]`, las migraciones de tenant crean y migran las
  bases hermanas con el login propio del tenant, que necesita `SELECT`,
  `INSERT`, `UPDATE`, `DELETE`, `CREATE`, `DROP`, `ALTER`, `INDEX` y
  `REFERENCES` en cada una, por ejemplo
  ``GRANT ALL ON `app\_0123456789ab\_dw`.* TO 'tenant'@'%'``. Concede el nombre
  exacto: un prefijo como `` `app\_%` `` daría también a este login las
  hermanas de todos los demás tenants. En un servidor guardado, `create-tenant`
  reclama y crea las hermanas con el login admin y concede esos permisos al
  login nuevo en cada nombre exacto (`_` escapado, de modo que `app_a_dw` nunca
  cubre `appxa_dw`); una hermana que ya existe se rechaza. Cualquier alta
  rechaza un tenant cuyo nombre propio o de hermana reclamó otro tenant, antes de
  crear nada. Un slug con guion que la regla reconoce se rechaza: un nombre de
  hermana solo lleva minúsculas, dígitos y `_`.
- Las hermanas compartidas (un nombre sin captura) que existen reciben solo
  `SELECT`, para cada login de tenant: contienen modelos no gestionados, y cada
  tenant ve las mismas filas. Nunca se crean ni se borran. Una hermana por tenant
  recibe `SELECT`, `INSERT`, `UPDATE`, `DELETE` y los demás permisos de
  migración. Los permisos van solo a la cuenta `user@'%'` del login y se repiten
  en cada ejecución del tenant, sobre los nombres que el tenant reclamó.

## Cambiar la regla

Cambiar `[tenancy.schema_aliases]` para tenants existentes no está soportado: el
operador no debe hacerlo. Las reclamaciones de `rustango_tenant_siblings` guardan
los nombres que recibió cada tenant, y una ejecución cuyos nombres difieren se
rechaza antes de crear o conceder nada; el error nombra el nombre reclamado y el
nuevo. Restaura la regla. No hay ningún comando para aceptar nombres nuevos. Añadir
una entrada al map para un nombre lógico nuevo está bien: un nombre sin
reclamación es nuevo. Una purga rechaza la misma diferencia. El rechazo es `SchemaAliasError::RuleChanged`.

## Nombres desde datos guardados

Una app a veces lee un nombre de base de datos o de esquema de datos
guardados, como un ajuste "esquema de origen". Pásalo por
`rustango::sql::tenant_schema_strict(name, &pool)` antes de que entre en SQL:

- Una clave de `[tenancy.schema_aliases.map]` da el nombre físico del tenant.
- Una de las bases de datos propias del tenant (la suya, o una hermana por
  tenant) se devuelve tal cual.
- Todo lo demás se rechaza con `SchemaAliasError::NotOwn`, diga lo que diga
  `no_tenant`: el nombre de otro tenant, un nombre compartido, una base de
  datos del sistema. Un nombre con comillas, puntos o backticks se rechaza
  como `InvalidName`.
- `rustango::sql::tenant_databases(&pool)` lista las bases de datos propias
  del tenant, la suya primero. Comprueba un nombre con ella cuando se guardan
  los datos.
- Sin regla, el único nombre propio del tenant es su base de datos (modo
  esquema de Postgres: su esquema), leído de su pool.
- La fuente debe nombrar un tenant: su pool, `TenantConn`, `Tenant` o
  `TenantScope`. El registro, o un pool abierto a mano, se rechaza.
  `tenant_schema_strict_on` y `tenant_databases_on` toman una conexión.
- SQLite se rechaza (`Unsupported`).

## Desarrollo local con Docker

La imagen estándar de `postgres` no tiene TLS, así que guárdala con
`--tls disable`. `mysql:8` sirve TLS con un certificado autofirmado:
`--tls require` funciona, `verify-ca` necesita ese certificado. En MySQL usa
`root`: al login `rustango` del docker-compose generado le faltan los permisos
(ver [Permisos](#permisos)).

```bash
docker run -d --name pg -e POSTGRES_PASSWORD=pw -p 5432:5432 postgres:16
cargo run -- add-db-server local --host 127.0.0.1 --port 5432 --user postgres --tls disable

docker run -d --name my -e MYSQL_ROOT_PASSWORD=pw -p 3306:3306 mysql:8
cargo run -- add-db-server local --host 127.0.0.1 --port 3306 --user root --tls require
```

No uses nunca `--tls disable` para un servidor al que se llega por una red que
no controlas: el login de administración puede eliminar todas sus bases de
datos.
