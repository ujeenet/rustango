//! Compiles and runs the examples of the agent cards in `agents/`.
//! `tests/docs_agent_cards.rs` checks that every card is listed here.

macro_rules! cards {
    ($($name:ident = $file:literal),* $(,)?) => {
        $(
            #[doc = include_str!(concat!("../agents/", $file))]
            pub struct $name;
        )*
    };
}

cards! {
    AccountFlows = "account-flows.md",
    AdminPages = "admin-pages.md",
    AdminStaff = "admin-staff.md",
    Admin = "admin.md",
    ApiKeys = "api-keys.md",
    Cache = "cache.md",
    Database = "database.md",
    DynamicModels = "dynamic-models.md",
    Email = "email.md",
    Errors = "errors.md",
    Events = "events.md",
    Forms = "forms.md",
    HtmlViews = "html-views.md",
    HttpClient = "http-client.md",
    I18n = "i18n.md",
    Jobs = "jobs.md",
    Jwt = "jwt.md",
    LiveEvents = "live-events.md",
    Locks = "locks.md",
    LoggingMetrics = "logging-metrics.md",
    Manage = "manage.md",
    Mcp = "mcp.md",
    Middleware = "middleware.md",
    Migrations = "migrations.md",
    Models = "models.md",
    Openapi = "openapi.md",
    Passwords = "passwords.md",
    Permissions = "permissions.md",
    Queries = "queries.md",
    Schedules = "schedules.md",
    Secrets = "secrets.md",
    Serializers = "serializers.md",
    Sessions = "sessions.md",
    Sso = "sso.md",
    Storage = "storage.md",
    Telemetry = "telemetry.md",
    Tenancy = "tenancy.md",
    Testing = "testing.md",
    Transactions = "transactions.md",
    TwoFactor = "two-factor.md",
    ViewsetRoutes = "viewset-routes.md",
    Viewsets = "viewsets.md",
}
