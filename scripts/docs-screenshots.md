# Docs screenshots

`node scripts/docs-screenshots.mjs [--out DIR] [--only name,name] [--no-build]` retakes every admin,
operator-console and cookbook admin screenshot (1680 px wide, light theme, default palette).
It builds and boots the SQLite `docs_screens` example (`crates/rustango/examples/docs_screens`),
signs in, and writes the PNGs to `DIR` (default `target/docs-screens`) under the names the docs use.
Needs Node 18+ and network on first run (Playwright is installed into `~/.cache/rustango-docs-screens`, not the repo).
Copy the PNGs into `docs/img/` and the cookbook `screenshots/` folder after reviewing them.
