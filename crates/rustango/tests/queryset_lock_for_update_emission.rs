//! Unit test for `QuerySet::select_for_update`: the compiled
//! SelectQuery carries a lock mode, and an unlocked one carries none.

use rustango::sql::Auto;
use rustango::Model;

#[derive(Model, Debug, Clone)]
#[rustango(table = "lfu_post")]
#[allow(dead_code)]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 80)]
    pub title: String,
}

#[test]
fn select_for_update_sets_a_lock_mode() {
    let locked = Post::objects().select_for_update().compile().unwrap();
    let plain = Post::objects().compile().unwrap();
    assert!(locked.lock_mode.is_some());
    assert!(plain.lock_mode.is_none());
}
