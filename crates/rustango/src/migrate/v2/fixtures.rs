//! Golden checksum fixtures. The hashes come from an independent
//! implementation of the canonical form and are frozen: changing one breaks
//! every ledger that recorded it.

use super::load;
use std::path::Path;

/// `(file name, text, checksum alg 1)`.
pub(super) const CHECKSUM_GOLDENS: &[(&str, &str, &str)] = &[
    (
        "0002_create_invoice.json",
        include_str!("fixtures/0002_create_invoice.json"),
        "19a833ec731b8c9d60cf16bfeb9a548605692cb685e741834dada4daed8eeb02",
    ),
    (
        "0003_pg_trgm_index.json",
        include_str!("fixtures/0003_pg_trgm_index.json"),
        "15931edc378442f4df21ccdad484ecfb6219adb093d4e13ae4efa9cab432155f",
    ),
    (
        "0004_escapes.json",
        include_str!("fixtures/0004_escapes.json"),
        "3cc4be3a093f651369c6ec1676a12123a8b0f8eedaf8b90e32c9fc4d57d80f36",
    ),
    (
        "0012_add_locale_to_user.json",
        include_str!("fixtures/0012_add_locale_to_user.json"),
        "7287f388ba3d9d02910fcab9c72e865b86d6d2f08df7fc0322c0f5a3ee2899b6",
    ),
    (
        "0013_portable_defaults.json",
        include_str!("fixtures/0013_portable_defaults.json"),
        "9a2f8f84467c710fccbe18c5d712a3df62278a0483f79420e4e953910355068c",
    ),
    (
        "0014_adopt_column.json",
        include_str!("fixtures/0014_adopt_column.json"),
        "a7779609726e6218dc183f145c022c92683b66e9d787a5a4a2406098aab30702",
    ),
    (
        "0015_adopt_column_indexes.json",
        include_str!("fixtures/0015_adopt_column_indexes.json"),
        "98cfd0ab92ed9a3993bac50e647be34a9e9607ffe8295b2276a56a757006a161",
    ),
];

/// Every fixture is a valid v2 file, and the loader records the golden checksum.
#[test]
fn fixtures_load_with_their_golden_checksum() {
    for (name, text, want) in CHECKSUM_GOLDENS {
        let loaded = load::load_file(Path::new(name), text).unwrap();
        assert_eq!(loaded.checksum, *want, "{name}");
    }
}

/// `(file name, text, checksum, state hash)` of checkpoints as 0.98.0 writes
/// them: one with tables in another schema, which makes it `format` 2, and one
/// without. Adopted projects hold such hashes.
const CHECKPOINTS_OF_0_98: &[(&str, &str, &str, &str)] = &[
    (
        "0016_adopt_state.json",
        include_str!("fixtures/0016_adopt_state.json"),
        "8ab590935e46c2df4a749531ea7004b774f613d9812c8576129ad03680f20e5c",
        // From an independent implementation, too.
        "bd266ee695784130dac0a74aea7558ea24d6a7b38b5bed3ef2891eab16717bbe",
    ),
    (
        "0017_adopt_unplaced.json",
        include_str!("fixtures/0017_adopt_unplaced.json"),
        "778062be77cb6e5916e5082263ee4de43de20a95c2e12e353656007fcdbbed01",
        "8eae8577b67c436af482f62aba65ba6e36dd218338df7ee8cf2d73307876788b",
    ),
];

/// Checkpoints using every field a state has keep loading, with the hashes
/// 0.98.0 recorded.
#[test]
fn the_checkpoint_state_hash_is_frozen() {
    use super::state::{HashMemo, State};
    for (name, text, checksum, want) in CHECKPOINTS_OF_0_98 {
        let loaded =
            load::load_file(Path::new(name), text).unwrap_or_else(|e| panic!("{name}: {e:?}"));
        assert_eq!(loaded.checksum, *checksum, "{name}");
        let state = State::from_doc(loaded.file.state.expect("a checkpoint has a state"));
        assert_eq!(state.hash(&mut HashMemo::default()), *want, "{name}");
        assert_eq!(
            loaded.file.base.expect("base").state_sha256,
            *want,
            "{name}"
        );
    }
}
