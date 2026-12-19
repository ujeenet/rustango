# Common tasks

Short answers to "how do I …?". Each answer is one line and links to the page
with the code. The pages assume the app from
[Getting started](getting-started.md).

## Table of contents

- [Tasks](#tasks)
- [More recipes: the cookbook](#more-recipes-the-cookbook)

## Tasks

| Task | Answer | Read |
|---|---|---|
| Sign up a user | Check the password with `passwords::strength_score`, hash it with `passwords::hash`, and store the hash on the user row. | [Getting started, Step 14](getting-started.md#step-14-add-sign-up-login-and-jwt-authentication) · [Hashing on signup](auth-passwords.md#hashing-on-signup) |
| Log in | Check the password with `passwords::verify`, then start a session or issue a JWT. | [Getting started, Step 14](getting-started.md#step-14-add-sign-up-login-and-jwt-authentication) · [Verifying on login](auth-passwords.md#verifying-on-login) · [Sessions](auth-sessions.md) |
| Reset a password | `PasswordReset::issue` makes a signed link to email. `confirm_password_reset_single_use_into` checks it once and stores the new hash in your user table. | [Password reset](auth-flows.md#password-reset) · [Complete example](auth-flows.md#complete-example-one-database) |
| Verify an email address | `EmailVerification::issue` makes a signed link. On click, `verify_single_use` gives back the user id and the address; you set your own "verified" column. | [Email verification](auth-flows.md#email-verification) · [Complete example](auth-flows.md#complete-example-one-database) |
| Sign in with a one-time code | For the 6-digit code from an authenticator app, check it with `totp::verify`. For an emailed one-click link, use `MagicLink` and `verify_single_use`. | [Two-factor auth (TOTP)](security.md#adding-two-factor-auth-totp) · [Magic-link login](auth-flows.md#magic-link-login) |
| Upload to S3 from the browser | `MediaManager::begin_upload` returns a presigned PUT. The browser sends the file straight to the bucket with every header in `ticket.headers`, so the bucket's CORS rule must allow them. | [The media library](files.md#the-media-library) · [S3-compatible storage](files.md#production-s3-compatible-storage) |
| Upload a file | `save_uploads` checks the file and writes it to a `Storage`; you save the returned key on a model. | [Upload an avatar, end to end](files.md#upload-an-avatar-end-to-end) |
| Send an email | Build an `Email`, pick a mailer, and call `email.send(&mailer)`. | [Sending email](email.md#step-1--build-an-email) |
| Run a background job | Implement `Job`, register it on a queue, start the queue, and `dispatch` from a handler. | [Background jobs](jobs.md#step-1--define-a-job) |
| Test a view | Wrap your router in `TestClient` and send requests in process, with no server. | [Testing](testing.md#step-1--drive-your-app-with-testclient) |
| Make the app faster | Keep mimalloc on, size the pool to the database, and measure with `oha` before and after. | [Making Rustango fast on axum](speed-tuning.md) · [Database tuning](database-tuning.md) |
| Use the ORM from actix-web | Turn off default features, call `configure_pools` before `Pool::connect`, and share one `Pool` through `web::Data`. | [Rustango with actix-web](actix-web.md) |
| Deploy | Set `RUSTANGO_ENV=prod`, run `dbmigrate apply` and `check --deploy`, then build with `cargo build --release`. | [Getting started, Step 18](getting-started.md#step-18-deploy-to-production) · [Auditing before you deploy](security.md#auditing-before-you-deploy) · [Deploying on Kubernetes](deploying-kubernetes.md) |

## More recipes: the cookbook

The [cookbook](https://github.com/ujeenet/rustango/blob/main/crates/rustango/examples/cookbook_blog/COOKBOOK.md)
is a runnable blog app with recipes for models, the ORM, migrations, the
admin, REST APIs, multi-tenancy and more. The recipes are backed by tests.
For multi-tenancy itself, start with [Multi-tenancy](tenancy.md).
