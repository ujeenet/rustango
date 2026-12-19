# Tareas comunes

Respuestas cortas a «¿cómo hago …?». Cada respuesta ocupa una línea y enlaza a la
página con el código. Las páginas parten de la aplicación de
[Primeros pasos](getting-started.md).

## Tabla de contenidos

- [Tareas](#tareas)
- [Más recetas: el recetario](#más-recetas-el-recetario)

## Tareas

| Tarea | Respuesta | Leer |
|---|---|---|
| Registrar un usuario | Comprueba la contraseña con `passwords::strength_score`, hashéala con `passwords::hash` y guarda el hash en la fila del usuario. | [Primeros pasos, Paso 14](getting-started.md#paso-14-registro-inicio-de-sesión-y-autenticación-jwt) · [Hashear al registrarse](auth-passwords.md#hashear-al-registrarse) |
| Iniciar sesión | Comprueba la contraseña con `passwords::verify` y después abre una sesión o emite un JWT. | [Primeros pasos, Paso 14](getting-started.md#paso-14-registro-inicio-de-sesión-y-autenticación-jwt) · [Verificar al iniciar sesión](auth-passwords.md#verificar-al-iniciar-sesión) · [Sesiones](auth-sessions.md) |
| Restablecer una contraseña | `PasswordReset::issue` crea un enlace firmado para enviar por correo. `confirm_password_reset_single_use_into` lo comprueba una sola vez y guarda el nuevo hash en tu tabla de usuarios. | [Restablecimiento de contraseña](auth-flows.md#restablecimiento-de-contraseña) · [Ejemplo completo](auth-flows.md#ejemplo-completo-una-sola-base-de-datos) |
| Verificar una dirección de correo | `EmailVerification::issue` crea un enlace firmado. Al hacer clic, `verify_single_use` devuelve el id del usuario y la dirección; la columna «verificado» la marcas tú. | [Verificación de correo electrónico](auth-flows.md#verificación-de-correo-electrónico) · [Ejemplo completo](auth-flows.md#ejemplo-completo-una-sola-base-de-datos) |
| Iniciar sesión con un código de un solo uso | Para el código de 6 dígitos de una app de autenticación, compruébalo con `totp::verify`. Para un enlace de un clic por correo, usa `MagicLink` y `verify_single_use`. | [Autenticación de dos factores (TOTP)](security.md#añadir-autenticación-de-dos-factores-totp) · [Inicio de sesión por enlace mágico](auth-flows.md#inicio-de-sesión-por-enlace-mágico) |
| Subir a S3 desde el navegador | `MediaManager::begin_upload` devuelve un PUT prefirmado. El navegador envía el archivo directo al bucket con todas las cabeceras de `ticket.headers`; la regla CORS del bucket debe permitirlas. | [La biblioteca de medios](files.md#la-biblioteca-de-medios) · [Almacenamiento compatible con S3](files.md#producción-almacenamiento-compatible-con-s3) |
| Subir un archivo | `save_uploads` comprueba el archivo y lo escribe en un `Storage`; tú guardas la clave devuelta en un modelo. | [Subir un avatar de principio a fin](files.md#subir-un-avatar-de-principio-a-fin) |
| Enviar un correo | Construye un `Email`, elige un mailer y llama a `email.send(&mailer)`. | [Enviar correo](email.md#paso-1--construye-un-correo) |
| Ejecutar un trabajo en segundo plano | Implementa `Job`, regístralo en una cola, arranca la cola y llama a `dispatch` desde un handler. | [Trabajos en segundo plano](jobs.md#paso-1--definir-un-trabajo) |
| Probar una vista | Envuelve tu router en un `TestClient` y envía peticiones en el proceso, sin servidor. | [Pruebas](testing.md#paso-1--controla-tu-aplicación-con-testclient) |
| Hacer la app más rápida | Deja mimalloc activado, ajusta el pool a la base de datos y mide con `oha` antes y después. | [Hacer Rustango rápido en axum](speed-tuning.md) · [Ajuste de la base de datos](database-tuning.md) |
| Usar el ORM desde actix-web | Desactiva las features por defecto, llama a `configure_pools` antes de `Pool::connect` y comparte un solo `Pool` con `web::Data`. | [Rustango con actix-web](actix-web.md) |
| Desplegar | Define `RUSTANGO_ENV=prod`, ejecuta `dbmigrate apply` y `check --deploy`, y compila con `cargo build --release`. | [Primeros pasos, Paso 18](getting-started.md#paso-18-desplegar-a-producción) · [Auditar antes de desplegar](security.md#auditar-antes-de-desplegar) · [Desplegar en Kubernetes](deploying-kubernetes.md) |

## Más recetas: el recetario

El [recetario](https://github.com/ujeenet/rustango/blob/main/crates/rustango/examples/cookbook_blog/COOKBOOK.md)
(en inglés) es una aplicación de blog ejecutable con recetas para modelos, el ORM,
migraciones, el admin, APIs REST, multi-tenancy y más. Las recetas están
respaldadas por tests. Para multi-tenancy en sí, empieza por
[Multi-tenancy](tenancy.md).
