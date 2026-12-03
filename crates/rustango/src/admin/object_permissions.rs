//! Moved to [`crate::auth::object_permissions`] in 0.80.0; the old paths
//! stay re-exported here.

pub use crate::auth::object_permissions::{
    is_allowed, AdminSuperuserFields, AdminWrite, ObjectPermissionFn,
};
