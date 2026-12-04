// Old root paths of modules that moved into a group in 0.80.0. Hidden,
// deprecated, removed at 1.0.0. Each alias carries its target's `#[cfg]`
// (tests/module_moves.rs checks it).

/// rustc warns on a deprecated module only where a path ends at it (a glob
/// or a module import), not on `old::Item`. New path, denied, builds:
///
/// ```
/// #![deny(deprecated)]
/// use rustango::text::dates::*;
/// assert_eq!(month_full(1), "January");
/// ```
///
/// the old path builds too:
///
/// ```
/// #![allow(deprecated)]
/// use rustango::dates::*;
/// assert_eq!(month_full(1), "January");
/// ```
///
/// and warns:
///
/// ```compile_fail
/// #![deny(deprecated)]
/// use rustango::dates::*;
/// assert_eq!(month_full(1), "January");
/// ```
macro_rules! moved_modules {
    ($($(#[$cfg:meta])* $old:ident => $($new:ident)::+;)*) => {$(
        $(#[$cfg])*
        #[doc(hidden)]
        // `deprecated(note = ..)` takes only a literal; this form takes `concat!`.
        #[deprecated = concat!(
            "moved to rustango", $("::", stringify!($new),)+
            " in 0.80.0; the old path is removed in 1.0.0"
        )]
        pub mod $old {
            // A target can be empty under some feature sets.
            #[allow(unused_imports)]
            pub use crate::$($new)::+::*;
        }
    )*};
}

moved_modules! {
    // testkit
    #[cfg(any(feature = "admin", feature = "test-client"))]
    test_client => testkit::client;
    #[cfg(any(feature = "admin", feature = "test-client"))]
    test_server => testkit::server;
    test_assertions => testkit::assertions;
    test_filter => testkit::filter;
    test_data => testkit::data;
    test_factory => testkit::factory;
    #[cfg(feature = "config")]
    test_settings => testkit::settings;
    test_db => testkit::db;
    // text
    numberformat => text::numberformat;
    timesince => text::timesince;
    dateformat => text::dateformat;
    dateparse => text::dateparse;
    dates => text::dates;
    http_date => text::http_date;
    base36 => text::base36;
    base62 => text::base62;
    #[cfg(feature = "_rand")]
    lorem => text::lorem;
    csv => text::csv;
    // crypto
    #[cfg(feature = "_signing")]
    signing => crypto::signing;
    #[cfg(feature = "signed_url")]
    signed_url => crypto::signed_url;
    #[cfg(feature = "secrets")]
    secrets => crypto::secrets;
    #[cfg(any(feature = "csrf", feature = "passkey", feature = "oauth2"))]
    sealed => crypto::sealed;
    #[cfg(feature = "_rand")]
    random => crypto::random;
    // middleware
    #[cfg(feature = "_http_layers")]
    cors => middleware::cors;
    #[cfg(feature = "_http_layers")]
    rate_limit => middleware::rate_limit;
    #[cfg(all(feature = "admin", feature = "cache"))]
    rate_limit_cache => middleware::rate_limit_cache;
    #[cfg(feature = "_http_layers")]
    request_id => middleware::request_id;
    #[cfg(feature = "_http_layers")]
    ip_filter => middleware::ip_filter;
    #[cfg(feature = "_http_layers")]
    host_validation => middleware::host_validation;
    #[cfg(feature = "_http_layers")]
    ssl_redirect => middleware::ssl_redirect;
    #[cfg(feature = "_http_layers")]
    body_limit => middleware::body_limit;
    #[cfg(feature = "_http_layers")]
    request_timeout => middleware::request_timeout;
    #[cfg(feature = "_axum")]
    atomic_request => middleware::atomic_request;
    #[cfg(feature = "_http_layers")]
    real_ip => middleware::real_ip;
    #[cfg(all(feature = "admin", feature = "cache"))]
    idempotency => middleware::idempotency;
    #[cfg(feature = "admin")]
    maintenance => middleware::maintenance;
    #[cfg(feature = "admin")]
    trailing_slash => middleware::trailing_slash;
    #[cfg(feature = "admin")]
    method_override => middleware::method_override;
    #[cfg(feature = "_http_layers")]
    security_headers => middleware::security_headers;
    #[cfg(any(feature = "admin", feature = "csp-nonce"))]
    csp_nonce => middleware::csp_nonce;
    #[cfg(feature = "compression")]
    compression => middleware::compression;
    #[cfg(feature = "_http_layers")]
    etag => middleware::etag;
    #[cfg(feature = "_http_layers")]
    access_log => middleware::access_log;
    #[cfg(feature = "_http_layers")]
    tenant_log => middleware::tenant_log;
    #[cfg(feature = "_http_layers")]
    tracing_layer => middleware::tracing_layer;
    #[cfg(feature = "admin")]
    server_timing => middleware::server_timing;
    #[cfg(all(feature = "admin", feature = "tenancy"))]
    debug_panel => middleware::debug_panel;
    #[cfg(all(feature = "admin", feature = "tenancy"))]
    livereload => middleware::livereload;
    // http
    #[cfg(feature = "_axum")]
    errors => http::error_pages;
    #[cfg(feature = "_axum")]
    api_errors => http::api_errors;
    #[cfg(feature = "admin")]
    problem_details => http::problem_details;
    content_negotiation => http::content_negotiation;
    cookies => http::cookies;
    #[cfg(feature = "_axum")]
    http_methods => http::methods;
    #[cfg(feature = "_http_layers")]
    http_query => http::query_string;
    #[cfg(feature = "admin")]
    params => http::params;
    #[cfg(feature = "template_views")]
    shortcuts => http::shortcuts;
    #[cfg(feature = "_axum")]
    redirects => http::redirects;
    urls => http::urls;
    url_codec => http::url_codec;
    #[cfg(feature = "admin")]
    csv_response => http::csv_response;
    #[cfg(all(feature = "_signing", feature = "_axum"))]
    messages => http::messages;
    #[cfg(feature = "sse")]
    sse => http::sse;
    #[cfg(feature = "websocket")]
    ws => http::ws;
    #[cfg(feature = "webhook")]
    webhook => http::webhook;
    #[cfg(feature = "http-client")]
    http_client => http::http_client;
    #[cfg(any(
        feature = "webhook-delivery",
        feature = "oauth2",
        feature = "http-client"
    ))]
    outbound => http::outbound;
    #[cfg(feature = "_http_layers")]
    static_files => http::static_files;
    #[cfg(feature = "_http_layers")]
    health => http::health;
    // templates
    #[cfg(feature = "template_views")]
    template_views => templates::views;
    #[cfg(feature = "_tera")]
    template_debug => templates::debug;
    #[cfg(all(feature = "_tera", feature = "_axum"))]
    template_context_processors => templates::context_processors;
    #[cfg(feature = "_tera")]
    template_extensions => templates::extensions;
    #[cfg(feature = "template_views")]
    default_filters => templates::default_filters;
    #[cfg(feature = "template_views")]
    humanize => templates::humanize;
    sitemaps => templates::sitemaps;
    syndication => templates::syndication;
    #[cfg(feature = "_axum")]
    flatpages => templates::flatpages;
    // api
    #[cfg(feature = "serializer")]
    serializer => api::serializer;
    #[cfg(feature = "openapi")]
    openapi => api::openapi;
    jsonapi => api::jsonapi;
    #[cfg(feature = "admin")]
    api_version => api::api_version;
    pagination => api::pagination;
    #[cfg(any(feature = "admin", feature = "tenancy"))]
    viewset => api::viewset;
    // orm
    audit => orm::audit;
    contenttypes => orm::contenttypes;
    soft_delete => orm::soft_delete;
    composite_pk => orm::composite_pk;
    inheritance => orm::inheritance;
    manager => orm::manager;
    #[cfg(feature = "casts")]
    casts => orm::casts;
    prunable => orm::prunable;
    fixtures => orm::fixtures;
    databases => orm::databases;
    #[cfg(feature = "signals")]
    signals => orm::signals;
    // auth
    #[cfg(any(feature = "admin", feature = "template_views"))]
    access => auth::access;
    #[cfg(feature = "passwords")]
    passwords => auth::passwords;
    password_hashers => auth::password_hashers;
    password_validators => auth::password_validators;
    #[cfg(feature = "jwt")]
    jwt => auth::jwt;
    jti_store => auth::jti_store;
    #[cfg(feature = "totp")]
    totp => auth::totp;
    #[cfg(feature = "passkey")]
    passkey => auth::passkey;
    #[cfg(feature = "hmac-auth")]
    hmac_auth => auth::hmac_auth;
    #[cfg(feature = "api_keys")]
    api_keys => auth::api_keys;
    #[cfg(feature = "_axum")]
    bearer => auth::bearer;
    #[cfg(feature = "_axum")]
    auth_decorators => auth::decorators;
    #[cfg(feature = "auth_flows")]
    auth_flows => auth::flows;
    #[cfg(feature = "tenancy")]
    permissions => auth::permissions;
    #[cfg(feature = "admin")]
    object_permissions => auth::object_permissions;
    #[cfg(feature = "cache")]
    account_lockout => auth::account_lockout;
    #[cfg(any(feature = "config", feature = "tenancy"))]
    login_field => auth::login_field;
    #[cfg(feature = "admin")]
    login_throttle => auth::login_throttle;
    #[cfg(feature = "oauth2")]
    oauth2 => auth::oauth2;
    #[cfg(any(
        feature = "admin",
        feature = "tenancy",
        feature = "csrf",
        feature = "sse"
    ))]
    session => auth::signed_cookie;
    #[cfg(feature = "sessions")]
    sessions => auth::session_store;
    #[cfg(feature = "sso")]
    sso => auth::sso;
    // query
    list_params => query::list_params;
    // core
    validators => core::validators;
    task_context => core::task_context;
    clock => core::clock;
    // cache
    #[cfg(feature = "cache")]
    cache_fragment => cache::fragment;
    #[cfg(feature = "cache-page")]
    cache_page => cache::page;
    #[cfg(feature = "cache")]
    feature_flags => cache::feature_flags;
    #[cfg(feature = "cache")]
    distributed_lock => cache::distributed_lock;
    // email
    #[cfg(all(feature = "email", feature = "jobs"))]
    email_jobs => email::jobs;
    #[cfg(all(feature = "email", feature = "admin"))]
    mailable => email::mailable;
    #[cfg(all(feature = "email", feature = "admin"))]
    email_templates => email::templates;
    // jobs
    #[cfg(feature = "webhook-delivery")]
    webhook_delivery => jobs::webhook_delivery;
    // storage
    #[cfg(feature = "uploads")]
    uploads => storage::uploads;
    // server
    shutdown => server::shutdown;
    #[cfg(feature = "_http_layers")]
    welcome => server::welcome;
    // tenancy
    #[cfg(feature = "tenancy")]
    extractors => tenancy::extractors;
}
