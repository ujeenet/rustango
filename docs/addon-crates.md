# Recommended add-on crates

Rustango comes with a lot in the box. Some things are better as a separate crate: not every app needs them, and they can
ship a fix on their own day. A **crate** is a Rust package. You add one line to `Cargo.toml`, and Cargo fetches it from
[crates.io](https://crates.io), the public shop for Rust packages (everything is free, so a very good shop).

Think of rustango as a kitchen. The stove and the fridge are built in. A waffle iron is an add-on: great if you make
waffles, in the way if you don't.

## The list

| Crate | What it gives you | Version | Works with rustango |
|---|---|---|---|
| [`rustango-oidc-provider`](https://crates.io/crates/rustango-oidc-provider) | "Sign in with *Your App*": other apps use your app's accounts | 0.1 | 0.97 |
| [`rustango-schedules`](https://crates.io/crates/rustango-schedules) | Jobs at set times, kept in the database, with admin pages to see and change them | 0.1 | 0.98 |
| [`rustango-dynmodels`](https://crates.io/crates/rustango-dynmodels) | Dynamic models: query, write and serve tables your code does not know when it is compiled | 0.1 | 0.99 |
| [`rustango-telemetry`](https://github.com/ujeenet/rustango/tree/main/crates/rustango-telemetry) | Traces, metrics and logs, sent to an OpenTelemetry collector | 0.2 | 0.99, newer than 0.99.1 |
| [`rustango-cms`](https://crates.io/crates/rustango-cms) | A page editor for content sites: page tree, live preview, headless API | 0.5 | 0.69 |

**Check the last column first.** An add-on must be built for the rustango version your app uses. If the versions differ,
Cargo downloads both copies of rustango, and your models do not fit the add-on's copy: the build stops with type errors.

## rustango-oidc-provider

**Use it when** you have an app with users and want other apps to share those accounts, for example a dashboard, a mobile
app, or a tool such as Grafana. Your app becomes the place where people sign in, like the "Sign in with Google" button,
but with your name on it.

It speaks OpenID Connect (OIDC), the common standard for this, so the other apps need nothing special. Each tenant gets
its own sign-in page settings, its own list of apps and its own keys.

```toml
[dependencies]
rustango-oidc-provider = { version = "0.1", features = ["postgres"] }
```

Pick the same database as your app: `postgres`, `mysql` or `sqlite`. Then follow the crate's
[step-by-step guide](https://github.com/ujeenet/rustango-oidc-provider/blob/main/docs/guide.md).

**Do you want the other direction**, your users signing in *with* Google or Microsoft? You need no add-on: see
[Single sign-on](sso.md).

## rustango-schedules

**Use it when** a job must run again and again: a report every morning, a clean-up every 15 minutes. Your code says which
jobs may run. People change the times in the admin, without a new release. Each run starts once, also with ten servers.

```toml
[dependencies]
rustango-schedules = { version = "0.2", features = ["postgres", "admin-staff"] }
```

Follow the guide: [Schedules](schedules.md). **Do you need a job only once**, now or tomorrow? You need no add-on: see
[Background jobs](jobs.md).

## rustango-dynmodels

**Use it when** your customers make their own tables or fields ("custom objects"), or your app must work with a table of
another program. It reads the columns from the database while the app runs. Then you filter, write and serve the table as
JSON, with no struct and no SQL. With its feature `console`, people edit the rows in the admin.

```toml
[dependencies]
rustango-dynmodels = { version = "0.1", features = ["postgres", "admin"] }
```

With its feature `tables` your users also make and change such tables themselves, with relations, indexes,
views, summary tables and a history:
[Build a data warehouse](data-warehouse.md).

Follow the guide: [Runtime models](runtime-models.md). **Do you know the columns when you write the code?** You need no
add-on: write a normal [model](models.md).

## rustango-telemetry

**Use it when** you want to see where the time of a slow request goes, or follow one request through several services. It
sends one record for each request, with your own steps inside it, and counts requests and their times. Jobs, cache calls,
files, mail and sign-ins are in it too, without a line in your code. It works with any
monitoring service that speaks OpenTelemetry, the common language for this.

```toml
[dependencies]
rustango-telemetry = "0.2"
```

Follow the guide: [Telemetry](telemetry.md). **Do you only want to read what happened?** You need no add-on: see
[Logging](logging.md).

## rustango-cms

**Use it when** editors, not developers, write the pages. It adds a tree of pages, typed page blocks, live preview and an
API for separate frontends. See [cms.rustango.com](https://cms.rustango.com).

The published version needs rustango 0.69, so start a content site on that version, or wait for the next CMS release.

## Before you add any crate

1. Look at its "Works with rustango" version.
2. Read its changelog and its open issues.
3. Run [`cargo audit`](https://crates.io/crates/cargo-audit). It tells you about known security problems in your
   dependencies.

Any crate made for [axum](https://docs.rs/axum) or [tower](https://docs.rs/tower) works too, because a rustango app is an
axum app.

Did you build an add-on? Open an issue on [GitHub](https://github.com/ujeenet/rustango/issues) and we will look at it for
this list.
