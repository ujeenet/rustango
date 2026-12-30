//! The browser cookie a sealed [`OAuth2Flow`] waits in, and the record of
//! flows already used. Shared by the plain router and every SSO surface.

use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::OAuth2Flow;

/// One surface's flow cookie at one cookie `Path`. A host-only cookie with
/// `Path=/` over HTTPS takes the `__Host-` prefix, so a sibling subdomain
/// cannot plant or shadow it; a prefix tenant (`Path=/acme`) cannot.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FlowCookie<'a> {
    name: &'a str,
    path: &'a str,
    secure: bool,
}

impl<'a> FlowCookie<'a> {
    pub(crate) fn new(name: &'a str, path: &'a str, secure: bool) -> Self {
        Self { name, path, secure }
    }

    fn host_only(self) -> bool {
        self.secure && self.path == "/"
    }

    /// The name this cookie is set under.
    pub(crate) fn name(self) -> String {
        if self.host_only() {
            format!("__Host-{}", self.name)
        } else {
            self.name.to_owned()
        }
    }

    fn attrs(self, max_age: i64) -> String {
        let secure = if self.secure { "; Secure" } else { "" };
        format!(
            "; Path={}; HttpOnly; SameSite=Lax; Max-Age={max_age}{secure}",
            self.path
        )
    }

    /// The `Set-Cookie` value holding `sealed`.
    pub(crate) fn set(self, sealed: &str, max_age: i64) -> String {
        format!("{}={sealed}{}", self.name(), self.attrs(max_age))
    }

    /// `Set-Cookie` values that expire it, under both names.
    pub(crate) fn clear(self) -> Vec<String> {
        let mut out = vec![format!("{}={}", self.name(), self.attrs(0))];
        if self.host_only() {
            out.push(format!("{}={}", self.name, self.attrs(0)));
        }
        out
    }

    /// The sealed flow from the request, under [`Self::name`] only: a plain
    /// name beside `__Host-` could be planted from a sibling subdomain.
    pub(crate) fn read(self, headers: &axum::http::HeaderMap) -> Option<&str> {
        crate::http::cookies::cookie_from_headers(headers, &self.name())
    }
}

/// Flows already completed in this process, oldest first, kept as long as
/// a flow can live.
struct UsedFlows {
    order: std::collections::VecDeque<(Instant, String)>,
    seen: std::collections::HashSet<String>,
}

static USED_FLOWS: LazyLock<Mutex<UsedFlows>> = LazyLock::new(|| {
    Mutex::new(UsedFlows {
        order: std::collections::VecDeque::new(),
        seen: std::collections::HashSet::new(),
    })
});

/// Most completed flows remembered; past it the oldest is forgotten.
const USED_FLOWS_MAX: usize = 100_000;

/// Claim `flow` for its one callback: `false` when this process already
/// took it. Per process; across replicas the IdP's one-time code still holds.
pub(crate) fn claim_flow(flow: &OAuth2Flow) -> bool {
    let keep = Duration::from_secs(super::MAX_FLOW_AGE_SECS + 60);
    let mut used = USED_FLOWS.lock().unwrap_or_else(PoisonError::into_inner);
    while let Some((at, state)) = used.order.front().cloned() {
        if at.elapsed() < keep && used.order.len() < USED_FLOWS_MAX {
            break;
        }
        used.order.pop_front();
        used.seen.remove(&state);
    }
    if !used.seen.insert(flow.state.clone()) {
        return false;
    }
    used.order.push_back((Instant::now(), flow.state.clone()));
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `__Host-` only for a host-only HTTPS cookie at `/`; the old name still reads.
    #[test]
    fn flow_cookies_take_the_host_prefix_only_at_the_root() {
        let root = FlowCookie::new("f", "/", true);
        assert_eq!(root.name(), "__Host-f");
        assert!(root.set("v", 600).starts_with("__Host-f=v; Path=/;"));
        assert!(root.set("v", 600).ends_with("; Secure"));
        assert_eq!(root.clear().len(), 2);
        assert_eq!(FlowCookie::new("f", "/acme", true).name(), "f");
        assert_eq!(FlowCookie::new("f", "/", false).name(), "f");
        // A plain-name cookie (tossed from a sibling subdomain) is ignored.
        let mut h = axum::http::HeaderMap::new();
        h.insert(axum::http::header::COOKIE, "f=planted".parse().unwrap());
        assert_eq!(root.read(&h), None);
        assert_eq!(
            FlowCookie::new("f", "/acme", true).read(&h),
            Some("planted")
        );
        h.insert(
            axum::http::header::COOKIE,
            "f=old; __Host-f=new".parse().unwrap(),
        );
        assert_eq!(root.read(&h), Some("new"));
    }

    /// A flow completes once.
    #[test]
    fn a_flow_is_claimed_once() {
        let (_, flow) = super::super::OAuth2Provider::new("t", "c", "s", "r", "a", "t").begin();
        assert!(claim_flow(&flow));
        assert!(!claim_flow(&flow));
        let (_, other) = super::super::OAuth2Provider::new("t", "c", "s", "r", "a", "t").begin();
        assert!(claim_flow(&other));
    }
}
