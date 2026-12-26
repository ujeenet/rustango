//! The checks shared by the "Coming from ..." pages: the page is published,
//! and every API name and command it cites exists in the crate source.

use std::path::{Path, PathBuf};

#[path = "rust_files.rs"]
mod rust_files;

pub struct FrameworkMap {
    /// `env!("CARGO_MANIFEST_DIR")` of the calling test.
    pub crate_dir: &'static str,
    pub page: &'static str,
    /// Folders under `docs/` that hold the page; `""` is English.
    pub locales: &'static [&'static str],
    /// Every Rustango API name the page cites, with the keyword that defines it.
    pub cited: &'static [(&'static str, &'static str)],
    /// Verbs the page names, each a string literal in the CLI sources.
    pub verbs: &'static [&'static str],
}

impl FrameworkMap {
    fn docs_dir(&self) -> PathBuf {
        Path::new(self.crate_dir).join("../../docs")
    }

    pub fn assert_published(&self) {
        for dir in self.locales {
            let path = self.docs_dir().join(dir).join(self.page);
            let text = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("{} is missing: {e}", path.display()));
            assert!(text.starts_with("# "), "{} has no title", path.display());
        }
        let index = std::fs::read_to_string(self.docs_dir().join("index.toml")).unwrap();
        assert!(
            index.contains(&format!("\"{}\"", self.page)),
            "docs/index.toml does not list {}",
            self.page
        );
    }

    pub fn assert_every_locale_cites_the_names(&self) {
        for dir in self.locales {
            let path = self.docs_dir().join(dir).join(self.page);
            let text = std::fs::read_to_string(&path).unwrap();
            let names = self.cited.iter().map(|(name, _)| name).chain(self.verbs);
            for name in names {
                assert!(
                    text.contains(name),
                    "{} does not cite `{name}`",
                    path.display()
                );
            }
        }
    }

    pub fn assert_every_name_exists(&self) {
        let mut files = Vec::new();
        rust_files::rust_files(&Path::new(self.crate_dir).join("src"), &mut files);
        let src: String = files
            .iter()
            .map(|p| std::fs::read_to_string(p).unwrap() + "\n")
            .collect();
        for (name, keyword) in self.cited {
            assert!(
                defines(&src, keyword, name),
                "`{keyword} {name}` is not defined under crates/rustango/src"
            );
        }
        for verb in self.verbs {
            assert!(
                src.contains(&format!("\"{verb}\"")),
                "CLI verb `{verb}` is not in crates/rustango/src"
            );
        }
    }
}

fn defines(src: &str, keyword: &str, name: &str) -> bool {
    src.lines().any(|l| {
        let t = l.trim_start();
        let t = t
            .strip_prefix("pub(crate) ")
            .or_else(|| t.strip_prefix("pub "))
            .unwrap_or(t);
        let t = t.strip_prefix("async ").unwrap_or(t);
        t.strip_prefix(keyword)
            .and_then(|r| r.trim_start().strip_prefix(name))
            .is_some_and(|r| !r.starts_with(|c: char| c.is_alphanumeric() || c == '_'))
    })
}
