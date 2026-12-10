//! `#[derive(Model)]` must compile outside rustango. The error variants and
//! M2M managers it builds are non_exhaustive or have private fields, so the
//! derive calls hidden constructors instead of emitting struct literals.

use rustango::prelude::*;
use rustango::sql::Auto;
use rustango::Model;

// Audited: the bulk paths build `ExecError::AuditUnsupported`, the
// RETURNING check `SqlError::BulkInsertReturningMismatch`.
#[derive(Model, Clone)]
#[rustango(
    table = "hc_post",
    audit(track = "title"),
    m2m(
        name = "tags",
        to = "hc_tag",
        through = "hc_post_tags",
        src = "post_id",
        dst = "tag_id"
    )
)]
#[rustango(generic_m2m(
    name = "labels",
    through = "hc_labels",
    pk_column = "owner_id",
    ct_column = "owner_type",
    related_column = "label_id"
))]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 200)]
    pub title: String,
}

// A non-Auto key: `sole()` builds `MultipleRowsReturned`, the PK-less
// bulk paths `MissingPrimaryKey`.
#[derive(Model, Clone)]
#[rustango(table = "hc_tag")]
pub struct Tag {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 50)]
    pub name: String,
}

// Compile-only: never called.
#[allow(dead_code)]
fn _managers(post: &Post) {
    let tags = post.tags_m2m();
    assert_eq!(tags.through(), "hc_post_tags");
    let labels = post.labels_m2m();
    assert_eq!(labels.ct_col(), "owner_type");
}

#[allow(dead_code)]
async fn _sole(pool: &rustango::sql::Pool) -> Result<Tag, rustango::sql::ExecError> {
    Tag::sole("name", "x", pool).await
}
