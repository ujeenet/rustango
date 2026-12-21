//! The shop from `docs/actix-web.md`. `build.rs` takes the code from the page,
//! so a page that no longer compiles fails here.

include!(concat!(env!("OUT_DIR"), "/shop.rs"));
