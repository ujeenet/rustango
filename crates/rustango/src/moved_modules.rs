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
    // text
    numberformat => text::numberformat;
    timesince => text::timesince;
    dateformat => text::dateformat;
    dateparse => text::dateparse;
    dates => text::dates;
    http_date => text::http_date;
    base36 => text::base36;
    base62 => text::base62;
    #[cfg(feature = "_rand")]
    lorem => text::lorem;
    csv => text::csv;
    // crypto
    #[cfg(feature = "_signing")]
    signing => crypto::signing;
    #[cfg(feature = "signed_url")]
    signed_url => crypto::signed_url;
    #[cfg(feature = "secrets")]
    secrets => crypto::secrets;
    #[cfg(any(feature = "csrf", feature = "passkey", feature = "oauth2"))]
    sealed => crypto::sealed;
    #[cfg(feature = "_rand")]
    random => crypto::random;
}
