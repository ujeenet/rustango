//! Names made for an index or a rule: `{table}_{words}`. They follow a rename
//! of the table, or a new table with the old name could not have the same ones.
//! A name chosen in code has no [`MadeOf`] and stays.

use super::{DynIdent, DynModelSpec};

/// The words of a made name after the table's.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MadeOf {
    /// Its columns.
    Columns,
    Words(String),
}

/// Room for `_12` under the 63 bytes of PostgreSQL.
const LONGEST: usize = 60;

/// `{table}_{words}`; past [`LONGEST`] its end is a hash, so two long names differ.
fn base(table: &DynIdent, words: &str) -> String {
    let full = format!("{table}_{words}");
    if full.len() <= LONGEST {
        return full;
    }
    // FNV-1a: the same in every version, as the name is looked for again.
    let hash = full.bytes().fold(0x811c_9dc5_u32, |h, b| {
        (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
    });
    format!("{}_{hash:08x}", &full[..LONGEST - 9])
}

/// The first free name of `table` for `words`.
pub(crate) fn made(table: &DynIdent, words: &str, taken: &dyn Fn(&str) -> bool) -> DynIdent {
    let base = base(table, words);
    let numbered = (2..).map(|n| format!("{base}_{n}"));
    let mut all = std::iter::once(base.clone()).chain(numbered);
    let name = all.find(|n| !taken(n)).expect("numbers do not end");
    DynIdent::new(name).expect("a table's name and plain words")
}

/// The words of an index over `columns`.
pub(crate) fn words_of<'c>(columns: impl Iterator<Item = &'c DynIdent>) -> String {
    let names: Vec<&str> = columns.map(DynIdent::as_str).collect();
    format!("{}_idx", names.join("_"))
}

impl DynModelSpec {
    /// Each index and check: its name and the words it is made of.
    fn made_parts(&mut self) -> Vec<(&mut DynIdent, Option<String>)> {
        let indexes = self.indexes.iter_mut().map(|i| {
            let words = i.made_of.as_ref().map(|m| match m {
                MadeOf::Columns => words_of(i.columns.iter().map(|c| &c.name)),
                MadeOf::Words(w) => w.clone(),
            });
            (&mut i.name, words)
        });
        let checks = self.checks.iter_mut().map(|c| {
            let words = c.made_of.as_ref().and_then(|m| match m {
                MadeOf::Words(w) => Some(w.clone()),
                MadeOf::Columns => None,
            });
            (&mut c.name, words)
        });
        indexes.chain(checks).collect()
    }

    /// Give the parts of this renamed `was` the names they would be made with
    /// now. `keeps` says which stay as they are.
    #[cfg_attr(not(feature = "tables"), allow(dead_code))]
    pub(crate) fn follow(&mut self, was: &Self, keeps: &[DynIdent], taken: &dyn Fn(&str) -> bool) {
        let table = self.table.clone();
        let mut was = was.clone();
        let old_table = was.table.clone();
        let mut used: Vec<String> = was.part_names().map(ToString::to_string).collect();
        for ((name, words), (_, before)) in self.made_parts().into_iter().zip(was.made_parts()) {
            let (Some(words), Some(before)) = (words, before) else {
                continue;
            };
            if keeps.contains(name) || base(&table, &words) == base(&old_table, &before) {
                continue;
            }
            *name = made(&table, &words, &|n| taken(n) || used.iter().any(|u| u == n));
            used.push(name.to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_name_ends_in_a_hash_and_two_differ() {
        let table = DynIdent::new("ud_".to_owned() + &"a".repeat(55)).unwrap();
        let free = |_: &str| false;
        let [a, b] = ["price_idx", "price_max_idx"].map(|w| made(&table, w, &free));
        assert_ne!(a, b);
        assert_eq!(a.as_str().len(), LONGEST);
        let second = made(&table, "price_idx", &|n| n == a.as_str());
        assert_eq!(second.as_str(), format!("{a}_2"));
        let short = DynIdent::new("ud_a").unwrap();
        assert_eq!(made(&short, "price_idx", &free).as_str(), "ud_a_price_idx");
    }
}
