//! Extractor for contracts of unknown type: no docs, byte scan for links only.

use super::{Extracted, links};

pub fn extract(contract_id: &str, state: &[u8]) -> Extracted {
    Extracted {
        docs: Vec::new(),
        discovered: links::scan(contract_id, state),
    }
}
