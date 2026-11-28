//! Canonical bounded inventories and the three-way comparison used by every interface.
use crate::api::user_data::{Entry, InventoryKey};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default)]
pub struct Snapshot {
    entries: BTreeMap<InventoryKey, Vec<u8>>,
    folded: BTreeSet<(String, String)>,
    total: usize,
}
impl Snapshot {
    pub fn insert(&mut self, name: InventoryKey, content: Vec<u8>) -> Result<(), &'static str> {
        let folded = (
            name.source.to_ascii_lowercase(),
            name.key.to_ascii_lowercase(),
        );
        if self.entries.len() >= 256
            || content.len() > 8 * 1024 * 1024
            || self.total + content.len() > 32 * 1024 * 1024
        {
            return Err("Snapshot exceeds Server limits");
        }
        if !portable(&name.key) || !portable(&name.source) || name.source.contains('/') {
            return Err("Unsafe inventory name");
        }
        if self.folded.iter().any(|(source, key)| {
            source == &folded.0
                && (key == &folded.1 || ancestor(key, &folded.1) || ancestor(&folded.1, key))
        }) {
            return Err("Duplicate or overlapping inventory keys");
        }
        self.total += content.len();
        self.folded.insert(folded);
        self.entries.insert(name, content);
        Ok(())
    }
    pub fn inventory(&self) -> Vec<Entry> {
        self.entries
            .iter()
            .map(|(key, bytes)| Entry {
                name: key.clone(),
                size: bytes.len() as u64,
                sha256: format!("{:x}", Sha256::digest(bytes)),
            })
            .collect()
    }
    pub fn content(&self, key: &InventoryKey) -> Option<&[u8]> {
        self.entries.get(key).map(Vec::as_slice)
    }
    /// Only a complete capture and a known base can establish deletions.
    pub fn deleted_from(&self, base: &[Entry]) -> Vec<InventoryKey> {
        base.iter()
            .filter(|e| !self.entries.contains_key(&e.name))
            .map(|e| e.name.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }
}

fn ancestor(parent: &str, path: &str) -> bool {
    path.strip_prefix(parent)
        .is_some_and(|tail| tail.starts_with('/'))
}

pub fn portable(key: &str) -> bool {
    crate::launch::path_valid(key)
        && key.is_ascii()
        && key.len() <= 1024
        && key.split('/').count() <= 32
        && key.split('/').all(|p| {
            let stem = p
                .split('.')
                .next()
                .unwrap_or_default()
                .trim_end()
                .to_ascii_uppercase();
            p.len() <= 128
                && !p.ends_with(['.', ' '])
                && !p.contains([':', '*', '?', '"', '<', '>', '|'])
                && !matches!(
                    stem.as_str(),
                    "CON" | "AUX" | "NUL" | "PRN" | "CONIN$" | "CONOUT$"
                )
                && !(stem.len() == 4
                    && (stem.starts_with("COM") || stem.starts_with("LPT"))
                    && stem.as_bytes()[3].is_ascii_digit())
        })
}

/// Match the bounded ASCII basename grammar without recursive wildcard backtracking.
fn basename(pattern: &str, name: &str) -> bool {
    if pattern.is_empty() || pattern.len() > 128 || !name.is_ascii() || name.len() > 128 {
        return false;
    }
    let mut matched = vec![false; name.len() + 1];
    matched[0] = true;
    let mut rest = pattern.as_bytes();
    while let Some(&token) = rest.first() {
        let digits = rest.starts_with(b"{digits}");
        let mut next = vec![false; matched.len()];
        for i in 0..matched.len() {
            next[i] = match token {
                b'*' => matched[i] || i > 0 && next[i - 1],
                b'?' => i > 0 && matched[i - 1],
                _ if digits => {
                    i > 0
                        && name.as_bytes()[i - 1].is_ascii_digit()
                        && (matched[i - 1] || next[i - 1])
                }
                byte => i > 0 && matched[i - 1] && name.as_bytes()[i - 1] == byte,
            };
        }
        matched = next;
        rest = &rest[if digits { 8 } else { 1 }..];
    }
    matched[name.len()]
}
pub fn directory_selects(
    relative: &str,
    depth: u8,
    include: &[String],
    exclude: &[String],
) -> bool {
    if depth > 8
        || include.is_empty()
        || include.len() + exclude.len() > 32
        || !portable(relative)
        || relative.matches('/').count() > usize::from(depth)
    {
        return false;
    }
    let file = relative.rsplit('/').next().unwrap_or_default();
    include.iter().any(|pattern| basename(pattern, file))
        && !exclude.iter().any(|pattern| basename(pattern, file))
}

#[derive(Debug, PartialEq, Eq)]
pub enum Comparison {
    Equal,
    UploadLocal,
    ApplyCloud,
    Conflict,
}
pub fn compare(base: &[Entry], local: &[Entry], cloud: &[Entry]) -> Comparison {
    if local == cloud {
        Comparison::Equal
    } else if local == base {
        Comparison::ApplyCloud
    } else if cloud == base {
        Comparison::UploadLocal
    } else {
        Comparison::Conflict
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn key(name: &str) -> InventoryKey {
        InventoryKey {
            source: "slots".into(),
            key: name.into(),
        }
    }
    #[test]
    fn gold_and_ut_selections() {
        let mask = ["Save{digits}.usa".to_owned()];
        let exclude = ["Save.tmp".to_owned()];
        for s in ["Save0.usa", "Save000123.usa"] {
            assert!(directory_selects(s, 0, &mask, &exclude));
        }
        for s in [
            "Save.usa",
            "Save.tmp",
            "nested/Save1.usa",
            "../Save0.usa",
            "save1.usa",
            "Save1.USA",
        ] {
            assert!(!directory_selects(s, 0, &mask, &exclude));
        }
        assert!(directory_selects(
            "SP_Team.uvx",
            0,
            &["SP_*.uvx".into()],
            &[]
        ));
        assert!(!directory_selects(
            "SP_Test.uvx",
            0,
            &["SP_*.uvx".into()],
            &["*Test*".into()]
        ));
    }
    #[test]
    fn inventory_is_canonical_and_separate_changes_conflict() {
        let mut local = Snapshot::default();
        local.insert(key("z"), vec![1]).unwrap();
        local.insert(key("a"), vec![2]).unwrap();
        assert!(local.insert(key("A"), vec![]).is_err());
        assert!(local.insert(key("a/b"), vec![]).is_err());
        assert!(local.insert(key("nul.txt"), vec![]).is_err());
        let snapshot = local.inventory();
        assert_eq!(snapshot[0].name, key("a"));
        assert_eq!(
            compare(&[], &snapshot, &snapshot[..1]),
            Comparison::Conflict
        );
        assert_eq!(compare(&snapshot, &snapshot, &[]), Comparison::ApplyCloud);
        assert_eq!(compare(&[], &snapshot, &[]), Comparison::UploadLocal);
        assert_eq!(compare(&[], &snapshot, &snapshot), Comparison::Equal);
        assert_eq!(
            Snapshot::default().deleted_from(&snapshot),
            vec![key("a"), key("z")]
        );
    }
}
