# Hoja de ruta y estado de las funciones

Esta página dice hacia dónde va Rustango, qué tan completa está hoy cada función y cómo se compara con Django, Laravel y Cot. La tabla de estado está comprobada contra el código y las guías de este release; si una fila y el código no coinciden, manda el código y la fila es un error que puedes reportar.

## Hoja de ruta

El objetivo es terminar el trabajo que debe hacerse antes de 1.0 y estabilizarlo, y luego publicar 1.0.0 con la promesa de la [página de estabilidad](stability.md). Las fechas son metas, no promesas: una versión puede moverse, reducirse o dividirse si una corrección necesita más tiempo. 1.0.0 además espera a axum 0.9, que aún no ha salido.

| Versión | Fecha meta | Objetivo |
|---|---|---|
| 0.95.0 | Publicada el 12 de diciembre de 2026 | La última versión que puede romper la API. [UPGRADING.md](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md) lista cada ruptura con su arreglo. |
| 0.96.0 | Diciembre de 2026 (meta) | Fiabilidad de migraciones y jobs, y logins de base de datos por inquilino. |
| 0.97.0 | Diciembre de 2026 (meta) | Informes en el ORM (agregados con expresiones, agrupar por fecha, proyecciones con joins), la API de jobs y un único formato de error. |
| 0.98.0 | Enero de 2027 (meta) | Velocidad, documentación, experiencia de desarrollo, calidad de CI y coordinación entre varios servidores. |
| 1.0.0 | Después de 0.98.0, cuando salga axum 0.9 | axum 0.9 y la congelación de la API. |
| 1.1.0 | Febrero de 2027 (meta) | Identidad y acceso: fuentes de permisos, single sign-on compartido, códigos de recuperación 2FA, páginas listas de registro y restablecimiento de contraseña. |
| 1.2.0 | Abril de 2027 (meta) | Observabilidad: exportación OpenTelemetry de trazas, métricas y logs, spans de consultas y jobs, contexto de traza en las llamadas salientes, seguimiento de errores, paneles. |
| 1.3.0 | Junio de 2027 (meta) | Jobs y planificación: expresiones cron, cadenas y lotes, una cola en Redis, un panel de colas. |
| 1.4.0 | Agosto de 2027 (meta) | ORM y datos: claves primarias compuestas, búsqueda de texto completo en MySQL y SQLite, migraciones de datos escritas en Rust. |
| 1.5.0 | Octubre de 2027 (meta) | APIs: un servidor de autorización OAuth2 y GraphQL. |
| 1.6.0 | Diciembre de 2027 (meta) | Operación y experiencia de desarrollo: un shell interactivo, pruebas de navegador, un chart de Helm, paneles en el admin. |
| 1.7.0 | Febrero de 2028 (meta) | Tiempo real y front end: canales de presencia y privados con un cliente JavaScript, parciales de plantillas, archivos `.po`. |
| 2.0.0 | Segunda mitad de 2028 (meta) | La siguiente versión con cambios incompatibles: valores por defecto que 1.x no puede cambiar y las siguientes versiones mayores de axum y sqlx. |

Después de 1.0.0 cada versión 1.x solo añade: el comportamiento nuevo es opcional y nada de lo que usas se rompe antes de 2.0.0.

Hasta 1.0.0 una versión menor 0.x puede romper cosas, así que fija una versión que hayas probado.

## Estado de las funciones

Valores de estado:

- **done**: funciona en los backends que cita la nota y tiene una guía.
- **partial**: funciona, con una laguna o límite que cita la nota.
- **planned**: aún no está hecho; la nota dice dónde se planea.
- **not planned**: sin plan por ahora.

| Área | Función | Estado | Nota |
|---|---|---|---|
| ORM | Modelos, relaciones, filtros, transacciones, borrado lógico | done | PostgreSQL, MySQL 8 y SQLite desde un modelo. Ver la [guía del ORM](orm.md). |
| ORM | Agregados, funciones de ventana, funciones SQL | done | Faltan las funciones trigonométricas; usa la vía de escape de SQL crudo. |
| ORM | Agregados con expresiones, agrupar por fecha, proyecciones con joins | planned | 0.97.0. |
| ORM | Columnas JSON | partial | `json_contains` funciona en PostgreSQL y MySQL, no en SQLite. Extraer una ruta da texto en todos los backends, así que las comparaciones numéricas pasan por un cast. |
| Migraciones | Motor v2 (`dbmigrate`) | done | Recomendado. PostgreSQL, SQLite y MySQL 8.0.16+. Ver [migraciones v2](migrations-v2.md). |
| Migraciones | Motor v1 (`makemigrations`, `migrate`) | done | Congelado: se mantiene para MariaDB y para proyectos aún no migrados; `dbmigrate adopt` pasa un proyecto a v2. |
| Migraciones | Trabajo de fiabilidad | planned | 0.96.0. |
| Multi-inquilino | Modo esquema | done | Solo PostgreSQL; un rol de login por inquilino. Ver [multi-inquilino](tenancy.md). |
| Multi-inquilino | Modo base de datos | done | PostgreSQL, MySQL y SQLite; bases de datos y logins creados en un servidor guardado (ver [bases de datos de inquilinos](tenant-databases.md)). |
| Multi-inquilino | Alias de esquema | done | Un modelo puede vivir en otro esquema o base de datos; cambiar la regla para inquilinos existentes no está soportado (ver [alias de esquema](schema-aliases.md)). |
| Multi-inquilino | Logins de base de datos por inquilino | partial | Hoy existen logins (ver [bases de datos de inquilinos](tenant-databases.md)); más trabajo en 0.96.0. |
| REST | ViewSets, serializadores, paginación, filtros | done | Ver [ViewSets](viewsets.md) y [serializadores](serializers.md). |
| REST | Un formato de error para toda la API | partial | Planeado en 0.97.0. |
| REST | GraphQL | planned | 1.5.0. |
| OpenAPI | Especificación generada desde ViewSets | done | Tras la feature `openapi`. Ver [OpenAPI](openapi.md). |
| Auth | Sesiones, contraseñas, límite de intentos de login | done | Ver [sesiones](auth-sessions.md) y [contraseñas](auth-passwords.md). |
| Auth | JWT: HS256, y RS256/ES256 con JWKS | done | Las formas de clave pública son opcionales (`jwt-asym`, `jwt-jwks`). Ver [JWT](auth-jwt.md). |
| Auth | Claves de API y HMAC | done | Ver [claves de API](auth-api-keys.md) y [HMAC](auth-hmac.md). |
| Auth | Passkeys (WebAuthn) y TOTP | done | Tras las features `passkey` y `totp`. Ver [seguridad](security.md). |
| Auth | SSO con OIDC y proveedores incluidos | done | Ver [SSO](sso.md). |
| Auth | Fuentes de permisos, SSO compartido | planned | 1.1. |
| Admin | Admin automático, registro de auditoría, permisos | done | Los operadores de una app multi-inquilino tienen una [consola de operador](operator-console.md). |
| Jobs | Cola (memoria o base de datos) y programador | done | La cola en base de datos funciona en PostgreSQL, MySQL 8 y SQLite. Ver [jobs](jobs.md). |
| Jobs | Cambios en la API de jobs | planned | 0.97.0. |
| Caché | Backends en memoria, Redis y base de datos | done | Redis está tras `cache-redis`. Ver [caché](caching.md). |
| Almacenamiento | Disco local, compatible con S3, Azure Blob | done | Ver [archivos](files.md). |
| Correo | Backends de consola, SMTP y memoria | done | SMTP está tras `email-smtp`. Ver [correo](email.md). |
| Webhooks | Verificación de firma y entrega en cola | done | Tras `webhook` y `webhook-delivery` (ver [seguridad](security.md#webhooks-de-webhook_delivery)). |
| Límite de tasa | Por IP, usuario, clave de API o cabecera | done | Un límite compartido entre procesos necesita la caché Redis. Ver [middleware](middleware.md). |
| i18n | Catálogos, plurales, resolución de idioma | done | Ver [i18n](i18n.md). |
| Plantillas | Vistas renderizadas en el servidor | done | Plantillas Tera. Ver [vistas HTML](html-views.md). |
| Tiempo real | WebSockets y SSE | done | Ver [WebSockets y SSE](websockets.md). |
| Agentes de IA | Servidor MCP incluido | done | Tras la feature `mcp`. Ver [MCP](mcp.md). |
| Testing | Cliente de pruebas, fábricas, ayudas de base de datos | done | Cliente de pruebas tras `admin` o `test-client`. Ver [testing](testing.md). |
| Despliegue | Guía para Kubernetes | done | [Desplegar en Kubernetes](deploying-kubernetes.md): Job o migración al arrancar, sondas, códigos de salida, PgBouncer y despliegues en una flota de tenants, probado con réplicas reales en los tres backends. Chart de Helm: planned (1.6.0). |
| Observabilidad | Spans de petición, métricas, ids de petición | partial | Los spans usan nombres de OpenTelemetry y se unen a un `traceparent` entrante; para exportarlos necesitas tu propia capa `tracing-opentelemetry`. Exportación OpenTelemetry integrada, spans de consultas y jobs y seguimiento de errores: planned (1.2.0). Ver [logging](logging.md). |
| Bases de datos | PostgreSQL | done | El backend por defecto. |
| Bases de datos | MySQL 8 | done | El motor v2 necesita 8.0.16 o posterior. |
| Bases de datos | SQLite | done | 3.35 o posterior, incluido. |
| Bases de datos | MariaDB | partial | Funciona con el driver de MySQL y solo con el motor de migraciones v1; el motor v2 la rechaza. |
| Bases de datos | MongoDB | planned | Prioridad baja. |
| Modelos | Modelos definidos en tiempo de ejecución | not planned | Los modelos son tipos de Rust comprobados al compilar. |

## Comparación con otros frameworks

Las tres tablas de abajo comparan Rustango con el framework que quizá elegirías en su lugar. Se comprobaron en diciembre de 2026 frente a Django 6.1 (y la LTS 5.2), Laravel 13.x y Cot 0.8.0. La columna del otro framework cita su núcleo o el paquete conocido que usan la mayoría de los proyectos, y dice cuál. Donde el otro framework va por delante, la fila lo dice.

Valores de estado para la comparación:

- **done**: integrado hoy.
- **partial**: integrado, con una laguna que cita la nota.
- **planned (version)**: planeado para la versión citada.
- **not planned**: sin plan por ahora; la nota dice qué usar en su lugar.

## Paridad con Django

| Función | Django tiene | Estado | Nota |
|---|---|---|---|
| Rendimiento (mismo benchmark de blog) | Django con gunicorn: 697 req/s índice sin caché, 11 012 con caché; 224 MiB bajo carga | done | Por delante: Rustango sirvió 6 341 / 200 167 req/s con unos 7 MiB en la misma ronda (0.60.6), y 17 401 req/s sin caché tras las correcciones de la ronda 2. Un portátil, páginas de lectura; ver [benchmarks](benchmarks.md). |
| Model relations | ForeignKey, OneToOne, ManyToMany, relaciones genéricas | done | Las mismas cuatro, más many-to-many polimórfico. Ver [modelos](models.md). |
| Composite primary keys | `CompositePrimaryKey` | planned (1.4.0) | Hoy: una clave sustituta más `unique_together`. |
| Queries and expressions | Q, F, Case, subconsultas, union | done | Filtros tipados; en la variante estricta una columna equivocada no compila. Ver la [guía del ORM](orm.md). |
| Aggregates and GROUP BY | `aggregate`, `annotate`, agregados condicionales | partial | Agregados, agregados condicionales y HAVING funcionan. Agregados con expresiones y agrupar por fecha: planned (0.97.0). |
| Window functions | Expresiones `Window` | done | En los tres backends. |
| Raw SQL | `raw()`, `connection.cursor()` | done | Una vía de escape a SQL crudo con parámetros enlazados. |
| Avoiding N+1 queries | `select_related`, `prefetch_related`, modos de carga | done | Las mismas dos herramientas. Una clave foránea nunca se carga a escondidas, así que no hay consultas perezosas ocultas. |
| Databases | PostgreSQL, MySQL, MariaDB, SQLite, Oracle | partial | PostgreSQL, MySQL 8 y SQLite desde un solo modelo. MariaDB solo con el motor de migraciones antiguo. Sin Oracle (not planned). |
| Migrations: autodetect, rollback, squash | `makemigrations`, migraciones inversas, `squashmigrations` | done | Compara los modelos, como Django. Un rollback se planifica y se comprueban sus datos antes de ejecutarse. Ver [rollback](migrations-v2-rollback.md). |
| Zero-downtime migrations | No está en el núcleo (paquetes de terceros) | done | Por delante: división expand/contract, pasos de datos por lotes que se reanudan tras un fallo, flotas de inquilinos. Ver [migraciones v2](migrations-v2.md). |
| Admin | `django.contrib.admin` | done | Construido desde cada modelo: inlines, acciones, filtros, búsqueda, autocompletado, registro de auditoría, inicio de sesión con TOTP y SSO. Menos temas y complementos que el admin de Django. |
| Forms and generic views | Form, ModelForm, formsets, vistas basadas en clases | done | Form, ModelForm, formsets, CSRF y vistas List/Detail/Create/Update/Delete. Ver [vistas HTML](html-views.md). |
| Sessions and users | `django.contrib.auth`, sesiones | done | Además, una lista de dispositivos con revocación, límite de intentos de login y bloqueo de cuenta. |
| Permissions | Permisos de modelo y grupos; permisos de objeto con django-guardian | done | Roles, permisos de modelo y permisos de objeto integrados. Las tablas de roles vienen con la feature `tenancy`. |
| Password reset | Vistas y plantillas listas | partial | Tokens firmados para restablecer la contraseña, verificar el correo y el enlace mágico. Las rutas y plantillas las escribes tú. Ver [flujos de auth](auth-flows.md). |
| Social login and SSO | django-allauth | done | Proveedores OIDC y OAuth2 (Google, GitHub, Microsoft, Apple, GitLab, Discord, Facebook). Ver [SSO](sso.md). |
| Two-factor auth | django-allauth MFA, django-otp | partial | TOTP y passkeys. Aún sin códigos de recuperación (planned, 1.1.0). |
| API tokens | Tokens de DRF, SimpleJWT | done | Claves de API, JWT (HS256, RS256, ES256 con JWKS) y HMAC. |
| REST framework | Django REST framework | done | ViewSets, serializadores, filtros, paginación, límite de peticiones, versionado, JSON:API. Sin API HTML navegable; Swagger UI cubre la exploración. |
| OpenAPI | drf-spectacular | done | Generado desde los ViewSets. Ver [OpenAPI](openapi.md). |
| GraphQL | Graphene, Strawberry | planned (1.5.0) | Mientras tanto, usa async-graphql con axum. |
| Multi-tenancy | django-tenants (esquemas de PostgreSQL) | done | Por delante: un esquema por inquilino en PostgreSQL o una base por inquilino en los tres backends, con una consola de operador. Ver [multi-inquilino](tenancy.md). |
| Background jobs and scheduling | Framework Tasks; Celery y Celery beat para workers y cron | partial | Colas en memoria y en base de datos con reintentos, retrasos, jobs únicos y un manejador de mensajes muertos, más un planificador de intervalos fijos. Sin cadenas ni grupos, sin expresiones cron (planned, 1.3.0), sin monitor como Flower. |
| Caching | Por vista, por fragmento, bajo nivel; Redis, Memcached, base de datos, archivo | done | Memoria, Redis y base de datos; caché de página y de fragmento. Sin Memcached. |
| Storage | `FileSystemStorage`, django-storages | done | Disco local, compatible con S3 y Azure Blob, más una mediateca. |
| Email | Backends SMTP, consola, archivo y en memoria | done | Los mismos cuatro. Ver [correo](email.md). |
| i18n | Archivos gettext `.po`, `makemessages`, zonas horarias | done | Catálogos JSON con plurales, sobrescrituras editables en tiempo de ejecución, zonas horarias. Sin archivos `.po`. |
| Templates | Plantillas de Django, Jinja2, parciales de plantilla | done | Tera. Sin ayuda para renderizar un solo bloque de una plantilla. |
| Signals and events | Señales | done | Señales de modelo y un bus de eventos tipado. |
| Testing | TestCase, cliente de pruebas, fixtures, servidor en vivo con Selenium | partial | Cliente de pruebas, rollback por prueba, factories, una suite en tres backends. Sin driver de navegador. Pruebas de navegador: planned (1.6.0). |
| CLI | `manage.py`, `shell` | done | Comandos de manage, generadores `make:*`, `check --deploy`. Sin shell interactivo. Ver [manage](manage.md). Shell interactivo: planned (1.6.0). |
| Real time | Channels (paquete) | partial | WebSockets y SSE integrados. El bus entre procesos es solo PostgreSQL; sin presencia. |
| Compile-time checks | Los errores aparecen en tiempo de ejecución | done | Por delante: el compilador comprueba modelos, consultas y nombres de campos. |
| Ecosystem | Miles de paquetes, unos 20 años de uso | partial | Mucho más pequeño. Cualquier crate de axum o tower funciona, pero hay pocos paquetes hechos para este framework. |

## Paridad con Laravel

| Función | Laravel tiene | Estado | Nota |
|---|---|---|---|
| Rendimiento (mismo benchmark de blog) | Octane: 1 098 req/s índice sin caché, 5 884 con caché, 241 MiB; php-fpm: 518 / 3 326, 89 MiB | done | Por delante: Rustango sirvió 6 341 / 200 167 req/s con unos 7 MiB en la misma ronda (0.60.6), y 17 401 req/s sin caché tras la ronda 2. Ver [benchmarks](benchmarks.md). |
| Model relations | Eloquent: one-to-one, one-to-many, many-to-many, polimórficas | done | Claves foráneas, one-to-one, many-to-many, many-to-many polimórfico y relaciones genéricas. |
| Query builder | Builder fluido, subconsultas, uniones, expresiones crudas | done | Tipado y comprobado en compilación en la variante estricta. |
| Window functions | Solo expresiones crudas | done | Por delante: una API tipada en los tres backends. |
| Casts, scopes, soft delete | Casts, accessors, scopes locales y globales, `SoftDeletes` | done | Casts, atajos de consulta, scopes globales y borrado suave (oculto de las consultas por defecto). |
| Eager loading | `with()`, `preventLazyLoading` | done | `select_related` y prefetch. Las claves foráneas nunca se cargan de forma perezosa. |
| Full-text search | `whereFullText` (MySQL, PostgreSQL), Scout | partial | Solo PostgreSQL. MySQL y SQLite: planned (1.4.0). |
| Migrations | up/down escritos a mano, rollback, `schema:dump`; sin herramientas de cero caída en el núcleo | done | Por delante: generadas desde los modelos, rollback comprobado antes de ejecutarse, squash, división expand/contract y pasos de datos por lotes que se reanudan. |
| Admin panel | Nova (de pago), Filament (de terceros) | done | Integrado y generado desde los modelos. Sin widgets ni gráficos de panel. |
| Validation | Reglas de validación, form requests | done | Validadores de campo, formularios y validación en los serializadores. |
| Auth scaffolding | Starter kits y Fortify: páginas de login, registro, restablecimiento y verificación | partial | Sesiones, límite de intentos de login y tokens firmados para restablecer, verificar y el enlace mágico. Hay páginas de login para el admin y las consolas de inquilino; las páginas de registro y restablecimiento las escribes tú. |
| Gates and policies | Gates, policies | done | Permisos de rol y de objeto, aplicados igual en el admin, los ViewSets y las vistas HTML. |
| Two-factor auth | Fortify: TOTP y códigos de recuperación | partial | TOTP y passkeys. Aún sin códigos de recuperación (planned, 1.1.0). |
| Social login | Socialite | done | Proveedores OIDC y OAuth2 integrados. |
| API tokens and SPA auth | Sanctum | done | Claves de API, JWT, HMAC y cookies de sesión. |
| OAuth2 server | Passport | planned (1.5.0) | Hoy solo el lado cliente. |
| API resources | API resources de Eloquent, recursos JSON:API | done | Serializadores y JSON:API. Ver [serializadores](serializers.md). |
| OpenAPI | Paquetes como Scramble | done | Generado desde los ViewSets. |
| Multi-tenancy | Paquetes; equipos en los starter kits | done | Por delante: un esquema o una base por inquilino, integrado. |
| Queues and dashboard | Drivers de Redis, SQS, base de datos y Beanstalkd; cadenas y lotes; Horizon | partial | Colas en memoria y en base de datos. Sin driver de Redis ni SQS, sin cadenas ni lotes, sin panel (planned, 1.3.0). Cambios en la API de jobs: planned (0.97.0). |
| Task scheduling | Scheduler con expresiones cron y `onOneServer` | partial | Intervalos fijos y una ayuda de bloqueo distribuido. Sin expresiones cron (planned, 1.3.0). |
| Cache | Archivo, Redis, Memcached, base de datos, DynamoDB; bloqueos atómicos | done | Memoria, Redis y base de datos; bloqueos distribuidos; feature flags como Pennant. |
| Storage | Local, S3, FTP, SFTP | done | Disco local, compatible con S3 y Azure Blob. Sin FTP ni SFTP. |
| Mail and notifications | Mailables; canales de correo, base de datos, broadcast, Slack y SMS | partial | Canales de correo, base de datos y Slack. Sin canal de SMS ni de broadcast. |
| Broadcasting | Reverb, Echo, canales privados y de presencia | partial | WebSockets, SSE y eventos por usuario. Sin presencia, sin protocolo de canales privados, sin cliente JavaScript. |
| Events and observers | Eventos, listeners, observers de modelo | done | Un bus de eventos tipado y señales de modelo. |
| Front end | Blade, Livewire, starter kits con Inertia | partial | Vistas Tera renderizadas en el servidor. Sin una capa al estilo de Livewire o Inertia. |
| Testing | Pest, pruebas HTTP, fakes, pruebas de navegador con Dusk | partial | Cliente de pruebas, un mailer en memoria, factories, una suite en tres backends. Sin pruebas de navegador. Pruebas de navegador: planned (1.6.0). |
| CLI | Artisan, `make:*`, Tinker | done | Comandos de manage y generadores `make:*`. Sin REPL como Tinker. Shell interactivo: planned (1.6.0). |
| Monitoring | Telescope, Pulse, Nightwatch | partial | Un panel de depuración para desarrollo, métricas de Prometheus e ids de petición. Sin panel para producción. Exportación OpenTelemetry y una página de monitorización para producción: planned (1.2.0). |
| AI tooling | AI SDK, Boost (MCP) | partial | Un servidor MCP integrado que conoce a los inquilinos. Sin SDK de LLM (not planned: usa un crate de Rust). |
| Deployment | Forge, Vapor, Cloud, Octane | partial | Un solo binario y un Dockerfile generado. Sin producto de hosting (not planned). |
| Ecosystem | Gran conjunto de paquetes oficiales y de la comunidad | partial | Mucho más pequeño. |

## Paridad con Cot

Cot es el framework de Rust con la forma más parecida: también con todo incluido, con ORM, migraciones y admin. Los dos son jóvenes, están en 0.x y tienen comunidades pequeñas.

| Función | Cot tiene | Estado | Nota |
|---|---|---|---|
| Rendimiento (mismo benchmark de blog) | 2 018 req/s índice sin caché, 9 282 detalle, 190 245 con caché; 22,6 MiB | done | Por delante: Rustango (actix) sirvió 17 401 / 27 292 / 231 975 req/s con 6,3 MiB en la misma ronda. Cot hizo más consultas por página con un pool de 10 conexiones (no configurable). Ver [benchmarks](benchmarks.md). |
| Databases | SQLite, PostgreSQL, MySQL | done | Las mismas tres. MariaDB funciona solo con el motor de migraciones antiguo. |
| Model relations | `ForeignKey` con `on_delete` y `on_update` | done | Claves foráneas, one-to-one, many-to-many y relaciones genéricas. |
| Queries | Filtros, orden, búsqueda por patrón, expresiones | done | También agregados, funciones de ventana, subconsultas, CASE y uniones. |
| Raw SQL | Una vía de escape para SELECT crudo | done | Los dos tienen una. |
| Transactions | Transacciones | done | Los dos las tienen. Ver [transacciones](transactions.md). |
| Bulk writes and upsert | Inserción masiva, insert-or-update | done | Inserción, actualización y borrado masivos, más upsert. |
| Migrations: autodetect | Generadas como archivos fuente de Rust | done | Los dos generan las migraciones desde los modelos. |
| Migrations: rollback | Rollback con ensayo en seco | done | Un rollback se planifica y se comprueban sus datos antes de ejecutarse. |
| Migrations: squash and zero downtime | Operaciones propias | done | Por delante: squash, división expand/contract, pasos de datos que se reanudan, flotas de inquilinos. |
| Admin | Integrado; cada modelo necesita los derives `AdminModel` y `Form` y un registro | done | Por delante: cada modelo está en el admin sin código extra; inlines, acciones masivas, registro de auditoría. |
| Forms | `#[derive(Form)]`, CSRF | done | Los dos. |
| Templates | Askama, comprobado en compilación | done | Tera, cargado en tiempo de ejecución. Aquí Cot va por delante: una errata en una plantilla es un error de compilación en Cot. |
| Sessions and login | Sesiones (memoria, base de datos, archivo, Redis), usuarios en base de datos | done | Sesiones en memoria o Redis, usuarios, límite de intentos de login. |
| Permissions | No aparece en la guía | done | Por delante: roles, permisos de modelo y de objeto. |
| 2FA, SSO, JWT, API keys | No aparece en la guía | done | Por delante: TOTP, passkeys, OIDC, JWT, claves de API, HMAC. |
| REST layer | Respuestas JSON | done | Por delante: ViewSets, serializadores, filtros, paginación. |
| OpenAPI | Generado (aide), con Swagger UI | done | Los dos, con Swagger UI. |
| Cache | Memoria, Redis | done | Memoria, Redis y base de datos. |
| Email | Consola, SMTP | done | Consola, SMTP, en memoria y archivo. |
| Static files | Integrado | done | Los dos. Aquí con nombres con hash y SRI. |
| Multi-tenancy | Ninguno | done | Por delante. |
| Jobs and scheduling | Ninguno | done | Por delante: colas y un planificador. |
| i18n | Ninguno | done | Por delante. |
| Real time | Ninguno | done | Por delante: WebSockets y SSE. |
| Testing | Cliente de pruebas, builder de peticiones, base de datos de prueba, datos falsos | done | Cliente de pruebas, factories, rollback por prueba, una suite en tres backends. |
| CLI | `cot new`, comandos de migración, comandos de proyecto | done | `cargo rustango new`, comandos de manage, generadores `make:*`. |
| Routing | Router propio sobre hyper, resolución inversa de URL | done | Enrutado de axum con URL con nombre y `reverse`. Ver [URL](urls.md). |
| Speed and memory | Ver el benchmark | done | Medidos lado a lado en la [página de benchmarks](benchmarks.md). |

## Contribuir

Los issues y comentarios son bienvenidos en el [repositorio de GitHub](https://github.com/ujeenet/rustango/issues). Una función que falta, una fila errónea de la tabla de arriba o una guía que no coincide con el código merecen un reporte.
