//! The cookie side of [`SessionStore`]: a layer that loads the session
//! named by the cookie and saves it after the handler, plus the
//! [`CurrentSession`] extractor handlers read and write it through.
//!
//! The cookie is always `HttpOnly`; `Secure` and `SameSite=Lax` by default.
//! Under tenancy the store is scoped to the request's tenant.

use std::convert::Infallible;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use axum::body::Body;
use axum::extract::Request;
use axum::http::{header, HeaderValue, Response, StatusCode};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::Value;
use tower::Service;

use super::{Session, SessionError, SessionStore};
use crate::cache::keyspace::KeySpace;
use crate::http::cookies::{Cookie, SameSite};
use crate::middleware::after::take_ready;

/// Default session cookie name, apart from the tenancy and admin cookies.
const DEFAULT_COOKIE: &str = "rustango_sid";

/// The session key holding the CSRF token in session-bound mode.
#[cfg(feature = "csrf")]
pub(crate) const CSRF_KEY: &str = "_csrf";

/// How the layer writes its cookie. There is no switch for `HttpOnly`.
#[derive(Debug, Clone)]
struct CookieSpec {
    name: String,
    path: String,
    domain: Option<String>,
    same_site: SameSite,
    secure: bool,
    rolling: bool,
}

impl CookieSpec {
    fn issue(&self, id: &str, ttl: std::time::Duration) -> Option<HeaderValue> {
        let mut c = Cookie::new(&self.name, id)
            .path(&self.path)
            .http_only()
            .same_site(self.same_site)
            .max_age(ttl);
        // Browsers drop `SameSite=None` without `Secure`.
        if self.secure || self.same_site == SameSite::None {
            c = c.secure();
        }
        if let Some(d) = &self.domain {
            c = c.domain(d);
        }
        c.header_value()
    }

    /// With the attributes it was set with: a browser keeps a `__Host-` or
    /// `SameSite=None` cookie otherwise.
    fn remove(&self) -> Option<HeaderValue> {
        self.issue("", std::time::Duration::ZERO)
    }
}

/// Loads the session named by the request's cookie and saves it once the
/// handler returns. Mount it outside every route that takes [`CurrentSession`].
///
/// ```
/// use rustango::cache::{BoxedCache, InMemoryCache};
/// use rustango::auth::session_store::{CurrentSession, SessionLayer, SessionStore};
/// # use axum::{routing::get, Router};
/// # use std::sync::Arc;
/// async fn me(s: CurrentSession) -> String {
///     s.user().map(|o| o.to_string()).unwrap_or_default()
/// }
/// let cache: BoxedCache = Arc::new(InMemoryCache::new());
/// let app: Router = Router::new()
///     .route("/me", get(me))
///     .layer(SessionLayer::new(SessionStore::new(cache)));
/// ```
#[derive(Clone)]
pub struct SessionLayer {
    store: SessionStore,
    cookie: Arc<CookieSpec>,
    allow_global: bool,
}

impl SessionLayer {
    /// A layer over `store`; the cookie lives as long as the store's TTL.
    #[must_use]
    pub fn new(store: SessionStore) -> Self {
        Self {
            store,
            cookie: Arc::new(CookieSpec {
                name: DEFAULT_COOKIE.to_owned(),
                path: "/".to_owned(),
                domain: None,
                same_site: SameSite::Lax,
                secure: true,
                rolling: false,
            }),
            allow_global: false,
        }
    }

    /// Under tenancy, serve requests with no tenant context from the
    /// platform-wide session space. Without it they get a 503, so a layer
    /// mounted outside the tenant router never shares sessions across tenants.
    #[must_use]
    pub fn allow_global(mut self) -> Self {
        self.allow_global = true;
        self
    }

    fn spec(mut self, f: impl FnOnce(&mut CookieSpec)) -> Self {
        f(Arc::make_mut(&mut self.cookie));
        self
    }

    /// Cookie name. Default `rustango_sid`.
    #[must_use]
    pub fn cookie_name(self, name: impl Into<String>) -> Self {
        let name = name.into();
        self.spec(|c| c.name = name)
    }

    /// Cookie `Path`. Default `/`.
    #[must_use]
    pub fn cookie_path(self, path: impl Into<String>) -> Self {
        let path = path.into();
        self.spec(|c| c.path = path)
    }

    /// Cookie `Domain`. Default none: only the host that set it.
    #[must_use]
    pub fn cookie_domain(self, domain: impl Into<String>) -> Self {
        let domain = domain.into();
        self.spec(|c| c.domain = Some(domain))
    }

    /// `SameSite`. Default `Lax`; `None` always adds `Secure`.
    #[must_use]
    pub fn same_site(self, same_site: SameSite) -> Self {
        self.spec(|c| c.same_site = same_site)
    }

    /// Drop `Secure` for local plain-HTTP development.
    #[must_use]
    pub fn allow_insecure_for_dev(self) -> Self {
        self.spec(|c| c.secure = false)
    }

    /// Renew the session's TTL and cookie on every request, not only on save.
    #[must_use]
    pub fn rolling(self) -> Self {
        self.spec(|c| c.rolling = true)
    }

    /// This layer with a CSRF check against a token kept in the session,
    /// in place of the double-submit cookie. Read the token with
    /// [`CurrentSession::csrf_token`]; send it as `X-CSRF-Token`.
    #[cfg(feature = "csrf")]
    #[must_use]
    pub fn with_csrf(
        self,
        cfg: crate::forms::csrf::CsrfConfig,
    ) -> tower::layer::util::Stack<crate::forms::csrf::CsrfLayer, Self> {
        tower::layer::util::Stack::new(crate::forms::csrf::CsrfLayer::session_bound(cfg), self)
    }
}

impl<S> tower::Layer<S> for SessionLayer {
    type Service = SessionService<S>;
    fn layer(&self, inner: S) -> Self::Service {
        SessionService {
            inner,
            store: self.store.clone(),
            cookie: Arc::clone(&self.cookie),
            allow_global: self.allow_global,
        }
    }
}

/// The service [`SessionLayer`] wraps routes in.
#[derive(Clone)]
pub struct SessionService<S> {
    inner: S,
    store: SessionStore,
    cookie: Arc<CookieSpec>,
    allow_global: bool,
}

impl<S> Service<Request<Body>> for SessionService<S>
where
    S: Service<Request<Body>, Response = Response<Body>, Error = Infallible>
        + Clone
        + Send
        + 'static,
    S::Future: Send + 'static,
{
    type Response = Response<Body>;
    type Error = Infallible;
    type Future =
        Pin<Box<dyn std::future::Future<Output = Result<Response<Body>, Infallible>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Request<Body>) -> Self::Future {
        let mut inner = take_ready(&mut self.inner);
        let store = self.store.clone();
        let cookie = Arc::clone(&self.cookie);
        let allow_global = self.allow_global;
        Box::pin(async move {
            let (mut parts, body) = req.into_parts();
            #[cfg(feature = "tenancy")]
            if !allow_global && crate::core::tenant::RequestTenant::unmounted(&parts.extensions) {
                return Ok(status(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "SessionLayer has no tenant context: mount it inside the tenant router, \
                     or call allow_global()",
                ));
            }
            #[cfg(not(feature = "tenancy"))]
            let _ = allow_global;
            let space = match KeySpace::of_request(&mut parts).await {
                Ok(space) => space,
                Err(refused) => return Ok(refused),
            };
            let store = store.in_space(space);
            let sent = crate::http::cookies::cookie_from_headers(&parts.headers, &cookie.name)
                .filter(|v| super::is_session_id(v))
                .map(str::to_owned);
            let loaded = match &sent {
                Some(id) => match store.load(id).await {
                    Ok(s) => s,
                    Err(e) => return Ok(store_failed(&e)),
                },
                None => None,
            };
            let current =
                CurrentSession::new(store.clone(), loaded.as_ref().and(sent.clone()), loaded);
            parts.extensions.insert(current.clone());
            let mut response = inner.call(Request::from_parts(parts, body)).await?;
            match current.finish(&cookie, sent.is_some()).await {
                Ok(Some(set)) => {
                    response.headers_mut().append(header::SET_COOKIE, set);
                    // A response that sets a session cookie is never shared.
                    response.headers_mut().insert(
                        header::CACHE_CONTROL,
                        HeaderValue::from_static("private, no-store"),
                    );
                }
                Ok(None) => {}
                Err(e) => return Ok(store_failed(&e)),
            }
            Ok(response)
        })
    }
}

#[cfg(feature = "tenancy")]
fn status(code: StatusCode, body: &'static str) -> Response<Body> {
    let mut r = Response::new(Body::from(body));
    *r.status_mut() = code;
    r
}

/// A store that does not answer is a `503`, like every other session lookup.
fn store_failed(e: &SessionError) -> Response<Body> {
    use crate::http::api_errors::ApiError;
    use axum::response::IntoResponse as _;
    match e {
        SessionError::Cache(crate::cache::CacheError::Connection(_)) => {
            ApiError::outage("session store", e)
        }
        _ => ApiError::logged(StatusCode::INTERNAL_SERVER_ERROR, "session store", e),
    }
    .into_response()
}

/// What the handler did to the session.
#[derive(Debug, Default)]
struct State {
    /// The id the session is stored under; `None` until first saved.
    id: Option<String>,
    session: Session,
    /// Save under a new id, dropping the old one.
    rotate: bool,
    /// The id changed during the request: send the cookie.
    issued: bool,
    /// Logged out: remove the cookie.
    ended: bool,
}

/// The request's session, from [`SessionLayer`]. Changes are saved after
/// the handler returns; the cookie is sent only when the id changes.
#[derive(Clone)]
pub struct CurrentSession {
    store: SessionStore,
    state: Arc<Mutex<State>>,
}

impl CurrentSession {
    fn new(store: SessionStore, id: Option<String>, session: Option<Session>) -> Self {
        Self {
            store,
            state: Arc::new(Mutex::new(State {
                id,
                session: session.unwrap_or_default(),
                ..State::default()
            })),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A typed value; `None` when missing or of another type.
    #[must_use]
    pub fn get<T: DeserializeOwned>(&self, key: &str) -> Option<T> {
        self.lock().session.get(key)
    }

    /// Store a value; saved after the handler returns.
    pub fn set<T: Serialize>(&self, key: impl Into<String>, value: T) {
        self.lock().session.set(key, value);
    }

    /// Remove a key and return its old value.
    pub fn remove(&self, key: &str) -> Option<Value> {
        self.lock().session.remove(key)
    }

    /// The session id, once the session is stored.
    #[must_use]
    pub fn id(&self) -> Option<String> {
        self.lock().id.clone()
    }

    /// The user [`Self::login`] bound this session to.
    #[must_use]
    pub fn user(&self) -> Option<super::SessionOwner> {
        self.lock().session.user()
    }

    /// The request's store, scoped to its tenant: list or revoke the
    /// user's other sessions through it.
    #[must_use]
    pub fn store(&self) -> &SessionStore {
        &self.store
    }

    /// Save under a new id after the handler, dropping the old one. Call it
    /// when the user's rights change; [`Self::login`] does it for you.
    pub fn cycle_id(&self) {
        self.lock().rotate = true;
    }

    /// Bind the session to `user` under a new id, so an id fixed before login
    /// is worthless. Keeps the data unless another user held the session;
    /// drops the CSRF token so a new one is minted.
    ///
    /// # Errors
    /// A cache or serialization error.
    pub async fn login(&self, user: impl Into<super::SessionOwner>) -> Result<(), SessionError> {
        #[cfg_attr(not(feature = "csrf"), allow(unused_mut))]
        let (old, mut session) = {
            let st = self.lock();
            (st.id.clone(), st.session.clone())
        };
        #[cfg(feature = "csrf")]
        session.remove(CSRF_KEY);
        let (id, saved) = self.store.login_session(&user.into(), &session).await?;
        if let Some(old) = old {
            self.store.destroy(&old).await?;
        }
        let mut st = self.lock();
        st.session = saved;
        st.id = Some(id);
        st.issued = true;
        st.rotate = false;
        st.ended = false;
        Ok(())
    }

    /// Delete the session and remove the cookie.
    ///
    /// # Errors
    /// A cache error.
    pub async fn logout(&self) -> Result<(), SessionError> {
        let old = self.lock().id.take();
        if let Some(id) = old {
            self.store.destroy(&id).await?;
        }
        let mut st = self.lock();
        st.session = Session::default();
        st.ended = true;
        Ok(())
    }

    /// The session's CSRF token, minted on first use. Session-bound CSRF
    /// ([`SessionLayer::with_csrf`]) checks submissions against it.
    #[cfg(feature = "csrf")]
    #[must_use]
    pub fn csrf_token(&self) -> String {
        let mut st = self.lock();
        if let Some(t) = st.session.get::<String>(CSRF_KEY) {
            return t;
        }
        let t = crate::forms::csrf::mint_token();
        st.session.set(CSRF_KEY, &t);
        t
    }

    /// The token without minting one: the session-bound check's side.
    #[cfg(feature = "csrf")]
    pub(crate) fn existing_csrf_token(&self) -> Option<String> {
        self.lock().session.get(CSRF_KEY)
    }

    /// The layer will answer this request with a session `Set-Cookie`.
    #[cfg(feature = "cache-page")]
    pub(crate) fn will_set_cookie(&self) -> bool {
        let st = self.lock();
        st.ended || st.rotate || st.issued || st.session.is_dirty()
    }

    /// Save what changed; the `Set-Cookie` value to send, if any.
    async fn finish(
        &self,
        cookie: &CookieSpec,
        had_cookie: bool,
    ) -> Result<Option<HeaderValue>, SessionError> {
        let (id, session, rotate, issued, ended) = {
            let st = self.lock();
            (
                st.id.clone(),
                st.session.clone(),
                st.rotate,
                st.issued,
                st.ended,
            )
        };
        let ttl = self.store.ttl_value();
        if ended {
            return Ok(had_cookie.then(|| cookie.remove()).flatten());
        }
        let mut session = session;
        match id {
            // Ended meanwhile (revoked, logged out elsewhere): never revive it.
            Some(id)
                if (rotate || session.is_dirty())
                    && !self.store.refresh_mark(&id, &mut session).await? =>
            {
                Ok(had_cookie.then(|| cookie.remove()).flatten())
            }
            Some(old) if rotate => match self.store.reissue(&old, &session).await? {
                Some(new) => Ok(cookie.issue(&new, ttl)),
                None => Ok(had_cookie.then(|| cookie.remove()).flatten()),
            },
            Some(id) if session.is_dirty() => {
                if self.store.save_live(&id, &session).await? {
                    Ok(cookie.issue(&id, ttl))
                } else {
                    Ok(had_cookie.then(|| cookie.remove()).flatten())
                }
            }
            Some(id) if issued => Ok(cookie.issue(&id, ttl)),
            Some(id) if cookie.rolling => {
                if self.store.touch(&id).await? {
                    Ok(cookie.issue(&id, ttl))
                } else {
                    Ok(None)
                }
            }
            Some(_) => Ok(None),
            None if session.is_dirty() => {
                let new = self.store.save(&session).await?;
                Ok(cookie.issue(&new, ttl))
            }
            // A dead or forged cookie: drop it.
            None => Ok(had_cookie.then(|| cookie.remove()).flatten()),
        }
    }
}

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for CurrentSession {
    type Rejection = (StatusCode, &'static str);

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _: &S,
    ) -> Result<Self, Self::Rejection> {
        parts.extensions.get::<Self>().cloned().ok_or((
            StatusCode::INTERNAL_SERVER_ERROR,
            "CurrentSession needs SessionLayer mounted outside this route",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::{BoxedCache, InMemoryCache};
    use axum::routing::{get, post};
    use tower::ServiceExt as _;

    fn app(store: SessionStore) -> axum::Router {
        axum::Router::new()
            .route(
                "/set",
                get(|s: CurrentSession| async move {
                    s.set("n", 1);
                    "ok"
                }),
            )
            .route(
                "/get",
                get(|s: CurrentSession| async move {
                    format!(
                        "{:?} {:?}",
                        s.get::<i64>("n"),
                        s.user()
                            .as_ref()
                            .map(crate::auth::session_store::SessionOwner::as_str)
                    )
                }),
            )
            .route(
                "/login",
                post(
                    |s: CurrentSession| async move { s.login("u1").await.map(|()| "in").unwrap() },
                ),
            )
            .route(
                "/login-u2",
                post(
                    |s: CurrentSession| async move { s.login("u2").await.map(|()| "in").unwrap() },
                ),
            )
            .route(
                "/logout",
                post(|s: CurrentSession| async move { s.logout().await.map(|()| "out").unwrap() }),
            )
            .route(
                "/keep-this-device",
                post(|s: CurrentSession| async move {
                    let user = s.user().unwrap();
                    s.store()
                        .revoke_all(&user, s.id().as_deref())
                        .await
                        .unwrap();
                    s.cycle_id();
                    "kept"
                }),
            )
            .route(
                "/flash-after-revoke",
                post(|s: CurrentSession| async move {
                    let user = s.user().unwrap();
                    s.store()
                        .revoke_all(&user, s.id().as_deref())
                        .await
                        .unwrap();
                    s.set("flash", "password changed");
                    "kept"
                }),
            )
            .route(
                "/set-after-end",
                post(|s: CurrentSession| async move {
                    s.store().destroy(&s.id().unwrap()).await.unwrap();
                    s.set("n", 2);
                    "late"
                }),
            )
            .layer(SessionLayer::new(store).allow_global())
    }

    fn store() -> SessionStore {
        let cache: BoxedCache = Arc::new(InMemoryCache::new());
        SessionStore::new(cache)
    }

    async fn send(
        app: &axum::Router,
        method: &str,
        uri: &str,
        sid: Option<&str>,
    ) -> (String, Option<String>) {
        let mut req = Request::builder().method(method).uri(uri);
        if let Some(id) = sid {
            req = req.header("cookie", format!("{DEFAULT_COOKIE}={id}"));
        }
        let res = app
            .clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert!(res.status().is_success(), "{uri}: {}", res.status());
        let set = res
            .headers()
            .get(header::SET_COOKIE)
            .map(|v| v.to_str().unwrap().to_owned());
        let body = axum::body::to_bytes(res.into_body(), 1 << 16)
            .await
            .unwrap();
        (String::from_utf8(body.to_vec()).unwrap(), set)
    }

    fn sid(set_cookie: &str) -> String {
        let pair = set_cookie.split(';').next().unwrap();
        pair.split_once('=').unwrap().1.to_owned()
    }

    /// The cookie is HttpOnly, Secure and Lax, lives for the store TTL,
    /// and is sent only when the session is first saved.
    #[tokio::test]
    async fn cookie_carries_secure_defaults_and_round_trips() {
        let app = app(store());
        let (_, set) = send(&app, "GET", "/set", None).await;
        let set = set.expect("no session cookie");
        for flag in [
            "HttpOnly",
            "Secure",
            "SameSite=Lax",
            "Max-Age=1209600",
            "Path=/",
        ] {
            assert!(set.contains(flag), "{flag} missing from {set}");
        }
        let id = sid(&set);
        let (body, again) = send(&app, "GET", "/get", Some(&id)).await;
        assert_eq!(body, "Some(1) None");
        assert!(again.is_none(), "unchanged session re-sent its cookie");
    }

    /// Login moves the data to a new id; the id fixed before login is dead.
    #[tokio::test]
    async fn login_rotates_the_id() {
        let app = app(store());
        let (_, set) = send(&app, "GET", "/set", None).await;
        let before = sid(&set.unwrap());
        let (_, set) = send(&app, "POST", "/login", Some(&before)).await;
        let after = sid(&set.expect("login sent no cookie"));
        assert_ne!(before, after);
        assert_eq!(
            send(&app, "GET", "/get", Some(&before)).await.0,
            "None None"
        );
        assert_eq!(
            send(&app, "GET", "/get", Some(&after)).await.0,
            "Some(1) Some(\"u1\")"
        );
    }

    /// Another user signing in on a session keeps none of the first user's
    /// data; the same user signing in again keeps it.
    #[tokio::test]
    async fn login_as_another_user_starts_clean() {
        let app = app(store());
        let (_, set) = send(&app, "POST", "/login", None).await;
        let first = sid(&set.unwrap());
        send(&app, "GET", "/set", Some(&first)).await;
        let (_, set) = send(&app, "POST", "/login", Some(&first)).await;
        let again = sid(&set.unwrap());
        assert_eq!(
            send(&app, "GET", "/get", Some(&again)).await.0,
            "Some(1) Some(\"u1\")"
        );
        let (_, set) = send(&app, "POST", "/login-u2", Some(&again)).await;
        let other = sid(&set.unwrap());
        assert_eq!(
            send(&app, "GET", "/get", Some(&other)).await.0,
            "None Some(\"u2\")",
            "u1's session data moved to u2"
        );
    }

    /// Logout deletes the session and expires the cookie.
    #[tokio::test]
    async fn logout_ends_the_session_and_cookie() {
        let app = app(store());
        let (_, set) = send(&app, "GET", "/set", None).await;
        let id = sid(&set.unwrap());
        let (_, set) = send(&app, "POST", "/logout", Some(&id)).await;
        assert!(set.expect("no removal cookie").contains("Max-Age=0"));
        assert_eq!(send(&app, "GET", "/get", Some(&id)).await.0, "None None");
    }

    /// A user's sessions listed through the layer's store; revoking one
    /// logs that browser out.
    #[tokio::test]
    async fn revoked_session_is_logged_out() {
        let store = store();
        let app = app(store.clone());
        let (_, set) = send(&app, "POST", "/login", None).await;
        let id = sid(&set.unwrap());
        let listed = store.sessions_of("u1").await.unwrap();
        assert_eq!(listed.len(), 1);
        assert!(store.revoke("u1", &listed[0].key).await.unwrap());
        assert_eq!(send(&app, "GET", "/get", Some(&id)).await.0, "None None");
    }

    /// "Sign out other devices" keeps this one through the request's own
    /// save, after a new id or a session write.
    #[tokio::test]
    async fn revoke_all_keeps_the_current_session_through_its_save() {
        let app = app(store());
        for route in ["/keep-this-device", "/flash-after-revoke"] {
            let (_, set) = send(&app, "POST", "/login", None).await;
            let id = sid(&set.unwrap());
            let (_, set) = send(&app, "POST", route, Some(&id)).await;
            let id = set.map_or(id, |c| sid(&c));
            assert_eq!(
                send(&app, "GET", "/get", Some(&id)).await.0,
                "None Some(\"u1\")",
                "{route} logged this device out"
            );
        }
    }

    /// A request still running when its session is ended does not write it back.
    #[tokio::test]
    async fn an_ended_session_is_not_revived_by_a_late_save() {
        let app = app(store());
        let (_, set) = send(&app, "POST", "/login", None).await;
        let id = sid(&set.unwrap());
        let (_, set) = send(&app, "POST", "/set-after-end", Some(&id)).await;
        assert!(set.expect("no removal cookie").contains("Max-Age=0"));
        assert_eq!(send(&app, "GET", "/get", Some(&id)).await.0, "None None");
    }

    /// A logout landing inside a session read (armed by the handler).
    struct LogoutMidRead {
        inner: InMemoryCache,
        armed: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait::async_trait]
    impl crate::cache::Cache for LogoutMidRead {
        async fn get(&self, key: &str) -> Result<Option<String>, crate::cache::CacheError> {
            let v = self.inner.get(key).await?;
            if key.starts_with("session:")
                && !key.contains("gen:")
                && self.armed.swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                self.inner.delete(key).await?;
            }
            Ok(v)
        }
        async fn set(
            &self,
            k: &str,
            v: &str,
            t: Option<std::time::Duration>,
        ) -> Result<(), crate::cache::CacheError> {
            self.inner.set(k, v, t).await
        }
        async fn touch(
            &self,
            k: &str,
            t: Option<std::time::Duration>,
        ) -> Result<bool, crate::cache::CacheError> {
            self.inner.touch(k, t).await
        }
        async fn replace(
            &self,
            k: &str,
            v: &str,
            t: Option<std::time::Duration>,
        ) -> Result<bool, crate::cache::CacheError> {
            self.inner.replace(k, v, t).await
        }
        async fn delete(&self, key: &str) -> Result<(), crate::cache::CacheError> {
            self.inner.delete(key).await
        }
        async fn exists(&self, key: &str) -> Result<bool, crate::cache::CacheError> {
            self.inner.exists(key).await
        }
        async fn clear(&self) -> Result<(), crate::cache::CacheError> {
            self.inner.clear().await
        }
    }

    /// A logout between a dirty request's liveness check and its write wins:
    /// the session stays gone and the cookie is not sent back.
    #[tokio::test]
    async fn a_logout_racing_a_dirty_save_wins() {
        let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cache: BoxedCache = Arc::new(LogoutMidRead {
            inner: InMemoryCache::new(),
            armed: armed.clone(),
        });
        let store = SessionStore::new(cache);
        let routes = |armed: Arc<std::sync::atomic::AtomicBool>| {
            let arm = move |s: CurrentSession| {
                let armed = armed.clone();
                async move {
                    s.set("n", 2);
                    armed.store(true, std::sync::atomic::Ordering::SeqCst);
                    "dirty"
                }
            };
            axum::Router::new()
                .route("/dirty", post(arm.clone()))
                .route(
                    "/rotate",
                    post(move |s: CurrentSession| {
                        let arm = arm.clone();
                        async move {
                            s.cycle_id();
                            arm(s).await
                        }
                    }),
                )
        };
        let app = app(store.clone())
            .merge(routes(armed).layer(SessionLayer::new(store.clone()).allow_global()));
        for route in ["/dirty", "/rotate"] {
            let (_, set) = send(&app, "POST", "/login", None).await;
            let id = sid(&set.unwrap());
            let (_, set) = send(&app, "POST", route, Some(&id)).await;
            assert!(
                set.as_deref().is_none_or(|c| c.contains("Max-Age=0")),
                "{route}: cookie sent back: {set:?}"
            );
            assert_eq!(
                send(&app, "GET", "/get", Some(&id)).await.0,
                "None None",
                "{route}: revived"
            );
            assert!(store.sessions_of("u1").await.unwrap().is_empty(), "{route}");
        }
    }

    /// A user keeps at most `MAX_SESSIONS_PER_USER`; the oldest ends first.
    #[tokio::test]
    async fn a_users_sessions_are_capped() {
        use crate::auth::session_store::MAX_SESSIONS_PER_USER;
        let store = store();
        let first = store.login("u1", &Session::new()).await.unwrap();
        for _ in 0..MAX_SESSIONS_PER_USER {
            store.login("u1", &Session::new()).await.unwrap();
        }
        assert_eq!(
            store.sessions_of("u1").await.unwrap().len(),
            MAX_SESSIONS_PER_USER
        );
        assert!(store.load(&first).await.unwrap().is_none(), "oldest kept");
    }

    /// Under tenancy, a layer with no tenant context refuses rather than
    /// sharing one session space across tenants.
    #[cfg(feature = "tenancy")]
    #[tokio::test]
    async fn no_tenant_context_is_refused_under_tenancy() {
        let app = axum::Router::new()
            .route("/get", get(|| async { "ok" }))
            .layer(SessionLayer::new(store()));
        let req = Request::builder().uri("/get").body(Body::empty()).unwrap();
        let res = app.oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    /// Under tenancy a session saved for one tenant never loads for another,
    /// and a request whose tenant failed to resolve gets no session.
    #[cfg(feature = "tenancy")]
    #[tokio::test]
    async fn sessions_stay_with_their_tenant() {
        use crate::core::tenant::{RequestTenant, TenantSlug};
        let app = app(store());
        let send_as = |uri: &'static str, tenant: RequestTenant, sid: Option<String>| {
            let app = app.clone();
            async move {
                let mut req = Request::builder().uri(uri).extension(tenant);
                if let Some(id) = sid {
                    req = req.header("cookie", format!("{DEFAULT_COOKIE}={id}"));
                }
                app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap()
            }
        };
        let acme = || RequestTenant::Tenant(TenantSlug::new(1, "acme"));
        let res = send_as("/set", acme(), None).await;
        let id = sid(res.headers()[header::SET_COOKIE].to_str().unwrap());
        let body = |res: Response<Body>| async move {
            let b = axum::body::to_bytes(res.into_body(), 1 << 16)
                .await
                .unwrap();
            String::from_utf8(b.to_vec()).unwrap()
        };
        assert_eq!(
            body(send_as("/get", acme(), Some(id.clone())).await).await,
            "Some(1) None"
        );
        let beta = RequestTenant::Tenant(TenantSlug::new(2, "beta"));
        assert_eq!(
            body(send_as("/get", beta, Some(id.clone())).await).await,
            "None None"
        );
        let global = send_as("/get", RequestTenant::Global, Some(id.clone())).await;
        assert_eq!(body(global).await, "None None");
        let unknown = send_as("/get", RequestTenant::Unknown, Some(id)).await;
        assert_eq!(unknown.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[cfg(feature = "csrf")]
    async fn csrf_post(
        app: &axum::Router,
        sid: Option<&str>,
        extra: &[(&str, String)],
    ) -> StatusCode {
        let mut req = Request::builder().method("POST").uri("/act");
        if let Some(id) = sid {
            req = req.header("cookie", format!("{DEFAULT_COOKIE}={id}"));
        }
        for (k, v) in extra {
            req = req.header(*k, v);
        }
        app.clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    }

    /// Session-bound CSRF takes only the session's token: a matching
    /// double-submit pair is refused, and login invalidates the old token.
    #[cfg(feature = "csrf")]
    #[tokio::test]
    async fn session_bound_csrf_checks_the_session_token() {
        use crate::forms::csrf::CsrfConfig;
        let app = axum::Router::new()
            .route(
                "/token",
                get(|s: CurrentSession| async move { s.csrf_token() }),
            )
            .route("/act", post(|| async { "done" }))
            .route(
                "/login",
                post(
                    |s: CurrentSession| async move { s.login("u1").await.map(|()| "in").unwrap() },
                ),
            )
            .layer(
                SessionLayer::new(store())
                    .allow_global()
                    .with_csrf(CsrfConfig::default()),
            );
        let (token, set) = send(&app, "GET", "/token", None).await;
        let id = sid(&set.unwrap());
        let hdr = |t: &str| ("x-csrf-token", t.to_owned());
        assert_eq!(
            csrf_post(&app, Some(&id), &[hdr(&token)]).await,
            StatusCode::OK
        );
        assert_eq!(
            csrf_post(&app, Some(&id), &[hdr("x")]).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            csrf_post(&app, None, &[hdr(&token)]).await,
            StatusCode::FORBIDDEN
        );
        let pair = "A".repeat(43);
        let planted = [
            hdr(&pair),
            (
                "cookie",
                format!("{DEFAULT_COOKIE}={id}; rustango_csrf={pair}"),
            ),
        ];
        assert_eq!(csrf_post(&app, None, &planted).await, StatusCode::FORBIDDEN);
        // Login with the token, then the old token is dead.
        let req = Request::builder()
            .method("POST")
            .uri("/login")
            .header("cookie", format!("{DEFAULT_COOKIE}={id}"))
            .header("x-csrf-token", &token)
            .body(Body::empty())
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let fresh = sid(res.headers()[header::SET_COOKIE].to_str().unwrap());
        assert_eq!(
            csrf_post(&app, Some(&fresh), &[hdr(&token)]).await,
            StatusCode::FORBIDDEN
        );
    }

    /// A browser ignores the removal of a `__Host-` cookie without `Secure`, and
    /// of a `SameSite=None` one sent as Lax.
    #[tokio::test]
    async fn the_cookie_is_removed_with_the_attributes_it_was_set_with() {
        let layer = SessionLayer::new(store())
            .cookie_name("__Host-sid")
            .same_site(SameSite::None);
        let gone = layer.cookie.remove().expect("a header");
        let gone = gone.to_str().unwrap();
        for part in [
            "__Host-sid=;",
            "Max-Age=0",
            "Path=/",
            "Secure",
            "SameSite=None",
        ] {
            assert!(gone.contains(part), "{part} missing from {gone}");
        }
    }
}
