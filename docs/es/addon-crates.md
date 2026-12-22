# Crates adicionales recomendados

Rustango ya trae mucho. Algunas cosas están mejor en un crate aparte: no todas las apps las necesitan, y un arreglo puede
salir el mismo día. Un **crate** es un paquete de Rust. Añades una línea a `Cargo.toml` y Cargo lo baja de
[crates.io](https://crates.io), la tienda pública de paquetes de Rust (todo es gratis, así que es muy buena tienda).

Piensa en rustango como una cocina. El horno y la nevera vienen montados. Una gofrera es un extra: genial si haces gofres,
un estorbo si no.

## La lista

| Crate | Qué te da | Versión | Funciona con rustango |
|---|---|---|---|
| [`rustango-oidc-provider`](https://crates.io/crates/rustango-oidc-provider) | «Iniciar sesión con *Tu App*»: otras apps usan las cuentas de tu app | 0.1 | 0.97 |
| [`rustango-schedules`](https://crates.io/crates/rustango-schedules) | Trabajos a horas fijas, guardados en la base de datos, con páginas de admin para verlos y cambiarlos | 0.1 | 0.98 |
| [`rustango-dynmodels`](https://crates.io/crates/rustango-dynmodels) | Modelos dinámicos: consulta, escribe y sirve tablas que tu código no conoce al compilar | 0.1 | 0.99 |
| [`rustango-telemetry`](https://github.com/ujeenet/rustango/tree/main/crates/rustango-telemetry) | Trazas, métricas y logs, enviados a un colector de OpenTelemetry | 0.1, aún sin publicar | 0.98 |
| [`rustango-cms`](https://crates.io/crates/rustango-cms) | Un editor de páginas para sitios de contenido: árbol de páginas, vista previa en vivo, API headless | 0.5 | 0.69 |

**Mira primero la última columna.** Un extra tiene que estar hecho para la versión de rustango de tu app. Si las versiones
son distintas, Cargo descarga las dos copias de rustango y tus modelos no encajan con la copia del extra: la compilación se
detiene con errores de tipos.

## rustango-oidc-provider

**Úsalo cuando** tienes una app con usuarios y quieres que otras apps compartan esas cuentas, por ejemplo un panel, una app
móvil o una herramienta como Grafana. Tu app pasa a ser el lugar donde la gente inicia sesión, como el botón «Iniciar sesión
con Google», pero con tu nombre.

Habla OpenID Connect (OIDC), el estándar habitual para esto, así que las otras apps no necesitan nada especial. Cada tenant
tiene su propia configuración de inicio de sesión, su propia lista de apps y sus propias claves.

```toml
[dependencies]
rustango-oidc-provider = { version = "0.1", features = ["postgres"] }
```

Elige la misma base de datos que tu app: `postgres`, `mysql` o `sqlite`. Después sigue la
[guía paso a paso](https://github.com/ujeenet/rustango-oidc-provider/blob/main/docs/guide.md) del crate (en inglés).

**¿Quieres la dirección contraria**, que tus usuarios entren *con* Google o Microsoft? No necesitas ningún extra: mira
[Inicio de sesión único](sso.md).

## rustango-schedules

**Úsalo cuando** un trabajo debe ejecutarse una y otra vez: un informe cada mañana, una limpieza cada 15 minutos. Tu código
dice qué trabajos se pueden ejecutar. Las horas se cambian en el admin, sin publicar una versión nueva. Cada ejecución
empieza una sola vez, también con diez servidores.

```toml
[dependencies]
rustango-schedules = { version = "0.1", features = ["postgres", "admin-staff"] }
```

Sigue la guía: [Horarios](schedules.md). **¿Necesitas un trabajo una sola vez**, ahora o mañana? No necesitas ningún
complemento: mira [Trabajos en segundo plano](jobs.md).

## rustango-dynmodels

**Úsalo cuando** tus clientes crean sus propias tablas o campos («objetos personalizados»), o tu app debe trabajar con una
tabla de otro programa. Lee las columnas de la base de datos mientras la app funciona. Después filtras, escribes y sirves la
tabla como JSON, sin struct y sin SQL.

```toml
[dependencies]
rustango-dynmodels = { version = "0.1", features = ["postgres", "admin"] }
```

Sigue la guía: [Modelos en tiempo de ejecución](runtime-models.md). **¿Conoces las columnas al escribir el código?** No
necesitas ningún extra: escribe un [modelo](models.md) normal.

## rustango-telemetry

**Úsalo cuando** quieres ver en qué se va el tiempo de una petición lenta, o seguir una petición por varios servicios. Envía
un registro por petición, con tus propios pasos dentro, y cuenta las peticiones y su duración. Funciona con cualquier
servicio de monitorización que hable OpenTelemetry, el lenguaje común para esto.

```toml
[dependencies]
rustango-telemetry = "0.1"
```

Sigue la guía: [Telemetry](https://rustango.com/docs/guides/telemetry) (en inglés). **¿Solo quieres leer qué ha pasado?** No necesitas ningún extra: mira
[Logging](logging.md).

## rustango-cms

**Úsalo cuando** las páginas las escriben editores y no programadores. Añade un árbol de páginas, bloques con tipos, vista
previa en vivo y una API para frontends separados. Mira [cms.rustango.com](https://cms.rustango.com).

La versión publicada necesita rustango 0.69, así que empieza el sitio con esa versión o espera la próxima versión del CMS.

## Antes de añadir cualquier crate

1. Mira con qué versión de rustango funciona.
2. Lee su changelog y sus issues abiertos.
3. Ejecuta [`cargo audit`](https://crates.io/crates/cargo-audit). Te avisa de problemas de seguridad conocidos en tus
   dependencias.

Cualquier crate hecho para [axum](https://docs.rs/axum) o [tower](https://docs.rs/tower) también sirve, porque una app de
rustango es una app de axum.

¿Has hecho un extra? Abre un issue en [GitHub](https://github.com/ujeenet/rustango/issues) y lo miraremos para esta lista.
