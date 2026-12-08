//! The trust list: whose indexes the UI searches (DESIGN §6 "Several
//! indexes"). The publisher compiled in (`CLOVER_PUBLISHER_VK`) is always on
//! it, first; the user adds others by verifying key, each with an optional
//! label.
//!
//! The app runs in the node's sandboxed iframe (opaque origin, `localStorage`
//! throws), so the list is kept in the URL hash, the one thing the node's
//! shell carries across reloads and bookmarks: `idx=<vk>[:<label>],…`, the
//! built-in key left out, labels percent-encoded.

use ed25519_dalek::VerifyingKey;

use crate::link;

/// What the built-in publisher is called.
pub const BUILTIN_LABEL: &str = "clover-search";
/// Longest label accepted, in chars.
pub const MAX_LABEL: usize = 40;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Publisher {
    pub vk: [u8; 32],
    pub label: Option<String>,
}

impl Publisher {
    /// The label, or the key shortened to `abcd…wxyz`.
    pub fn name(&self) -> String {
        match &self.label {
            Some(l) => l.clone(),
            None => {
                let k = self.vk_base58();
                format!("{}…{}", &k[..4], &k[k.len() - 4..])
            }
        }
    }

    pub fn vk_base58(&self) -> String {
        bs58::encode(self.vk).into_string()
    }
}

/// A publisher key as typed: base58 of a valid 32-byte ed25519 public key.
pub fn parse_vk(s: &str) -> Result<[u8; 32], String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("enter the publisher's key".into());
    }
    let bytes = bs58::decode(s)
        .into_vec()
        .map_err(|e| format!("not base58: {e}"))?;
    let vk: [u8; 32] = bytes
        .try_into()
        .map_err(|b: Vec<u8>| format!("decodes to {} bytes, not 32", b.len()))?;
    VerifyingKey::from_bytes(&vk).map_err(|_| "not a valid ed25519 public key".to_owned())?;
    Ok(vk)
}

/// A label as typed: trimmed, empty is none.
pub fn parse_label(s: &str) -> Result<Option<String>, String> {
    let s = s.trim();
    if s.is_empty() {
        return Ok(None);
    }
    if s.chars().count() > MAX_LABEL {
        return Err(format!("the label is longer than {MAX_LABEL} characters"));
    }
    if s.chars().any(char::is_control) {
        return Err("the label contains control characters".into());
    }
    Ok(Some(s.to_owned()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustList {
    builtin: Publisher,
    extra: Vec<Publisher>,
}

impl TrustList {
    pub fn new(builtin_vk: [u8; 32]) -> Self {
        let builtin = Publisher {
            vk: builtin_vk,
            label: Some(BUILTIN_LABEL.into()),
        };
        Self {
            builtin,
            extra: vec![],
        }
    }

    /// Every publisher, the built-in one first.
    pub fn all(&self) -> Vec<Publisher> {
        std::iter::once(&self.builtin)
            .chain(&self.extra)
            .cloned()
            .collect()
    }

    pub fn is_builtin(&self, vk: &[u8; 32]) -> bool {
        self.builtin.vk == *vk
    }

    /// Add a publisher from the settings form.
    pub fn add(&mut self, vk: &str, label: &str) -> Result<(), String> {
        let vk = parse_vk(vk)?;
        let label = parse_label(label)?;
        if let Some(p) = self.all().iter().find(|p| p.vk == vk) {
            return Err(format!(
                "this index is already on the list, as “{}”",
                p.name()
            ));
        }
        self.extra.push(Publisher { vk, label });
        Ok(())
    }

    /// Remove a user-added publisher; the built-in one stays.
    pub fn remove(&mut self, vk: &[u8; 32]) {
        self.extra.retain(|p| p.vk != *vk);
    }

    /// The `idx=` value, `None` if only the built-in publisher is listed.
    pub fn hash_value(&self) -> Option<String> {
        if self.extra.is_empty() {
            return None;
        }
        let entries: Vec<String> = self
            .extra
            .iter()
            .map(|p| match &p.label {
                Some(l) => format!("{}:{}", p.vk_base58(), link::encode(l)),
                None => p.vk_base58(),
            })
            .collect();
        Some(entries.join(","))
    }

    /// The list in a URL hash, and a message for every `idx=` entry that was
    /// rejected (shown to the user; the valid entries are still used).
    pub fn from_hash(builtin_vk: [u8; 32], hash: &str) -> (Self, Vec<String>) {
        let mut list = Self::new(builtin_vk);
        let mut problems = vec![];
        let Some(value) = link::hash_param(hash, "idx") else {
            return (list, problems);
        };
        for entry in value.split(',').filter(|e| !e.is_empty()) {
            let (vk, label) = entry.split_once(':').unwrap_or((entry, ""));
            if let Err(e) = list.add(vk, &link::decode(label)) {
                problems.push(format!(
                    "Index {:?} in the address was skipped: {e}",
                    link::decode(entry)
                ));
            }
        }
        (list, problems)
    }
}

#[cfg(test)]
mod tests {
    use ed25519_dalek::SigningKey;

    use super::*;

    fn vk(seed: u8) -> [u8; 32] {
        SigningKey::from_bytes(&[seed; 32])
            .verifying_key()
            .to_bytes()
    }

    fn b58(seed: u8) -> String {
        bs58::encode(vk(seed)).into_string()
    }

    #[test]
    fn keys_are_validated() {
        assert_eq!(parse_vk(&format!("  {} ", b58(1))), Ok(vk(1)));
        assert_eq!(parse_vk(""), Err("enter the publisher's key".into()));
        assert!(parse_vk("0OIl").unwrap_err().starts_with("not base58"));
        assert_eq!(parse_vk("abc"), Err("decodes to 3 bytes, not 32".into()));
        // 32 bytes, but not a point on the curve.
        let bad = (2..=u8::MAX)
            .map(|b| [b; 32])
            .find(|k| VerifyingKey::from_bytes(k).is_err())
            .unwrap();
        let bad = bs58::encode(bad).into_string();
        assert_eq!(parse_vk(&bad), Err("not a valid ed25519 public key".into()));
    }

    #[test]
    fn labels_are_validated() {
        assert_eq!(parse_label("  "), Ok(None));
        assert_eq!(
            parse_label(" Alice's index "),
            Ok(Some("Alice's index".into()))
        );
        assert!(parse_label(&"x".repeat(MAX_LABEL + 1)).is_err());
        assert_eq!(
            parse_label(&"ż".repeat(MAX_LABEL)),
            Ok(Some("ż".repeat(MAX_LABEL)))
        );
        assert!(parse_label("a\nb").is_err());
    }

    #[test]
    fn builtin_is_first_and_stays() {
        let mut t = TrustList::new(vk(1));
        assert_eq!(t.hash_value(), None);
        t.add(&b58(2), "alice").unwrap();
        t.add(&b58(3), "").unwrap();
        assert_eq!(t.all().len(), 3);
        let names: Vec<String> = t.all().iter().map(Publisher::name).collect();
        let short = format!("{}…{}", &b58(3)[..4], &b58(3)[b58(3).len() - 4..]);
        assert_eq!(names, [BUILTIN_LABEL.to_owned(), "alice".into(), short]);

        assert!(t.add(&b58(1), "again").unwrap_err().contains(BUILTIN_LABEL));
        assert!(t.add(&b58(2), "").unwrap_err().contains("alice"));
        t.remove(&vk(1));
        t.remove(&vk(2));
        assert_eq!(t.all().len(), 2);
        assert!(t.is_builtin(&vk(1)));
    }

    #[test]
    fn hash_roundtrip() {
        let mut t = TrustList::new(vk(1));
        t.add(&b58(2), "Bob, the indexer: #1 & co").unwrap();
        t.add(&b58(3), "").unwrap();
        let value = t.hash_value().unwrap();
        assert_eq!(value.matches(',').count(), 1);
        assert!(!value.contains(['&', '#', ' ']));
        let hash = link::state_hash("some query", 2, false, Some(&value));
        let (back, problems) = TrustList::from_hash(vk(1), &hash);
        assert_eq!(back, t);
        assert!(problems.is_empty());

        let (none, problems) = TrustList::from_hash(vk(1), "#q=x");
        assert_eq!(none, TrustList::new(vk(1)));
        assert!(problems.is_empty());
    }

    #[test]
    fn bad_hash_entries_are_reported_not_dropped_silently() {
        let hash = format!("#idx={},nonsense,{}:x,{}:dup,,", b58(2), b58(1), b58(2));
        let (t, problems) = TrustList::from_hash(vk(1), &hash);
        assert_eq!(t.all().len(), 2);
        assert_eq!(problems.len(), 3, "{problems:?}");
        assert!(problems[0].contains("\"nonsense\""), "{problems:?}");
        assert!(problems[1].contains("already on the list"), "{problems:?}");
        assert!(problems[2].contains("already on the list"), "{problems:?}");
    }
}
