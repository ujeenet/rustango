//! Old root paths of moved modules still resolve downstream: a plain
//! item, a glob, a path through a submodule and a trait impl. Compile
//! check only; the aliases live in `src/moved_modules.rs`.
#![allow(dead_code, unused_imports, deprecated)]

mod testkit {
    use rustango::test_factory::*;
    use rustango::test_filter::should_run;

    struct Names(Sequence<String>);

    impl rustango::test_factory::Factory for Names {
        type Item = String;
        fn build(&self) -> String {
            self.0.next()
        }
    }

    fn sub_path() -> rustango::test_assertions::query_counter::QueryCounter {
        unimplemented!()
    }

    fn gated() -> bool {
        should_run(&["fast"])
    }
}

mod text {
    use rustango::base36::int_to_base36;
    use rustango::dates::*;

    fn item() -> String {
        int_to_base36(35)
    }

    fn glob() -> &'static str {
        month_full(1)
    }

    fn sub_path() -> rustango::csv::CsvWriter {
        unimplemented!()
    }
}

#[cfg(feature = "_signing")]
mod crypto {
    use rustango::signing::Signer;
    use rustango::signing::*;

    fn item(s: Signer) -> Signer {
        s
    }

    fn glob(e: SignError) -> SignError {
        e
    }
}

#[cfg(feature = "_http_layers")]
mod middleware {
    use rustango::access_log::AccessLogRouterExt as _;
    use rustango::cors::CorsLayer;
    use rustango::rate_limit::*;

    fn item(c: CorsLayer) -> CorsLayer {
        c
    }

    fn glob(l: RateLimitLayer) -> RateLimitLayer {
        l
    }
}

#[cfg(feature = "_axum")]
mod http {
    use rustango::cookies::*;
    use rustango::errors::Message;

    fn renamed(m: Message) -> Message {
        m
    }

    fn glob(c: Cookie) -> Cookie {
        c
    }

    fn renamed_path() -> rustango::http_methods::MethodRestrictLayer {
        unimplemented!()
    }
}

mod templates {
    use rustango::sitemaps::*;
    use rustango::syndication::Feed;

    struct Pages;

    impl rustango::sitemaps::Sitemap for Pages {
        fn entries(&self) -> Vec<SitemapEntry> {
            Vec::new()
        }
    }

    fn item(f: Feed) -> Feed {
        f
    }
}

mod api {
    use rustango::pagination::*;

    fn glob(p: PageInfo) -> PageInfo {
        p
    }

    #[cfg(feature = "openapi")]
    struct Thing;

    #[cfg(feature = "openapi")]
    impl rustango::openapi::OpenApiSchema for Thing {
        fn openapi_schema() -> rustango::openapi::Schema {
            unimplemented!()
        }
    }
}

mod orm {
    use rustango::audit::*;
    use rustango::contenttypes::ContentType;

    fn item(c: ContentType) -> ContentType {
        c
    }

    fn sub_path() -> Option<rustango::contenttypes::ContentType> {
        None
    }
}

mod auth {
    #[cfg(feature = "passwords")]
    use rustango::password_hashers::*;

    #[cfg(feature = "passwords")]
    fn glob(h: Argon2idHasher) -> Argon2idHasher {
        h
    }

    #[cfg(feature = "tenancy")]
    fn renamed(
        s: rustango::session::SessionSecret,
    ) -> rustango::auth::signed_cookie::SessionSecret {
        s
    }

    #[cfg(feature = "sessions")]
    fn renamed_store(
        s: rustango::sessions::SessionStore,
    ) -> rustango::auth::session_store::SessionStore {
        s
    }
}

mod folds {
    use rustango::clock::*;

    fn glob(e: ClockError) -> ClockError {
        e
    }

    fn moved(e: rustango::clock::ClockError) -> rustango::core::clock::ClockError {
        e
    }

    #[cfg(feature = "tenancy")]
    fn into_tenancy(
        t: rustango::extractors::TenantScope,
    ) -> rustango::tenancy::extractors::TenantScope {
        t
    }
}

#[cfg(feature = "tenancy")]
mod tenant {
    use rustango::tenancy::request_tenant::*;

    fn item(t: rustango::tenancy::TenantSlug) -> rustango::core::tenant::TenantSlug {
        t
    }

    fn glob(t: RequestTenant) -> rustango::core::tenant::RequestTenant {
        t
    }

    fn sub_path(o: rustango::tenancy::Org) -> rustango::core::tenant::Org {
        o
    }
}

#[cfg(feature = "tenancy")]
mod tenancy_auth {
    use rustango::tenancy::permissions::*;

    fn glob(r: RoleId) -> rustango::auth::permissions::RoleId {
        r
    }

    fn item(u: rustango::tenancy::User) -> rustango::auth::User {
        u
    }

    fn sub_path(
        p: rustango::tenancy::principal::Principal,
        u: rustango::tenancy::middleware::AuthenticatedUser,
    ) -> (rustango::auth::Principal, rustango::auth::AuthenticatedUser) {
        (p, u)
    }
}

mod migrate_cli {
    use rustango::migrate::manage::*;

    fn item() -> fn(
        &std::path::Path,
        &str,
    ) -> Result<rustango::migrate::Migration, rustango::migrate::MigrateError> {
        rustango::migrate::manage::make_empty
    }

    fn glob() -> fn(
        &std::path::Path,
        &str,
    ) -> Result<rustango::migrate::Migration, rustango::migrate::MigrateError> {
        make_empty
    }
}
