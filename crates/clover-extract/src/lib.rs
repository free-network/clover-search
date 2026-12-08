//! Extractors turn one contract's state into docs and discovered contract ids.
//! Each kind lives in its own module and exposes
//! `pub fn extract(state: &[u8], params: &[u8]) -> anyhow::Result<Extracted>`.

pub mod asocial;
pub mod atlas;
pub mod calliope;
pub mod classify;
pub mod craftworks;
pub mod delta;
pub mod feed;
pub mod freebird;
pub mod freenames;
pub mod pixie;
pub mod radica;

use serde::{Deserialize, Serialize};

pub mod generic;
pub mod kinds;
pub mod links;
pub mod media;
pub mod read;
pub mod render;
pub mod rich;
pub mod river;
pub mod unknown;
pub mod website;

/// One searchable item inside a contract (a page, a peep, a profile, a room).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Doc {
    /// Stable key of the item within its contract, e.g. a page path or a post id (hex).
    pub item_key: String,
    pub kind: DocKind,
    pub title: String,
    pub text: String,
    /// Link shown in results, e.g. `freenet:<id>/path`.
    pub link: String,
    pub author: Option<String>,
    /// Unix milliseconds.
    pub ts: Option<u64>,
    /// Opted out of indexing (links are still followed).
    pub noindex: bool,
    /// Flagged not safe for work by its source (`type:nsfw`).
    pub nsfw: bool,
    /// The contract holding a media file to preview with this doc (DESIGN §6 "Media").
    pub preview: Option<String>,
    /// What the doc itself is when no previewed file says it (`type:video` for a
    /// FreenetTube video, whose file is spread over Craftworks piece contracts).
    #[serde(default)]
    pub media: Option<Media>,
    /// The `item_key` of the doc in the same contract this one answers (a comment's post).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    /// The doc this one shares (a repost), as `<contract id>/<item_key>`; its
    /// own words, if any, are the `text`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repost_of: Option<String>,
    /// What the doc shows, in order: media contract ids, `data:` image URIs, and
    /// links (`freenet:<id>/<path>`, `http(s)://…`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<String>,
}

pub use clover_index::{DocKind, Media};

/// A contract instance id (base58) found while extracting.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Discovered {
    pub id: String,
    /// Bare base58 match not backed by a link pattern; verify with a GET before trusting.
    pub candidate: bool,
}

/// A human-readable name for another contract (e.g. a FreeNames record `scobru/freetunes`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Alias {
    pub target: String,
    pub name: String,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct Extracted {
    pub docs: Vec<Doc>,
    pub discovered: Vec<Discovered>,
    pub aliases: Vec<Alias>,
    /// Code-host URLs found in the content (github.com, gitlab.com, codeberg.org), normalized to the repo root.
    pub code_links: Vec<String>,
    /// Contract wasm shipped inside a site archive: lets contracts with this code hash be attributed to the site's app.
    pub app_code: Vec<AppCode>,
    /// FreeNames-style links (`freenet:name[/sub]`, `fn:name[/sub]`) as found; resolved by the crawler.
    pub name_links: Vec<String>,
    /// Delta site prefixes linked to (`<Delta container>/#<prefix>`), as found; the crawler
    /// derives their site ids from the current site contract code hash.
    pub delta_sites: Vec<String>,
    /// Contracts a website's app read while rendered (DESIGN.md §13): app attribution.
    pub app_reads: Vec<String>,
    /// The media file the state is, if any (set for every kind by `Crawler::extract`).
    pub media: Option<crate::media::MediaInfo>,
    /// Display names the content gives authors, by their [`Doc::author`] key (DESIGN §6
    /// "Author names"): e.g. a persona's own profile. None for opted-out authors.
    pub names: Vec<AuthorName>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AuthorName {
    /// The author's key, as in [`Doc::author`].
    pub author: String,
    pub name: String,
}

impl AuthorName {
    /// `author`'s name, if it has a non-empty one.
    pub fn of(author: &str, name: &str) -> Option<Self> {
        let name = name.trim();
        (!name.is_empty()).then(|| AuthorName {
            author: author.to_owned(),
            name: name.to_owned(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AppCode {
    /// Base58 Freenet code hash (BLAKE3 of the wasm bytes).
    pub code_hash: String,
    /// Path of the wasm file inside the archive.
    pub file: String,
}
