// Old root paths of modules that moved into a group in 0.80.0. Hidden;
// removed at 1.0.0. Each alias carries its target's `#[cfg]`
// (tests/module_moves.rs checks it).

macro_rules! moved_modules {
    ($($(#[$cfg:meta])* $old:ident => $($new:ident)::+;)*) => {$(
        $(#[$cfg])*
        #[doc(hidden)]
        pub mod $old {
            // A target can be empty under some feature sets.
            #[allow(unused_imports)]
            pub use crate::$($new)::+::*;
        }
    )*};
}

moved_modules! {
    // testkit
    #[cfg(any(feature = "admin", feature = "test-client"))]
    test_client => testkit::client;
    #[cfg(any(feature = "admin", feature = "test-client"))]
    test_server => testkit::server;
    test_assertions => testkit::assertions;
    test_filter => testkit::filter;
    test_data => testkit::data;
    test_factory => testkit::factory;
    #[cfg(feature = "config")]
    test_settings => testkit::settings;
    test_db => testkit::db;
}
