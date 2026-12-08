//! clover-search's query path, as the browser runs it (DESIGN §6, §12): the
//! signed manifest and content-addressed chunks fetched through any contract
//! transport ([`engine::Fetch`]), verified, ranked and merged across the trusted
//! indexes. Used by the search UI (`clover-ui`) and the embeddable search SDK
//! (`clover-search-sdk`, served as `/search.js`).

pub mod engine;
pub mod link;
pub mod multi;
pub mod progress;
pub mod shard;
pub mod trust;
