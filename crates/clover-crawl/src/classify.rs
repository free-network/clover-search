//! Picks the extractor for a contract: known code hashes first, then state layout.

use anyhow::{Result, bail};

use crate::extract::{Extracted, unknown, website};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Website,
    Unknown,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Website => "website",
            Kind::Unknown => "unknown",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "website" => Kind::Website,
            "unknown" => Kind::Unknown,
            other => bail!("unknown contract kind {other:?}"),
        })
    }

    pub fn extract(self, contract_id: &str, state: &[u8]) -> Result<Extracted> {
        match self {
            Kind::Website => website::extract(contract_id, state),
            Kind::Unknown => Ok(unknown::extract(contract_id, state)),
        }
    }
}

/// Contract types recognised by the base58 hash of their wasm (River, Freebird, ...).
const KNOWN_CODE_HASHES: &[(&str, Kind)] = &[];

pub fn classify(code_hash: &str, state: &[u8]) -> Kind {
    if let Some((_, kind)) = KNOWN_CODE_HASHES.iter().find(|(h, _)| *h == code_hash) {
        return *kind;
    }
    if website::is_webapp(state) {
        Kind::Website
    } else {
        Kind::Unknown
    }
}
