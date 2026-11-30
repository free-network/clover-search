//! Extractor for contracts of unknown type: no docs, byte scan for links only.

use super::{Extracted, links};

pub fn extract(contract_id: &str, state: &[u8]) -> Extracted {
    links::scan(contract_id, state)
}
