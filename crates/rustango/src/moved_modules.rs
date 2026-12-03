// Old root paths of modules that moved into a group in 0.80.0. Hidden;
// removed at 1.0.0. Each alias carries its target's `#[cfg]`
// (tests/module_moves.rs checks it).

macro_rules! moved_modules {
    ($($(#[$cfg:meta])* $old:ident => $($new:ident)::+;)*) => {$(
        $(#[$cfg])*
        #[doc(hidden)]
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
}
