//! An admin whose fieldsets leave out a NOT NULL column with no default
//! refuses to build: its create form could never save a row.
//! Own binary: the bad model would refuse every other admin built beside it.

#![cfg(all(feature = "sqlite", feature = "admin"))]

use rustango::admin::Builder;
use rustango::sql::{Auto, Pool};
use std::panic;
use std::panic::AssertUnwindSafe;

#[derive(rustango::Model, Debug)]
#[rustango(
    table = "adm_omit_post",
    admin(fieldsets = "Content: title | Extra: note")
)]
#[allow(dead_code)]
pub struct OmitPost {
    #[rustango(primary_key)]
    id: Auto<i64>,
    #[rustango(max_length = 50)]
    title: String,
    #[rustango(max_length = 50)]
    slug: String,
    #[rustango(max_length = 50, default = "'x'")]
    kind: String,
    #[rustango(max_length = 50)]
    note: Option<String>,
}

async fn pool() -> Pool {
    Pool::connect("sqlite::memory:").await.unwrap()
}

/// The panic names the model and only the column nothing fills.
#[tokio::test]
async fn a_required_column_left_out_of_the_fieldsets_refuses_the_build() {
    let builder = Builder::new(pool().await);
    let err = panic::catch_unwind(AssertUnwindSafe(|| builder.build()))
        .expect_err("the build must refuse");
    let msg = err.downcast_ref::<String>().cloned().unwrap_or_default();
    assert!(msg.contains("OmitPost (slug)"), "{msg}");
    assert!(!msg.contains("kind") && !msg.contains("note"), "{msg}");
}

/// A table this admin cannot add to has no create form to refuse.
#[tokio::test]
async fn a_read_only_table_is_not_refused() {
    let _ = Builder::new(pool().await)
        .read_only(["adm_omit_post"])
        .build();
}

/// Fixed perms that cannot add to the table build, as they did before.
#[tokio::test]
async fn fixed_perms_without_add_are_not_refused() {
    let _ = Builder::new(pool().await)
        .with_user_perms(["adm_omit_post.view".to_owned()])
        .build();
}

#[tokio::test]
async fn fixed_perms_with_add_are_refused() {
    let builder = Builder::new(pool().await).with_user_perms(["adm_omit_post.add".to_owned()]);
    assert!(panic::catch_unwind(AssertUnwindSafe(|| builder.build())).is_err());
}
