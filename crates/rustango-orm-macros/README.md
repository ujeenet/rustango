# rustango-orm-macros (deprecated)

**Deprecated.** This crate only re-exports `Model`, `Form` and `embed_migrations!` from [`rustango-macros`](https://crates.io/crates/rustango-macros). The `rustango` crate re-exports the same macros, so depend on `rustango` alone. There is no standalone `rustango-orm` crate, and 0.90 is the last release of this one.

## Moving off it

```toml
[dependencies]
# remove: rustango-orm-macros = "0.80"
rustango = { version = "0.80", default-features = false, features = ["sqlite"] }
```

```rust
// before: use rustango_orm_macros::{Form, Model};
use rustango::{Form, Model};
```

Nothing else changes: these are the same macros.

## License

MIT OR Apache-2.0.
