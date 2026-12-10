//! Typed ids for who acts: a user or an agent. Ungated, so sessions and
//! audit can name a user without the `tenancy` feature.

/// A `rustango_users.id`, as the auth and permission APIs take it.
///
/// Distinct from `RoleId` and [`AgentId`] so a swapped call does not compile.
/// No `From<i64>`: build one with [`UserId::new`] or `User::user_id`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UserId(i64);

impl UserId {
    /// Wrap a raw `rustango_users.id`.
    #[must_use]
    pub const fn new(id: i64) -> Self {
        Self(id)
    }

    /// The raw id.
    #[must_use]
    pub const fn get(self) -> i64 {
        self.0
    }
}

impl std::fmt::Display for UserId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl From<UserId> for super::SqlValue {
    fn from(id: UserId) -> Self {
        Self::I64(id.0)
    }
}

/// A `rustango_agents.id`: the subject of an agent token, never a user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AgentId(i64);

impl AgentId {
    /// Wrap a raw `rustango_agents.id`.
    #[must_use]
    pub const fn new(id: i64) -> Self {
        Self(id)
    }

    /// The raw id.
    #[must_use]
    pub const fn get(self) -> i64 {
        self.0
    }
}

impl std::fmt::Display for AgentId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl From<AgentId> for super::SqlValue {
    fn from(id: AgentId) -> Self {
        Self::I64(id.0)
    }
}
