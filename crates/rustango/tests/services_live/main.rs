//! `services_live` test binary: one module per suite file in this directory.
//! `pub`, so a suite's public items stay exempt from dead-code as when
//! each file was its own crate root.

pub mod cache_redis_incr_live;
pub mod cache_redis_prefix_live;
pub mod cache_redis_timeout_live;
pub mod media_collections_tags_live;
pub mod media_live;
pub mod media_live_seed;
pub mod s3_live_presign;
pub mod s3_live_seed;
