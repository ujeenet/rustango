//! Server-side session store backed by [`crate::cache::Cache`].
//!
//! The cookie holds only an opaque session ID. Everything else lives
//! in the cache. Use `RedisCache` when several replicas must share
//! sessions, or `InMemoryCache` for one process and for tests.
//!
//! Unlike a JWT, a session can be revoked: delete the cache entry and
//! every replica sees the user logged out. The cost is one cache read
//! per authenticated request.
//!
//! Send the cookie with `HttpOnly`, `Secure` and a `SameSite` value,
//! and call [`SessionStore::save`](crate::auth::session_store::SessionStore::save)
//! again after login so the user gets
//! a new ID. Reusing the ID across the login boundary leaves the door
//! open to session fixation.
//!
//! [`SessionLayer`](crate::auth::session_store::SessionLayer) sets and reads the cookie for you; handlers take
//! [`CurrentSession`](crate::auth::session_store::CurrentSession). [`SessionStore::login`](crate::auth::session_store::SessionStore::login) binds a session to a user,
//! so [`SessionStore::sessions_of`](crate::auth::session_store::SessionStore::sessions_of) lists and `revoke_all` ends them.
//!
//! Under tenancy, scope the store per request with `SessionStore::for_tenant`:
//! session ids carry no tenant, and on a shared apex host one cookie reaches
//! every tenant.
//!
//! ## Quick start
//!
//! ```ignore
//! use rustango::auth::session_store::{Session, SessionStore};
//! use rustango::cache::{BoxedCache, InMemoryCache};
//! use std::sync::Arc;
//!
//! let store = SessionStore::new(redis_cache);
//!
//! // After successful login: bind the session to the user, so
//! // `revoke_all` and `sessions_of` see it. `save` is for anonymous sessions.
//! let mut session = Session::new();
//! session.set("user_id", 42);
//! session.set("csrf_at", chrono::Utc::now().to_rfc3339());
//! let id = store.login(user.user_id()?, &session).await?;
//! // Set a cookie: format!("rustango_session={id}; HttpOnly; SameSite=Lax")
//!
//! // On subsequent requests:
//! let session = store.load(&id).await?.unwrap_or_default();
//! let user_id: Option<i64> = session.get("user_id");
//!
//! // Logout — drops the cache entry, cookie is now meaningless.
//! store.destroy(&id).await?;
//! ```

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;

use crate::cache::{BoxedCache, CacheError};
use crate::core::UserId;

mod layer;
pub use layer::{CurrentSession, SessionLayer};

const DEFAULT_TTL_SECS: u64 = 60 * 60 * 24 * 14; // 2 weeks
const ID_BYTES: usize = 24; // 192 bits, base64 → 32 chars
/// The session key holding who logged in; set only by [`SessionStore::login`].
const AUTH_KEY: &str = "_auth";
/// Most live sessions a user keeps; a login past it ends the oldest.
pub const MAX_SESSIONS_PER_USER: usize = 100;

/// Who a session belongs to and the user's revocation generation at login.
/// Stored format: additive (RELEASING.md, "Stored formats").
#[derive(Debug, Clone, Serialize, Deserialize)]
struct AuthMark {
    user: String,
    gen: i64,
    at: chrono::DateTime<chrono::Utc>,
}

/// A user's revocation state. Sessions of an older generation are dead,
/// except `keep`, the one the last `revoke_all` spared.
/// Stored format: additive (RELEASING.md, "Stored formats").
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Generation {
    gen: i64,
    #[serde(default)]
    keep: Option<String>,
}

impl Generation {
    /// The stored record; a bare integer is the older format.
    fn parse(raw: &str) -> Self {
        serde_json::from_str(raw)
            .ok()
            .or_else(|| raw.parse().ok().map(|gen| Self { gen, keep: None }))
            .unwrap_or_default()
    }

    /// A stored generation row; 0 while there is none.
    fn of(raw: Option<&str>) -> Self {
        raw.map(Self::parse).unwrap_or_default()
    }

    /// `true` when session `id`, carrying `mark`, is still live.
    fn admits(&self, id: &str, mark: &AuthMark) -> bool {
        mark.gen == self.gen || self.keep.as_deref() == Some(id)
    }
}

/// Who a session belongs to: a [`UserId`] or any other key an app names,
/// such as `"op:1"` for an operator. Stored as the plain string, so a
/// `UserId(1)` owner is `"1"` and never the same owner as `"op:1"`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SessionOwner(String);

impl SessionOwner {
    /// The stored key.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The user, when this owner is one: a positive id in the decimal form
    /// `From<UserId>` writes.
    #[must_use]
    pub fn user_id(&self) -> Option<UserId> {
        let id: i64 = self.0.parse().ok()?;
        (id > 0 && id.to_string() == self.0).then_some(UserId::new(id))
    }
}

impl From<UserId> for SessionOwner {
    fn from(id: UserId) -> Self {
        Self(id.to_string())
    }
}

impl From<&str> for SessionOwner {
    fn from(key: &str) -> Self {
        Self(key.to_owned())
    }
}

impl From<String> for SessionOwner {
    fn from(key: String) -> Self {
        Self(key)
    }
}

impl From<&SessionOwner> for SessionOwner {
    fn from(owner: &SessionOwner) -> Self {
        owner.clone()
    }
}

impl std::fmt::Display for SessionOwner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// One live session of a user, as [`SessionStore::sessions_of`] lists it.
/// `key` names it for [`SessionStore::revoke`]; it is not the session id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct SessionInfo {
    pub key: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// A user's index entry: the id and when it was issued.
/// Stored format: additive (RELEASING.md, "Stored formats").
#[derive(Debug, Clone, Serialize, Deserialize)]
struct IndexEntry {
    id: String,
    at: chrono::DateTime<chrono::Utc>,
}

/// Per-request session bag: typed values under string keys, plus a
/// dirty flag so the store can skip a write when nothing changed.
/// Stored format: additive (RELEASING.md, "Stored formats").
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Session {
    data: HashMap<String, Value>,
    #[serde(skip)]
    dirty: bool,
}

impl Session {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Read a typed value. `None` when the key is missing or the
    /// stored value is not a `T`.
    pub fn get<T: DeserializeOwned>(&self, key: &str) -> Option<T> {
        self.data.get(key).and_then(|v| T::deserialize(v).ok())
    }

    /// Store a value and mark the session dirty.
    pub fn set<T: Serialize>(&mut self, key: impl Into<String>, value: T) {
        if let Ok(v) = serde_json::to_value(value) {
            self.data.insert(key.into(), v);
            self.dirty = true;
        }
    }

    /// Remove a key and return its old value, if there was one.
    pub fn remove(&mut self, key: &str) -> Option<Value> {
        let prev = self.data.remove(key);
        if prev.is_some() {
            self.dirty = true;
        }
        prev
    }

    /// Remove every key and mark the session dirty.
    pub fn clear(&mut self) {
        if !self.data.is_empty() {
            self.dirty = true;
        }
        self.data.clear();
    }

    /// `true` when something was set, removed or cleared since the
    /// last load or save.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.data.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    #[must_use]
    pub fn keys(&self) -> impl Iterator<Item = &String> {
        self.data.keys()
    }

    /// The owner [`SessionStore::login`] bound this session to.
    #[must_use]
    pub fn user(&self) -> Option<SessionOwner> {
        self.get::<AuthMark>(AUTH_KEY).map(|m| SessionOwner(m.user))
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SessionError {
    #[error(transparent)]
    Cache(#[from] CacheError),
    #[error("session deserialize: {0}")]
    Serialization(String),
}

#[derive(Clone)]
pub struct SessionStore {
    cache: BoxedCache,
    space: crate::cache::keyspace::KeySpace,
    ttl: Arc<Duration>,
    owners: Arc<OwnerHints>,
}

/// Most [`OwnerHints`] kept; past it they start over.
const MAX_OWNER_HINTS: usize = 16_384;

/// Session key to its user, so a load reads the user's generation in the
/// same round trip. Only a guess: a missing or wrong one costs a second read.
#[derive(Default)]
struct OwnerHints(std::sync::Mutex<HashMap<String, OwnerHint>>);

struct OwnerHint {
    user: String,
    /// When this process last extended the user's index for the session.
    index_extended: Option<std::time::Instant>,
}

impl OwnerHints {
    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<String, OwnerHint>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn get(&self, key: &str) -> Option<String> {
        self.map().get(key).map(|h| h.user.clone())
    }

    fn put(&self, key: String, user: &str) {
        let mut map = self.map();
        if map.get(&key).is_some_and(|h| h.user == user) {
            return;
        }
        if map.len() >= MAX_OWNER_HINTS {
            map.clear();
        }
        let hint = OwnerHint {
            user: user.to_owned(),
            index_extended: None,
        };
        map.insert(key, hint);
    }

    /// The user of `key` when this process did not extend their index within
    /// `every`; the call counts as the extension.
    fn index_due(&self, key: &str, every: Duration) -> Option<String> {
        let mut map = self.map();
        let hint = map.get_mut(key)?;
        if hint.index_extended.is_some_and(|at| at.elapsed() < every) {
            return None;
        }
        hint.index_extended = Some(std::time::Instant::now());
        Some(hint.user.clone())
    }

    fn forget(&self, key: &str) {
        self.map().remove(key);
    }
}

impl SessionStore {
    #[must_use]
    pub fn new(cache: BoxedCache) -> Self {
        Self {
            cache: crate::cache::unobserved(cache),
            space: crate::cache::keyspace::KeySpace::Global,
            ttl: Arc::new(Duration::from_secs(DEFAULT_TTL_SECS)),
            owners: Arc::default(),
        }
    }

    pub(crate) fn in_space(mut self, space: crate::cache::keyspace::KeySpace) -> Self {
        self.space = space;
        self
    }

    /// Keep sessions to one tenant: `tenant:#org:<id>:<slug>:session:<id>`.
    /// Unscoped, a session id saved under one tenant loads under every other.
    #[cfg(feature = "tenancy")]
    #[must_use]
    pub fn for_tenant(self, tenant: &crate::core::tenant::TenantSlug) -> Self {
        self.in_space(crate::cache::keyspace::KeySpace::Tenant(tenant.clone()))
    }

    /// Set the per-session TTL. Default is 2 weeks.
    #[must_use]
    pub fn ttl(mut self, ttl: Duration) -> Self {
        self.ttl = Arc::new(ttl);
        self
    }

    /// Store `session` under a new ID and return it. Use this at
    /// login, so the user gets a fresh ID. To update a session that
    /// already exists, use [`Self::save_with_id`].
    ///
    /// # Errors
    /// A cache or serialization error.
    pub async fn save(&self, session: &Session) -> Result<String, SessionError> {
        let id = generate_id();
        self.write(&id, session).await?;
        Ok(id)
    }

    /// Store `session` under `id`, replacing any existing entry.
    ///
    /// # Errors
    /// A cache or serialization error.
    pub async fn save_with_id(&self, id: &str, session: &Session) -> Result<(), SessionError> {
        self.write(id, session).await?;
        self.extend_index(id).await
    }

    async fn write(&self, id: &str, session: &Session) -> Result<(), SessionError> {
        let json = serde_json::to_string(session)
            .map_err(|e| SessionError::Serialization(e.to_string()))?;
        self.cache
            .set(&self.cache_key(id), &json, Some(*self.ttl))
            .await?;
        Ok(())
    }

    /// Load a session by ID. Missing, expired, unreadable and revoked
    /// entries all give `Ok(None)`.
    ///
    /// # Errors
    /// A cache error. A value that fails to parse gives `Ok(None)`
    /// instead, so a stored-format change does not 500 every request.
    pub async fn load(&self, id: &str) -> Result<Option<Session>, SessionError> {
        Ok(self.load_live(id).await?.map(|(s, _)| s))
    }

    /// [`Self::load`], plus the generation of its user when it is logged in.
    async fn load_live(
        &self,
        id: &str,
    ) -> Result<Option<(Session, Option<Generation>)>, SessionError> {
        // The user index and generation keys share the area; never load them.
        if id.contains(':') {
            return Ok(None);
        }
        let key = self.cache_key(id);
        let hint = self.owners.get(&key);
        let (raw, hinted_gen) = match &hint {
            // The session and its user's generation in one round trip.
            Some(user) => {
                let gen_key = self.user_key("gen", user);
                let mut got = self.cache.get_many(&[&key, &gen_key]).await?;
                (got.remove(&key), Some(got.remove(&gen_key)))
            }
            None => (self.cache.get(&key).await?, None),
        };
        let Some(raw) = raw else {
            self.owners.forget(&key);
            return Ok(None);
        };
        let mut session: Session = match serde_json::from_str(&raw) {
            Ok(s) => s,
            Err(_) => return Ok(None),
        };
        let mut gen = None;
        if let Some(mark) = session.get::<AuthMark>(AUTH_KEY) {
            let g = match hinted_gen {
                Some(raw) if hint.as_deref() == Some(mark.user.as_str()) => {
                    Generation::of(raw.as_deref())
                }
                _ => self.generation(&mark.user).await?,
            };
            self.owners.put(key, &mark.user);
            if !g.admits(id, &mark) {
                return Ok(None);
            }
            gen = Some(g);
        }
        // A freshly loaded session is clean until something changes it.
        session.dirty = false;
        Ok(Some((session, gen)))
    }

    /// Store `session` under a new id bound to `user`, so it shows in
    /// [`Self::sessions_of`] and dies with [`Self::revoke_all`]. A session
    /// bound to another user is not carried over: `user` starts empty.
    ///
    /// # Errors
    /// A cache or serialization error.
    pub async fn login(
        &self,
        user: impl Into<SessionOwner>,
        session: &Session,
    ) -> Result<String, SessionError> {
        Ok(self.login_session(&user.into(), session).await?.0)
    }

    /// [`Self::login`], plus the session as stored (clean, with its mark).
    pub(crate) async fn login_session(
        &self,
        owner: &SessionOwner,
        session: &Session,
    ) -> Result<(String, Session), SessionError> {
        let user = owner.as_str();
        let at = chrono::Utc::now();
        // A session bound to someone else carries nothing over to `user`.
        let mut session = match session.user() {
            Some(prev) if prev != *owner => Session::default(),
            _ => session.clone(),
        };
        let gen = self.generation(user).await?.gen;
        session.set(
            AUTH_KEY,
            AuthMark {
                user: user.to_owned(),
                gen,
                at,
            },
        );
        let id = self.save(&session).await?;
        self.owners.put(self.cache_key(&id), user);
        let mut index = self.live_index(user).await?;
        index.push(IndexEntry { id: id.clone(), at });
        // Oldest first: a client that never logs out cannot grow it without end.
        let over = index.len().saturating_sub(MAX_SESSIONS_PER_USER);
        for old in index.drain(..over) {
            self.destroy(&old.id).await?;
        }
        self.write_index(user, &index).await?;
        session.dirty = false;
        Ok((id, session))
    }

    /// Before a request writes `session` back under `id`: take the stored
    /// login mark at the current generation (a session `revoke_all` kept moves
    /// up, so a new id carries it), or `false` when the session has ended.
    pub(crate) async fn refresh_mark(
        &self,
        id: &str,
        session: &mut Session,
    ) -> Result<bool, SessionError> {
        let Some((stored, gen)) = self.load_live(id).await? else {
            return Ok(false);
        };
        if let Some(mut mark) = stored.get::<AuthMark>(AUTH_KEY) {
            if let Some(g) = gen {
                mark.gen = g.gen;
            }
            let mark = serde_json::to_value(mark)
                .map_err(|e| SessionError::Serialization(e.to_string()))?;
            session.data.insert(AUTH_KEY.to_owned(), mark);
        }
        Ok(true)
    }

    /// Write `session` back under `id` only while it is live; `false` when it
    /// ended meanwhile (a logout), so a late write never revives it.
    pub(crate) async fn save_live(
        &self,
        id: &str,
        session: &Session,
    ) -> Result<bool, SessionError> {
        let json = serde_json::to_string(session)
            .map_err(|e| SessionError::Serialization(e.to_string()))?;
        let live = self
            .cache
            .replace(&self.cache_key(id), &json, Some(*self.ttl))
            .await?;
        if live {
            self.extend_index(id).await?;
        }
        Ok(live)
    }

    /// Keep the user's index alive as long as the session `id` just extended.
    /// The index lives twice the session's time, so one write per half of it
    /// is enough and most requests make none.
    async fn extend_index(&self, id: &str) -> Result<(), SessionError> {
        let due = self.owners.index_due(&self.cache_key(id), *self.ttl / 2);
        if let Some(user) = due {
            self.cache
                .touch(&self.user_key("user", &user), Some(self.index_ttl()))
                .await?;
        }
        Ok(())
    }

    fn index_ttl(&self) -> Duration {
        self.ttl.saturating_mul(2)
    }

    /// Move `session` from `old` to a new id; a user's listing follows it.
    /// `None` when `old` ended meanwhile: the new id is dropped again.
    pub(crate) async fn reissue(
        &self,
        old: &str,
        session: &Session,
    ) -> Result<Option<String>, SessionError> {
        let id = self.save(session).await?;
        if !self.cache.exists(&self.cache_key(old)).await? {
            self.destroy(&id).await?;
            return Ok(None);
        }
        self.destroy(old).await?;
        if let Some(user) = session.user() {
            self.owners.put(self.cache_key(&id), user.as_str());
            let mut index = self.read_index(user.as_str()).await?;
            if let Some(e) = index.iter_mut().find(|e| e.id == old) {
                e.id.clone_from(&id);
                self.write_index(user.as_str(), &index).await?;
            }
        }
        Ok(Some(id))
    }

    pub(crate) fn ttl_value(&self) -> Duration {
        *self.ttl
    }

    /// The user's live sessions, oldest first. Under concurrent logins of
    /// one user an entry can be missed; [`Self::revoke_all`] still ends it.
    ///
    /// # Errors
    /// A cache error.
    pub async fn sessions_of(
        &self,
        user: impl Into<SessionOwner>,
    ) -> Result<Vec<SessionInfo>, SessionError> {
        let owner = user.into();
        let user = owner.as_str();
        let index = self.live_index(user).await?;
        self.write_index(user, &index).await?;
        Ok(index
            .iter()
            .map(|e| SessionInfo {
                key: public_key(&e.id),
                created_at: e.at,
            })
            .collect())
    }

    /// End the user's session that [`SessionInfo::key`] names. `false` when
    /// none of the user's live sessions has that key.
    ///
    /// # Errors
    /// A cache error.
    pub async fn revoke(
        &self,
        user: impl Into<SessionOwner>,
        key: &str,
    ) -> Result<bool, SessionError> {
        let owner = user.into();
        let user = owner.as_str();
        let mut index = self.live_index(user).await?;
        let Some(at) = index.iter().position(|e| public_key(&e.id) == key) else {
            return Ok(false);
        };
        let gone = index.remove(at);
        self.destroy(&gone.id).await?;
        self.write_index(user, &index).await?;
        Ok(true)
    }

    /// End every session of `user`, listed or not, except `keep` (a session
    /// id, such as the current one). Bumps the user's generation, so a
    /// session the index missed fails to load too. The kept session is never
    /// rewritten: the generation names it, so it stays live throughout.
    ///
    /// # Errors
    /// A cache or serialization error.
    pub async fn revoke_all(
        &self,
        user: impl Into<SessionOwner>,
        keep: Option<&str>,
    ) -> Result<(), SessionError> {
        let owner = user.into();
        let user = owner.as_str();
        let kept = match keep {
            Some(id) => self
                .load(id)
                .await?
                .and_then(|s| s.get::<AuthMark>(AUTH_KEY))
                .filter(|m| m.user == user)
                .map(|m| IndexEntry {
                    id: id.to_owned(),
                    at: m.at,
                }),
            None => None,
        };
        let next = Generation {
            gen: self.generation(user).await?.gen.saturating_add(1),
            keep: kept.as_ref().map(|e| e.id.clone()),
        };
        let json =
            serde_json::to_string(&next).map_err(|e| SessionError::Serialization(e.to_string()))?;
        // Never expires or is evicted: a lost generation revives missed sessions.
        self.cache
            .set_forever(&self.user_key("gen", user), &json)
            .await?;
        for entry in self.read_index(user).await? {
            if Some(entry.id.as_str()) != keep {
                self.destroy(&entry.id).await?;
            }
        }
        let left: Vec<IndexEntry> = kept.into_iter().collect();
        self.write_index(user, &left).await
    }

    /// The user's revocation generation; 0 until the first `revoke_all`.
    async fn generation(&self, user: &str) -> Result<Generation, SessionError> {
        let raw = self.cache.get(&self.user_key("gen", user)).await?;
        Ok(Generation::of(raw.as_deref()))
    }

    async fn read_index(&self, user: &str) -> Result<Vec<IndexEntry>, SessionError> {
        let raw = self.cache.get(&self.user_key("user", user)).await?;
        Ok(raw
            .and_then(|r| serde_json::from_str(&r).ok())
            .unwrap_or_default())
    }

    /// The index without entries whose session ended, was revoked or moved
    /// to another user. One generation read and one batch read.
    async fn live_index(&self, user: &str) -> Result<Vec<IndexEntry>, SessionError> {
        let index = self.read_index(user).await?;
        if index.is_empty() {
            return Ok(index);
        }
        let gen = self.generation(user).await?;
        let keys: Vec<String> = index.iter().map(|e| self.cache_key(&e.id)).collect();
        let refs: Vec<&str> = keys.iter().map(String::as_str).collect();
        let found = self.cache.get_many(&refs).await?;
        Ok(index
            .into_iter()
            .zip(&keys)
            .filter(|(e, key)| {
                found
                    .get(*key)
                    .and_then(|raw| serde_json::from_str::<Session>(raw).ok())
                    .and_then(|s| s.get::<AuthMark>(AUTH_KEY))
                    .is_some_and(|m| m.user == user && gen.admits(&e.id, &m))
            })
            .map(|(e, _)| e)
            .collect())
    }

    async fn write_index(&self, user: &str, index: &[IndexEntry]) -> Result<(), SessionError> {
        let key = self.user_key("user", user);
        if index.is_empty() {
            self.cache.delete(&key).await?;
            return Ok(());
        }
        let json =
            serde_json::to_string(index).map_err(|e| SessionError::Serialization(e.to_string()))?;
        self.cache.set(&key, &json, Some(self.index_ttl())).await?;
        Ok(())
    }

    /// `user:<user>` (index) and `gen:<user>`: a `:` keeps them apart from ids.
    fn user_key(&self, kind: &str, user: &str) -> String {
        self.cache_key(&format!("{kind}:{user}"))
    }

    /// Delete the session, as on logout. Does nothing for an unknown
    /// ID.
    ///
    /// # Errors
    /// A cache error.
    pub async fn destroy(&self, id: &str) -> Result<(), SessionError> {
        let key = self.cache_key(id);
        self.cache.delete(&key).await?;
        self.owners.forget(&key);
        Ok(())
    }

    /// Extend the session's TTL without changing its contents. Call
    /// it on each request to keep active users signed in.
    ///
    /// # Errors
    /// A cache error. Returns `false` when the session is gone.
    pub async fn touch(&self, id: &str) -> Result<bool, SessionError> {
        // `Cache::touch` only extends a live key, so it cannot undo a racing destroy.
        let live = self
            .cache
            .touch(&self.cache_key(id), Some(*self.ttl))
            .await?;
        if live {
            self.extend_index(id).await?;
        }
        Ok(live)
    }

    fn cache_key(&self, id: &str) -> String {
        self.space.key(crate::cache::keyspace::Area::Session, id)
    }
}

/// The shape [`generate_id`] makes: anything else in a cookie is not looked up.
fn is_session_id(s: &str) -> bool {
    s.len() == 32
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// A session's name in listings: a hash, so a listing never leaks an id.
fn public_key(id: &str) -> String {
    use sha2::{Digest, Sha256};
    crate::hex::hex_encode(&Sha256::digest(id.as_bytes())[..12])
}

/// Make a 32-character base64url session ID with 192 bits of entropy,
/// above the 128 bits usually recommended. It draws from the OS CSPRNG
/// ([`rand::rngs::OsRng`]), not `thread_rng`, because a session ID is
/// an authentication secret.
fn generate_id() -> String {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    use rand::{rngs::OsRng, RngCore};
    let mut buf = [0u8; ID_BYTES];
    OsRng.fill_bytes(&mut buf);
    URL_SAFE_NO_PAD.encode(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::InMemoryCache;
    use std::sync::Arc as StdArc;

    fn store() -> SessionStore {
        let cache: BoxedCache = StdArc::new(InMemoryCache::new());
        SessionStore::new(cache)
    }

    // -------- Session bag

    #[test]
    fn fresh_session_is_clean_and_empty() {
        let s = Session::new();
        assert!(!s.is_dirty());
        assert!(s.is_empty());
        assert_eq!(s.len(), 0);
    }

    #[test]
    fn set_marks_dirty_and_stores() {
        let mut s = Session::new();
        s.set("user_id", 42_i64);
        assert!(s.is_dirty());
        assert_eq!(s.get::<i64>("user_id"), Some(42));
        assert_eq!(s.len(), 1);
    }

    #[test]
    fn get_returns_none_for_missing() {
        let s = Session::new();
        assert_eq!(s.get::<i64>("nope"), None);
    }

    #[test]
    fn get_returns_none_for_wrong_type() {
        let mut s = Session::new();
        s.set("flag", "string-not-a-number");
        // A wrong-type read returns None instead of panicking.
        assert_eq!(s.get::<i64>("flag"), None);
    }

    #[test]
    fn remove_returns_previous_and_marks_dirty() {
        let mut s = Session::new();
        s.set("k", "v");
        let prev = s.remove("k");
        assert_eq!(prev.unwrap(), "v");
        assert!(s.is_dirty());
        assert!(s.is_empty());
    }

    #[test]
    fn remove_missing_does_not_mark_dirty() {
        let mut s = Session::new();
        assert!(s.remove("nope").is_none());
        assert!(!s.is_dirty());
    }

    #[test]
    fn clear_wipes_all_keys() {
        let mut s = Session::new();
        s.set("a", 1);
        s.set("b", 2);
        s.clear();
        assert!(s.is_empty());
        assert!(s.is_dirty());
    }

    #[test]
    fn keys_iterates_inserted_keys() {
        let mut s = Session::new();
        s.set("a", 1);
        s.set("b", 2);
        let mut keys: Vec<&String> = s.keys().collect();
        keys.sort();
        assert_eq!(
            keys.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
            vec!["a", "b"]
        );
    }

    // -------- SessionStore

    #[tokio::test]
    async fn save_then_load_roundtrips() {
        let store = store();
        let mut s = Session::new();
        s.set("user_id", 42_i64);
        s.set("name", "Alice");
        let id = store.save(&s).await.unwrap();

        let loaded = store.load(&id).await.unwrap().unwrap();
        assert_eq!(loaded.get::<i64>("user_id"), Some(42));
        assert_eq!(loaded.get::<String>("name").as_deref(), Some("Alice"));
        // Loaded session starts clean.
        assert!(!loaded.is_dirty());
    }

    #[tokio::test]
    async fn load_unknown_id_returns_none() {
        let store = store();
        assert!(store.load("does-not-exist").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn destroy_removes_session() {
        let store = store();
        let id = store.save(&Session::new()).await.unwrap();
        assert!(store.load(&id).await.unwrap().is_some());
        store.destroy(&id).await.unwrap();
        assert!(store.load(&id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn touch_extends_ttl_on_existing_session() {
        let store = store();
        let id = store.save(&Session::new()).await.unwrap();
        assert!(store.touch(&id).await.unwrap());
        assert!(store.load(&id).await.unwrap().is_some());
    }

    /// A cache where a logout lands inside every `get` and `touch`.
    struct LogoutMidTouch(InMemoryCache);

    #[async_trait::async_trait]
    impl crate::cache::Cache for LogoutMidTouch {
        async fn get(&self, key: &str) -> Result<Option<String>, CacheError> {
            let v = self.0.get(key).await?;
            self.0.delete(key).await?;
            Ok(v)
        }
        async fn set(&self, k: &str, v: &str, t: Option<Duration>) -> Result<(), CacheError> {
            self.0.set(k, v, t).await
        }
        async fn touch(&self, k: &str, t: Option<Duration>) -> Result<bool, CacheError> {
            self.0.delete(k).await?;
            self.0.touch(k, t).await
        }
        async fn delete(&self, key: &str) -> Result<(), CacheError> {
            self.0.delete(key).await
        }
        async fn exists(&self, key: &str) -> Result<bool, CacheError> {
            self.0.exists(key).await
        }
        async fn clear(&self) -> Result<(), CacheError> {
            self.0.clear().await
        }
    }

    /// Touch must not write back a session destroyed under it.
    #[tokio::test]
    async fn touch_does_not_revive_a_destroyed_session() {
        let inner = StdArc::new(LogoutMidTouch(InMemoryCache::new()));
        let store = SessionStore::new(inner.clone());
        let id = store.save(&Session::new()).await.unwrap();
        assert!(!store.touch(&id).await.unwrap());
        assert!(store.load(&id).await.unwrap().is_none(), "session revived");
    }

    #[tokio::test]
    async fn touch_returns_false_on_missing_session() {
        let store = store();
        assert!(!store.touch("does-not-exist").await.unwrap());
    }

    #[tokio::test]
    async fn save_with_id_rewrites_existing_session() {
        let store = store();
        let mut s = Session::new();
        s.set("v", 1);
        let id = store.save(&s).await.unwrap();
        // Change it and save under the same id.
        let mut loaded = store.load(&id).await.unwrap().unwrap();
        loaded.set("v", 2);
        store.save_with_id(&id, &loaded).await.unwrap();
        let again = store.load(&id).await.unwrap().unwrap();
        assert_eq!(again.get::<i64>("v"), Some(2));
    }

    #[tokio::test]
    async fn each_save_generates_distinct_id() {
        let store = store();
        let id1 = store.save(&Session::new()).await.unwrap();
        let id2 = store.save(&Session::new()).await.unwrap();
        assert_ne!(id1, id2);
    }

    #[tokio::test]
    async fn corrupted_cache_value_loads_as_none() {
        let store = store();
        // Plant garbage under a session key.
        store
            .cache
            .set(
                "session:corrupt",
                "not-json-{}",
                Some(Duration::from_secs(60)),
            )
            .await
            .unwrap();
        // load() must not panic; it returns None.
        assert!(store.load("corrupt").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn complex_value_roundtrips() {
        let store = store();
        let mut s = Session::new();
        let payload = serde_json::json!({"role": "admin", "perms": ["read", "write"]});
        s.set("ctx", payload.clone());
        let id = store.save(&s).await.unwrap();
        let loaded = store.load(&id).await.unwrap().unwrap();
        assert_eq!(loaded.get::<serde_json::Value>("ctx"), Some(payload));
    }

    /// Unscoped keys stay `session:<id>`; a tenant's carry its org id and slug.
    #[tokio::test]
    async fn session_keys_are_bare_or_bound_to_the_tenant() {
        let root: BoxedCache = StdArc::new(InMemoryCache::new());
        let id = SessionStore::new(root.clone())
            .save(&Session::new())
            .await
            .unwrap();
        assert!(root.exists(&format!("session:{id}")).await.unwrap());
        #[cfg(feature = "tenancy")]
        {
            use crate::core::tenant::TenantSlug;
            let acme = SessionStore::new(root.clone()).for_tenant(&TenantSlug::new(1, "acme"));
            let heir = SessionStore::new(root.clone()).for_tenant(&TenantSlug::new(2, "acme"));
            let id = acme.save(&Session::new()).await.unwrap();
            let key = format!("tenant:#org:1:acme:session:{id}");
            assert!(root.exists(&key).await.unwrap());
            assert!(
                heir.load(&id).await.unwrap().is_none(),
                "slug reuse loads it"
            );
            assert!(SessionStore::new(root).load(&id).await.unwrap().is_none());
        }
    }

    /// Logins list per user by a key that is not the id; revoke ends one.
    #[tokio::test]
    async fn login_lists_and_revokes_per_user() {
        let store = store();
        let a = store.login("u1", &Session::new()).await.unwrap();
        let b = store.login("u1", &Session::new()).await.unwrap();
        let other = store.login("u2", &Session::new()).await.unwrap();
        let listed = store.sessions_of("u1").await.unwrap();
        assert_eq!(listed.len(), 2);
        assert!(listed.iter().all(|i| i.key != a && i.key != b));
        let u2_key = store.sessions_of("u2").await.unwrap()[0].key.clone();
        assert!(
            !store.revoke("u1", &u2_key).await.unwrap(),
            "revoked another user's"
        );
        assert!(store.revoke("u1", &listed[0].key).await.unwrap());
        assert!(store.load(&a).await.unwrap().is_none());
        assert!(store.load(&b).await.unwrap().is_some());
        assert!(store.load(&other).await.unwrap().is_some());
        assert_eq!(store.sessions_of("u1").await.unwrap().len(), 1);
        assert_eq!(
            store.load(&b).await.unwrap().unwrap().user(),
            Some(SessionOwner::from("u1"))
        );
    }

    /// A user id and an app key that reads like one are different owners.
    #[tokio::test]
    async fn an_app_key_and_a_user_id_are_separate_owners() {
        let store = store();
        let user = UserId::new(1);
        let op = store.login("op:1", &Session::new()).await.unwrap();
        let mine = store.login(user, &Session::new()).await.unwrap();
        assert_eq!(store.sessions_of(user).await.unwrap().len(), 1);
        assert_eq!(store.sessions_of("op:1").await.unwrap().len(), 1);
        store.revoke_all(user, None).await.unwrap();
        assert!(store.load(&mine).await.unwrap().is_none());
        assert!(
            store.load(&op).await.unwrap().is_some(),
            "op:1 ended with user 1"
        );
        let owner = store.load(&op).await.unwrap().unwrap().user().unwrap();
        assert_eq!(owner.user_id(), None, "op:1 read as a user");
        assert_eq!(SessionOwner::from(user).user_id(), Some(user));
        assert_eq!(
            SessionOwner::from("01").user_id(),
            None,
            "not the form From<UserId> writes"
        );
        for key in ["0", "-1"] {
            assert_eq!(
                SessionOwner::from(key).user_id(),
                None,
                "{key} read as a user"
            );
        }
    }

    /// `revoke_all` ends a session the index lost, and keeps the named one.
    #[tokio::test]
    async fn revoke_all_ends_unlisted_sessions_and_keeps_one() {
        let store = store();
        let keep = store.login("u", &Session::new()).await.unwrap();
        let lost = store.login("u", &Session::new()).await.unwrap();
        store
            .cache
            .delete(&store.user_key("user", "u"))
            .await
            .unwrap();
        let listed = store.login("u", &Session::new()).await.unwrap();
        store.revoke_all("u", Some(&keep)).await.unwrap();
        assert!(
            store.load(&lost).await.unwrap().is_none(),
            "unlisted survived"
        );
        assert!(store.load(&listed).await.unwrap().is_none());
        assert!(store.load(&keep).await.unwrap().is_some());
        assert_eq!(store.sessions_of("u").await.unwrap().len(), 1);
        // A later login is live again.
        let next = store.login("u", &Session::new()).await.unwrap();
        assert!(store.load(&next).await.unwrap().is_some());
    }

    /// A generation outlives the cache's default TTL: later logins stay in,
    /// a session the revoke missed stays out.
    #[tokio::test]
    async fn the_revoke_generation_never_expires() {
        let cache: BoxedCache =
            StdArc::new(InMemoryCache::with_default_ttl(Duration::from_millis(30)));
        let store = SessionStore::new(cache);
        let missed = store.login("u", &Session::new()).await.unwrap();
        store
            .cache
            .delete(&store.user_key("user", "u"))
            .await
            .unwrap();
        store.revoke_all("u", None).await.unwrap();
        let next = store.login("u", &Session::new()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(store.load(&next).await.unwrap().is_some(), "logged out");
        assert!(store.load(&missed).await.unwrap().is_none(), "revived");
    }

    /// Checks the kept session at every delete `revoke_all` makes.
    struct ProbeOnDelete {
        inner: BoxedCache,
        probe: std::sync::OnceLock<(SessionStore, String)>,
        lost: std::sync::atomic::AtomicBool,
    }

    #[async_trait::async_trait]
    impl crate::cache::Cache for ProbeOnDelete {
        async fn get(&self, key: &str) -> Result<Option<String>, CacheError> {
            self.inner.get(key).await
        }
        async fn set(&self, k: &str, v: &str, t: Option<Duration>) -> Result<(), CacheError> {
            self.inner.set(k, v, t).await
        }
        async fn set_forever(&self, k: &str, v: &str) -> Result<(), CacheError> {
            self.inner.set_forever(k, v).await
        }
        async fn touch(&self, k: &str, t: Option<Duration>) -> Result<bool, CacheError> {
            self.inner.touch(k, t).await
        }
        async fn delete(&self, key: &str) -> Result<(), CacheError> {
            if let Some((store, kept)) = self.probe.get() {
                if store.load(kept).await.ok().flatten().is_none() {
                    self.lost.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }
            self.inner.delete(key).await
        }
        async fn exists(&self, key: &str) -> Result<bool, CacheError> {
            self.inner.exists(key).await
        }
        async fn clear(&self) -> Result<(), CacheError> {
            self.inner.clear().await
        }
    }

    /// The kept session loads at every step of `revoke_all`, not only at the end.
    #[tokio::test]
    async fn the_kept_session_stays_live_during_revoke_all() {
        let inner: BoxedCache = StdArc::new(InMemoryCache::new());
        let probe = StdArc::new(ProbeOnDelete {
            inner: inner.clone(),
            probe: std::sync::OnceLock::new(),
            lost: std::sync::atomic::AtomicBool::new(false),
        });
        let store = SessionStore::new(probe.clone());
        let keep = store.login("u", &Session::new()).await.unwrap();
        let other = store.login("u", &Session::new()).await.unwrap();
        let _ = probe.probe.set((SessionStore::new(inner), keep.clone()));
        store.revoke_all("u", Some(&keep)).await.unwrap();
        assert!(
            !probe.lost.load(std::sync::atomic::Ordering::SeqCst),
            "kept session failed to load mid-call"
        );
        assert!(store.load(&keep).await.unwrap().is_some());
        assert!(store.load(&other).await.unwrap().is_none());
        // A later revoke without it ends it.
        store.revoke_all("u", None).await.unwrap();
        assert!(store.load(&keep).await.unwrap().is_none());
    }

    /// A counter written before the record format still revokes.
    #[tokio::test]
    async fn a_bare_counter_generation_still_counts() {
        let store = store();
        let s = store.login("u", &Session::new()).await.unwrap();
        store
            .cache
            .set(&store.user_key("gen", "u"), "3", None)
            .await
            .unwrap();
        assert!(store.load(&s).await.unwrap().is_none());
        store.revoke_all("u", None).await.unwrap();
        let next = store.login("u", &Session::new()).await.unwrap();
        assert!(store.load(&next).await.unwrap().is_some());
    }

    /// A cookie naming the index or generation key loads nothing.
    #[tokio::test]
    async fn index_keys_never_load_as_sessions() {
        let store = store();
        store.login("u", &Session::new()).await.unwrap();
        store.revoke_all("u", None).await.unwrap();
        assert!(store.load("user:u").await.unwrap().is_none());
        assert!(store.load("gen:u").await.unwrap().is_none());
    }

    #[test]
    fn generated_id_is_url_safe_and_192_bits() {
        let id = generate_id();
        // 24 bytes encoded = ceil(24*4/3) = 32 chars (no padding).
        assert_eq!(id.len(), 32);
        assert!(id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
    }

    #[test]
    fn generated_ids_are_distinct() {
        let a = generate_id();
        let b = generate_id();
        assert_ne!(a, b);
    }

    /// A session in use longer than one TTL is still listed and revocable.
    #[tokio::test]
    async fn an_active_session_stays_in_the_users_list() {
        let cache: BoxedCache = StdArc::new(InMemoryCache::new());
        let ttl = Duration::from_millis(600);
        let store = SessionStore::new(cache).ttl(ttl);
        let id = store.login("u1", &Session::new()).await.unwrap();
        for _ in 0..12 {
            tokio::time::sleep(ttl / 4).await;
            assert!(store.touch(&id).await.unwrap());
        }
        let listed = store.sessions_of("u1").await.unwrap();
        assert_eq!(listed.len(), 1, "the list forgot a live session");
        assert!(store.revoke("u1", &listed[0].key).await.unwrap());
        assert!(store.load(&id).await.unwrap().is_none());
    }
}
