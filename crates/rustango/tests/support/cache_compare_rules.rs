//! The `delete_if` and `touch_if` rules every cache backend shares.

use rustango::cache::{Cache, CacheError};

/// `delete_if` and `touch_if` act only while the key is live and holds exactly
/// the expected text.
pub async fn assert_compare_rules(cache: &dyn Cache, name: &str) {
    use std::time::Duration;
    let long = Some(Duration::from_secs(60));
    cache.set("cmp:k", "Token", long).await.unwrap();
    for other in ["token", "Token ", "Tokén", "", "x"] {
        assert!(
            !cache.delete_if("cmp:k", other).await.unwrap(),
            "{name}: delete_if matched {other:?}"
        );
        assert!(
            !cache.touch_if("cmp:k", other, None).await.unwrap(),
            "{name}: touch_if matched {other:?}"
        );
    }
    assert_eq!(cache.get("cmp:k").await.unwrap().as_deref(), Some("Token"));
    assert!(cache.delete_if("cmp:k", "Token").await.unwrap(), "{name}");
    assert_eq!(cache.get("cmp:k").await.unwrap(), None, "{name}: kept");
    assert!(!cache.delete_if("cmp:k", "Token").await.unwrap(), "{name}");
    assert!(!cache.touch_if("cmp:k", "Token", long).await.unwrap());
    assert_eq!(cache.get("cmp:k").await.unwrap(), None, "{name}: revived");

    // A refused touch keeps the old TTL, a good one moves it.
    let short = Some(Duration::from_millis(1500));
    cache.set("cmp:mine", "a", short).await.unwrap();
    cache.set("cmp:theirs", "b", short).await.unwrap();
    assert!(cache.touch_if("cmp:mine", "a", long).await.unwrap());
    // The same TTL again still counts as a write.
    assert!(cache.touch_if("cmp:mine", "a", long).await.unwrap());
    assert!(!cache.touch_if("cmp:theirs", "a", long).await.unwrap());
    tokio::time::sleep(Duration::from_millis(1700)).await;
    assert_eq!(cache.get("cmp:mine").await.unwrap().as_deref(), Some("a"));
    // Expired: neither touched nor deleted, even with the right value.
    assert!(!cache.touch_if("cmp:theirs", "b", long).await.unwrap());
    assert!(!cache.delete_if("cmp:theirs", "b").await.unwrap());
    assert_eq!(cache.get("cmp:theirs").await.unwrap(), None, "{name}");

    // No TTL: the entry stays for good.
    cache.set("cmp:ever", "a", short).await.unwrap();
    assert!(cache.touch_if("cmp:ever", "a", None).await.unwrap());
    tokio::time::sleep(Duration::from_millis(1700)).await;
    assert!(cache.exists("cmp:ever").await.unwrap(), "{name}: expired");

    for e in [
        cache.delete_if("cmp:ever", "a\0").await,
        cache.touch_if("cmp:ever", "a\0", None).await,
    ] {
        assert!(matches!(e, Err(CacheError::Serialization(_))), "{name}");
    }
    cache.delete("cmp:mine").await.unwrap();
    cache.delete("cmp:ever").await.unwrap();
}

/// A value written while `delete_if` runs is never deleted: the check and the
/// delete are one step.
pub async fn assert_delete_if_is_atomic(cache: &dyn Cache, name: &str, rounds: usize) {
    for i in 0..rounds {
        let (old, new) = (format!("old{i}"), format!("new{i}"));
        cache.set("cmp:race", &old, None).await.unwrap();
        let (freed, set) = tokio::join!(
            cache.delete_if("cmp:race", &old),
            cache.set("cmp:race", &new, None)
        );
        freed.unwrap();
        set.unwrap();
        assert_eq!(
            cache.get("cmp:race").await.unwrap().as_deref(),
            Some(new.as_str()),
            "{name}: round {i} deleted a newer value"
        );
    }
    cache.delete("cmp:race").await.unwrap();
}
