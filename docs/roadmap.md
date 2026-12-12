# Roadmap and feature status

This page says where Rustango is going and how complete each feature is today. The status table is checked against the code and the guides of the 0.95.0 release; when a row and the code disagree, the code wins and the row is a bug you can report.

## Roadmap

The goal is to finish the work that has to happen before 1.0 and stabilise it before the end of 2026, then ship 1.0.0 with the promise on the [stability page](stability.md). These are goals, not guarantees: a release can move, shrink or be split if a fix needs more time.

| Release | Goal |
|---|---|
| 0.95.0 | The last release that is allowed to break the API. [UPGRADING.md](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md) lists each break and its fix. |
| 0.96.0 | Migrations and jobs reliability, and tenant database logins. |
| 0.97.0 | ORM reporting (expression aggregates, group by date, join projections), the jobs API, and one error format. |
| 0.98.0 | Docs, developer experience and CI quality. |
| 1.0.0 | axum 0.9 and the API freeze. |
| 1.1 | Permission sources and shared single sign-on. |

Until 1.0.0 a 0.x minor can break things, so pin a version you have tested.

## Feature status

Status values:

- **done**: works on the backends named in the note and is covered by a guide.
- **partial**: works, with a gap or a limit named in the note.
- **planned**: not built yet; the note says where it is planned.
- **not planned**: no plan for now.

| Area | Feature | Status | Note |
|---|---|---|---|
| ORM | Models, relations, filters, transactions, soft delete | done | PostgreSQL, MySQL 8 and SQLite from one model. See the [ORM guide](orm.md). |
| ORM | Aggregates, window functions, SQL functions | done | Trigonometric functions are missing; use the raw SQL escape hatch. |
| ORM | Expression aggregates, group by date, join projections | planned | 0.97.0. |
| ORM | JSON columns | partial | `json_contains` works on PostgreSQL and MySQL, not on SQLite. A path extract is text on every backend, so numeric comparisons go through a cast. |
| Migrations | Engine v2 (`dbmigrate`) | done | Recommended. PostgreSQL, SQLite and MySQL 8.0.16+. See [migrations v2](migrations-v2.md). |
| Migrations | Engine v1 (`makemigrations`, `migrate`) | done | Frozen: kept for MariaDB and for projects not yet switched; `dbmigrate adopt` moves a project to v2. |
| Migrations | Reliability work | planned | 0.96.0. |
| Multi-tenancy | Schema mode | done | PostgreSQL only; a login role per tenant. See [multi-tenancy](tenancy.md). |
| Multi-tenancy | Database mode | done | PostgreSQL, MySQL and SQLite; databases and logins made on a saved server (see [tenant databases](tenant-databases.md)). |
| Multi-tenancy | Schema aliases | done | A model can live in another schema or database; changing the rule for existing tenants is not supported. |
| Multi-tenancy | Tenant database logins | partial | Logins exist today; more work in 0.96.0. |
| REST | ViewSets, serializers, pagination, filters | done | See [ViewSets](viewsets.md) and [serializers](serializers.md). |
| REST | One error format across the API | partial | Planned in 0.97.0. |
| REST | GraphQL | planned | 1.x or later. |
| OpenAPI | Spec generated from ViewSets | done | Behind the `openapi` feature. See [OpenAPI](openapi.md). |
| Auth | Sessions, passwords, login throttling | done | See [sessions](auth-sessions.md) and [passwords](auth-passwords.md). |
| Auth | JWT: HS256, and RS256/ES256 with JWKS | done | The public-key forms are opt-in (`jwt-asym`, `jwt-jwks`). See [JWT](auth-jwt.md). |
| Auth | API keys and HMAC | done | See [API keys](auth-api-keys.md) and [HMAC](auth-hmac.md). |
| Auth | Passkeys (WebAuthn) and TOTP | done | Behind the `passkey` and `totp` features. See [security](security.md). |
| Auth | SSO with OIDC and built-in providers | done | See [SSO](sso.md). |
| Auth | Permission sources, shared SSO | planned | 1.1. |
| Admin | Auto-admin, audit log, permissions | done | Operators of a multi-tenant app get an [operator console](operator-console.md). |
| Jobs | Queue (memory or database) and scheduler | done | The database queue runs on PostgreSQL, MySQL 8 and SQLite. See [jobs](jobs.md). |
| Jobs | Jobs API changes | planned | 0.97.0. |
| Caching | In-memory, Redis and database backends | done | Redis is behind `cache-redis`. See [caching](caching.md). |
| Storage | Local disk, S3-compatible, Azure Blob | done | See [files](files.md). |
| Email | Console, SMTP and in-memory backends | done | SMTP is behind `email-smtp`. See [email](email.md). |
| Webhooks | Signature checks and queued delivery | done | Behind `webhook` and `webhook-delivery`. |
| Rate limiting | Per IP, user, API key or header | done | A shared limit across processes needs the Redis cache. See [middleware](middleware.md). |
| i18n | Catalogs, plurals, locale resolution | done | See [i18n](i18n.md). |
| Templates | Server-rendered views | done | Tera templates. See [HTML views](html-views.md). |
| Real time | WebSockets and SSE | done | See [WebSockets and SSE](websockets.md). |
| AI agents | Built-in MCP server | done | Behind the `mcp` feature. See [MCP](mcp.md). |
| Testing | Test client, factories, database helpers | done | Test client behind `admin` or `test-client`. See [testing](testing.md). |
| Deployment | Kubernetes guidance | done | [Deploying on Kubernetes](deploying-kubernetes.md): Job or boot migrate, probes, exit codes, PgBouncer and fleet rollouts, tested with real replicas on all three backends. No Helm chart. |
| Databases | PostgreSQL | done | The default backend. |
| Databases | MySQL 8 | done | Engine v2 needs 8.0.16 or later. |
| Databases | SQLite | done | 3.35 or later, bundled. |
| Databases | MariaDB | partial | Runs on the MySQL driver with migrations engine v1 only; engine v2 refuses it. |
| Databases | MongoDB | planned | Low priority. |
| Models | Models defined at run time | not planned | Models are Rust types checked at compile time. |

## Contributing

Issues and feedback are welcome in the [GitHub repository](https://github.com/ujeenet/rustango/issues). A missing feature, a wrong row in the table above or a guide that does not match the code are all worth a report.
