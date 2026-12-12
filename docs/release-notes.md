# Release notes

Every user-visible change ships with a changelog entry. This page is the route to them, because until now the docs site had none — a reader here could see version-labelled headings inside guides and nothing else, which is how a heading pinned to 0.42 came to read as "the docs stopped in 0.42".

## Where the notes live

| What | Where | Best for |
|---|---|---|
| Full history, every version | [`CHANGELOG.md`](https://github.com/ujeenet/rustango/blob/main/CHANGELOG.md) | "when did this change, and what else moved with it" |
| One page per version | [GitHub Releases](https://github.com/ujeenet/rustango/releases) | "what is in the version I just upgraded to" |
| What is on the API right now | [docs.rs/rustango](https://docs.rs/rustango) | signatures, per-item docs |

The changelog is the source; a release page is the same content for a single version. Both are English only.

## How to read an entry

Entries are grouped under `Added`, `Changed`, `Fixed`, `Removed` and `Security`, newest version first, following [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

Two conventions worth knowing:

- **Entries say why, not just what.** An entry that changes behaviour explains what used to happen, because that is what tells you whether it affects you.
- **Older entries name an issue.** The number in brackets links the discussion that produced the change, which usually has more detail than the entry has room for.

## Releases

Newest first. Each entry links [UPGRADING.md](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md) for the steps and the GitHub release page for the full notes.

### 0.95.0 (2026-12-12)

The last release that breaks the API before 1.0.0. Thanks to Aleksandr Pastukhanov, who led migrations engine v2. [Upgrading](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md#0950) · [Release page](https://github.com/ujeenet/rustango/releases/tag/v0.95.0)

- Upgrade step: roles have a `managed` flag, false on existing rows. After `migrate`, run `manage adopt-role <tenant> <name>` for each role your seeds or SSO role maps name.
- Engine v2 is the default migration engine. Engine v1 is frozen for 1.x: bug fixes only, and MariaDB projects stay on it.
- Schema aliases: `#[rustango(schema = "...")]` puts a model on a table in another database or schema, resolved per tenant through `[tenancy.schema_aliases]`.
- One grant rule: a non-superuser grants only codenames they hold. Grant changes are audited, and the grant helpers take a `Grantor`.
- Secure defaults: the tenant admin needs `auth.access_admin`, the MCP routers need an explicit auth choice, and the grant tables are `admin_only`.

### 0.90.0 (2026-12-05)

[Upgrading](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md#0900) · [Release page](https://github.com/ujeenet/rustango/releases/tag/v0.90.0)

- sqlx 0.9, Tera 2 and reqwest 0.13. The minimum Rust version is 1.94.
- The default feature set is slimmer. `batteries` keeps the full old set.
- Tenancy code is generic over one sealed `TenantDb` trait (Postgres, MySQL, SQLite).
- `ExecError::is_not_found()` and `ExecError::db_code()` replace matching on driver errors.
- `manage check --templates` reports template syntax errors with file and line, without a database.

### 0.80.0 (2026-12-04)

[Upgrading](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md#0800) · [Release page](https://github.com/ujeenet/rustango/releases/tag/v0.80.0)

- Root modules moved into groups (`testkit`, `text`, `crypto`, `middleware`, `http`, `templates`, `api`, `orm`, `auth`). The old paths are deprecated.
- Every deprecated item from earlier releases is removed.
- Public enums and output-only structs are `#[non_exhaustive]`.
- The permission API takes typed ids, `UserId` and `RoleId`.
- JWT revocations default to a shared database store, so a logout reaches every replica.

## Versioning

The project follows [SemVer](https://semver.org/) from 1.0.0. What that promises, and what it leaves out, is on [Stability](stability.md): patches fix bugs only, minors add features and deprecate, and breaking changes wait for a major.

Before 1.0.0 (the 0.x releases) a minor version can still change an API. 0.95.0 is the last release meant to break the API, and every break in the 0.9x releases is listed with its fix in [UPGRADING.md](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md). Pin a version you have tested rather than a range.

Two versions were yanked. `0.51.0` and `0.51.1` promised a migration reconcile that never fired against a real database; upgrade straight to `0.51.2` or later, which fixes both. See [Migrations](migrations.md) for what to do if you are on one of them.

## Upgrading

Bump the pin, run your tests, and read the `Changed` and `Removed` entries for every version you skipped — not just the one you land on. Most upgrades are a version bump and nothing else.

If a model changed, `cargo run -- dbmigrate make --check` (engine v1: `makemigrations`) shows you what moved before anything touches the database.
