//! Tenant keys of the app cache, locks, idempotency, pages, rate limits,
//! sessions, flags, permits, stamps and spent token ids: `tenant:#org:<id>:<slug>:<area>:<rest>`. Login throttle,
//! lockout and the MCP key cache keep their own layout.
//!
//! Global keys keep their old bytes, and none of them can start with `tenant:`.

use super::TENANT_PREFIX;
#[cfg(feature = "tenancy")]
use crate::core::tenant::TenantSlug;

/// What a key is for. Each area is its own subtree under a tenant, so a tenant
/// app `clear()` never frees its locks or idempotency markers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // Which areas a build writes depends on its features.
pub(crate) enum Area {
    App,
    Lock,
    Idem,
    Page,
    Rl,
    Flag,
    Session,
    Jti,
    Permit,
    Stamp,
}

impl Area {
    fn name(self) -> &'static str {
        match self {
            Self::App => "app",
            Self::Lock => "lock",
            Self::Idem => "idem",
            Self::Page => "page",
            Self::Rl => "rl",
            Self::Flag => "flag",
            Self::Session => "session",
            Self::Jti => "jti",
            Self::Permit => "permit",
            Self::Stamp => "stamp",
        }
    }

    /// Global keys with no area name: app keys, and page and rate-limit keys,
    /// which start with their layer's own prefix.
    fn bare(self) -> bool {
        matches!(self, Self::App | Self::Page | Self::Rl)
    }
}

/// Who a key belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum KeySpace {
    Global,
    #[cfg(feature = "tenancy")]
    Tenant(TenantSlug),
}

/// Put in front of a global key that would start with `tenant:` (or with this).
const ESCAPE: char = '~';

impl KeySpace {
    /// The key of `rest` in `area`.
    pub(crate) fn key(&self, area: Area, rest: &str) -> String {
        match self {
            // An escaped bare key starts `~~` or `~tenant:`, never `~jti:`, so no
            // app key reaches a spent token id.
            Self::Global if area == Area::Jti => format!("{ESCAPE}{}:{rest}", area.name()),
            Self::Global => {
                // The name is escaped in every area: a global key must never
                // start with `tenant:<ns>:`, a tenant's key space.
                // Injective: `~` names get one more, so no two keys meet.
                let tenant_like = rest
                    .strip_prefix(TENANT_PREFIX)
                    .is_some_and(|r| r.starts_with(':'));
                let rest = if tenant_like || rest.starts_with(ESCAPE) {
                    format!("{ESCAPE}{rest}")
                } else {
                    rest.to_owned()
                };
                if area.bare() {
                    rest
                } else {
                    format!("{}:{rest}", area.name())
                }
            }
            #[cfg(feature = "tenancy")]
            Self::Tenant(t) => format!("{TENANT_PREFIX}:{}:{}:{rest}", t.namespace(), area.name()),
        }
    }

    /// The request's space: its tenant, else global (no tenant matched, or none
    /// mounted). `Err` is the answer when resolution failed: nothing may be
    /// shared then.
    #[cfg(feature = "_axum")]
    #[allow(clippy::unused_async)]
    // Its callers (idempotency, the page cache) need `admin`.
    #[cfg_attr(not(feature = "admin"), allow(dead_code))]
    pub(crate) async fn of_request(
        _parts: &mut axum::http::request::Parts,
    ) -> Result<Self, axum::response::Response> {
        #[cfg(feature = "tenancy")]
        {
            use crate::core::tenant::RequestTenant;
            match RequestTenant::resolve(_parts).await {
                RequestTenant::Tenant(t) => Ok(Self::Tenant(t)),
                RequestTenant::Unknown => Err(crate::core::tenant::refusal(&_parts.extensions)),
                _ => Ok(Self::Global),
            }
        }
        #[cfg(not(feature = "tenancy"))]
        Ok(Self::Global)
    }

    /// The tenant's `#org:<id>:<slug>`; `None` for global.
    #[cfg_attr(not(feature = "admin"), allow(dead_code))]
    pub(crate) fn namespace(&self) -> Option<String> {
        match self {
            Self::Global => None,
            #[cfg(feature = "tenancy")]
            Self::Tenant(t) => Some(t.namespace()),
        }
    }

    #[cfg(feature = "tenancy")]
    pub(crate) fn tenant(&self) -> Option<&TenantSlug> {
        match self {
            Self::Global => None,
            Self::Tenant(t) => Some(t),
        }
    }

    /// Every key of this tenant, in every area, starts with this. Empty for global.
    #[cfg(feature = "tenancy")]
    pub(crate) fn purge_prefixes(&self) -> Vec<String> {
        self.namespace()
            .map_or_else(Vec::new, |ns| vec![format!("{TENANT_PREFIX}:{ns}:")])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AREAS: [Area; 10] = [
        Area::App,
        Area::Lock,
        Area::Idem,
        Area::Page,
        Area::Rl,
        Area::Flag,
        Area::Session,
        Area::Jti,
        Area::Permit,
        Area::Stamp,
    ];

    /// No app, page or rate-limit key is a global spent-token key.
    #[test]
    fn no_bare_key_reaches_a_spent_token_id() {
        let jti = KeySpace::Global.key(Area::Jti, "x");
        assert_eq!(jti, "~jti:x");
        for area in [Area::App, Area::Page, Area::Rl] {
            for rest in ["jti:x", "~jti:x", "~~jti:x", "tenant:x"] {
                let k = KeySpace::Global.key(area, rest);
                assert!(!k.starts_with("~jti:"), "{area:?} {rest}: {k}");
            }
        }
    }

    /// Global keys are byte for byte what each module wrote before.
    #[test]
    fn global_keys_are_unchanged() {
        let got: Vec<String> = AREAS
            .iter()
            .map(|a| KeySpace::Global.key(*a, "x:1"))
            .collect();
        assert_eq!(
            got,
            [
                "x:1",
                "lock:x:1",
                "idem:x:1",
                "x:1",
                "x:1",
                "flag:x:1",
                "session:x:1",
                "~jti:x:1",
                "permit:x:1",
                "stamp:x:1"
            ]
        );
    }

    /// No global key, bare or not, can land in a tenant's keyspace.
    #[test]
    fn a_global_key_never_starts_with_tenant() {
        for area in AREAS {
            for rest in ["tenant:#org:1:acme:session:s", "~tenant:x", "~", "tenant:"] {
                let k = KeySpace::Global.key(area, rest);
                assert!(!k.starts_with("tenant:"), "{area:?} {rest}: {k}");
            }
        }
        let app = |r| KeySpace::Global.key(Area::App, r);
        assert_eq!(app("tenant:#org:1:acme:app:k"), "~tenant:#org:1:acme:app:k");
        assert_eq!(app("~tenant:x"), "~~tenant:x");
        assert_eq!(app("~"), "~~");
        assert_eq!(app("tenantx"), "tenantx");
        // A global lock never takes a key in a tenant's space.
        let lock = KeySpace::Global.key(Area::Lock, "tenant:#org:1:acme:j");
        assert_eq!(lock, "lock:~tenant:#org:1:acme:j");
        assert_eq!(KeySpace::Global.key(Area::Lock, "~j"), "lock:~~j");
        assert_eq!(KeySpace::Global.key(Area::Page, "tenant|p"), "tenant|p");
    }

    /// The tenant layout of every area.
    #[cfg(feature = "tenancy")]
    #[test]
    fn tenant_keys_have_one_layout() {
        let acme = KeySpace::Tenant(crate::core::tenant::TenantSlug::new(1, "acme"));
        let got: Vec<String> = AREAS.iter().map(|a| acme.key(*a, "x:1")).collect();
        assert_eq!(
            got,
            [
                "tenant:#org:1:acme:app:x:1",
                "tenant:#org:1:acme:lock:x:1",
                "tenant:#org:1:acme:idem:x:1",
                "tenant:#org:1:acme:page:x:1",
                "tenant:#org:1:acme:rl:x:1",
                "tenant:#org:1:acme:flag:x:1",
                "tenant:#org:1:acme:session:x:1",
                "tenant:#org:1:acme:jti:x:1",
                "tenant:#org:1:acme:permit:x:1",
                "tenant:#org:1:acme:stamp:x:1",
            ]
        );
        assert!(KeySpace::Global.purge_prefixes().is_empty());
        assert_eq!(acme.purge_prefixes(), ["tenant:#org:1:acme:"]);
    }
}
