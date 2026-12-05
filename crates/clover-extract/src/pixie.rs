//! Pixie (<https://github.com/holdmylatte/pixie>, web app `4NMu7hGU…`): image sharing on
//! Freenet. Every image is its own small web app, and so is every album
//! (`AGENTS.md` "Formats", release 1.2.1):
//! - a **public image** (`pixie_image`): `[u64 meta len][meta JSON][u64 len][tar.xz]`,
//!   meta `{"pixie":1,"file":"image.<ext>","mime","width","height","size"[,"caption"]}`,
//!   the archive `index.html` (its viewer) and the image file;
//! - an **encrypted image** (`pixie_sealed`): only its link holds the key: nothing;
//! - an **album** (`pixie_album`): the same layout, its archive `index.html` and
//!   `album.json` `{"pixie_album":1,"title","items":[{"key","file","width","height"}]}`
//!   (public) or `album.sealed` (encrypted: nothing).
//!
//! Every released code hash is read (`release/hashes.txt`, current and previous): images
//! never move to a new key.

use std::sync::LazyLock;

use anyhow::Context;
use serde::Deserialize;

use super::links::LinkSet;
use super::{Discovered, Doc, DocKind, Extracted, website};
use crate::media::{self, MediaInfo};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PixieKind {
    Image,
    Sealed,
    Album,
}

/// `release/hashes.txt` (Pixie 1.2.1, `af56fa4`): current, then previous.
const CODE_HASHES: [(PixieKind, &str); 8] = [
    (
        PixieKind::Image,
        "2731372ba3343572176aac77759f10e531395e5d5c13cde636b3301abb23243e",
    ),
    (
        PixieKind::Image,
        "315390a9568bc96edb37c623f0521b1d8eef1aa265c7379d96940873e1bce126",
    ),
    (
        PixieKind::Image,
        "52ca49828819de3126e0d1bb11554400b7bf0f08948c6c55cb3773140fef4eda",
    ),
    (
        PixieKind::Sealed,
        "070a9ac64b26a93fcfcb0fb8b5c22326bd1c916a9cefba46eb002b033553fa66",
    ),
    (
        PixieKind::Sealed,
        "af1959a7def4342aee8a485624ed3f3411267c9cfa44827c9abafbf428ef10eb",
    ),
    (
        PixieKind::Sealed,
        "f3bea4f82a8a5585c6951504272c8551789bad6f70fa99f2d276740e032552f0",
    ),
    (
        PixieKind::Album,
        "20efce24de7050f26c52be2596ef237659e318ed013d660bf5a6e7d76908e1d4",
    ),
    (
        PixieKind::Album,
        "de2841249e8c88b85c7a729a1cc96cb9df854a1f6a2d9ee22adaee9007444132",
    ),
];

static CODE_B58: LazyLock<Vec<(PixieKind, String)>> = LazyLock::new(|| {
    CODE_HASHES
        .iter()
        .map(|&(k, h)| {
            let bytes = hex::decode(h).expect("code hash constant is hex");
            (k, bs58::encode(bytes).into_string())
        })
        .collect()
});

/// Base58 code hash of every Pixie contract kind we read.
pub fn code_hashes() -> Vec<(PixieKind, String)> {
    CODE_B58.clone()
}

/// The Pixie contract kind with this base58 code hash, if any.
pub fn kind_of(code_hash: &str) -> Option<PixieKind> {
    CODE_B58
        .iter()
        .find(|(_, h)| h == code_hash)
        .map(|(k, _)| *k)
}

#[derive(Deserialize)]
struct ImageMeta {
    file: String,
    mime: String,
    width: u32,
    height: u32,
    #[serde(default)]
    caption: String,
}

#[derive(Deserialize)]
struct Item {
    key: String,
}

#[derive(Deserialize)]
struct Album {
    #[serde(default)]
    title: String,
    #[serde(default)]
    items: Vec<Item>,
}

fn page_link(id: &str) -> String {
    format!("freenet:{id}/")
}

/// A public image → one doc (its caption, else its format and size), previewing itself
/// through the file the node serves, and the image's media info.
pub fn extract_image(id: &str, state: &[u8]) -> anyhow::Result<Extracted> {
    let meta: ImageMeta = serde_json::from_slice(
        website::web_meta(state).context("Pixie image is not a web container")?,
    )
    .context("decoding Pixie image metadata")?;
    let bytes = website::read_file(state, &meta.file)?
        .with_context(|| format!("Pixie image without its file {}", meta.file))?;
    // The decoded image's BlurHash; the metadata's type and size if it does not decode.
    let mut info = media::sniff(&bytes).unwrap_or(MediaInfo {
        mime: meta.mime.clone(),
        width: meta.width,
        height: meta.height,
        blurhash: String::new(),
        file: None,
    });
    info.file = Some(meta.file.clone());
    let mut doc = media::doc(id, &info, page_link(id));
    let caption = meta.caption.trim();
    if !caption.is_empty() {
        doc.title = caption.to_owned();
        doc.text = caption.to_owned();
    }
    let mut links = LinkSet::new(id);
    links.scan(caption.as_bytes());
    Ok(Extracted {
        docs: vec![doc],
        media: Some(info),
        ..links.into_extracted()
    })
}

/// A public album → one doc (its title), previewing its first image, and every image;
/// an encrypted album → nothing.
pub fn extract_album(id: &str, state: &[u8]) -> anyhow::Result<Extracted> {
    let Some(json) = website::read_file(state, "album.json")? else {
        return Ok(Extracted::default());
    };
    let album: Album = serde_json::from_slice(&json).context("decoding Pixie album.json")?;
    let title = Some(album.title.trim())
        .filter(|t| !t.is_empty())
        .unwrap_or("Pixie album")
        .to_owned();
    let mut links = LinkSet::new(id);
    links.scan(album.title.as_bytes());
    let mut out = Extracted {
        docs: vec![Doc {
            item_key: "album".into(),
            kind: DocKind::Page,
            title: title.clone(),
            text: format!("{title} ({} images)", album.items.len()),
            link: page_link(id),
            author: None,
            ts: None,
            noindex: false,
            nsfw: false,
            preview: album.items.first().map(|i| i.key.clone()),
            media: None,
            reply_to: None,
            repost_of: None,
            attachments: Vec::new(),
        }],
        ..links.into_extracted()
    };
    for item in album.items {
        if item.key != id && !out.discovered.iter().any(|d| d.id == item.key) {
            out.discovered.push(Discovered {
                id: item.key,
                candidate: false,
            });
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A web container holding `files`, with metadata `meta`.
    fn container(meta: &[u8], files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut tar = tar::Builder::new(Vec::new());
        for (path, bytes) in files {
            let mut h = tar::Header::new_gnu();
            h.set_size(bytes.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            tar.append_data(&mut h, path, *bytes).unwrap();
        }
        let tar = tar.into_inner().unwrap();
        let mut xz = Vec::new();
        std::io::copy(
            &mut tar.as_slice(),
            &mut xz2::write::XzEncoder::new(&mut xz, 6),
        )
        .unwrap();
        let mut out = (meta.len() as u64).to_be_bytes().to_vec();
        out.extend_from_slice(meta);
        out.extend_from_slice(&(xz.len() as u64).to_be_bytes());
        out.extend_from_slice(&xz);
        out
    }

    #[test]
    fn image_and_album() {
        let png = crate::media::tests::png(30, 10);
        let meta = br#"{"pixie":1,"file":"image.png","mime":"image/png","width":30,"height":10,"size":9,"caption":"Sunset over freenet"}"#;
        let state = container(meta, &[("index.html", b"<p>viewer"), ("image.png", &png)]);
        let ex = extract_image("IMG", &state).unwrap();
        let d = &ex.docs[0];
        assert_eq!(
            (d.title.as_str(), d.link.as_str()),
            ("Sunset over freenet", "freenet:IMG/")
        );
        assert_eq!(d.preview.as_deref(), Some("IMG"));
        let m = ex.media.unwrap();
        assert_eq!((m.width, m.file.as_deref()), (30, Some("image.png")));
        assert!(!m.blurhash.is_empty());
        // The reader loads the image the container names; a raw image is itself.
        assert_eq!(
            crate::media::image(&state),
            Some((png.clone(), "image/png".into()))
        );
        assert_eq!(
            crate::media::image(&png).map(|i| i.1).as_deref(),
            Some("image/png")
        );

        let album = br#"{"pixie_album":1,"title":"Trip","items":[{"key":"9y6dAXDaEwWqQN2K7DrLk2HKLNumkymZXgMGqKoUCBYm","file":"image.png","width":30,"height":10}]}"#;
        let state = container(&[0; 76], &[("index.html", b"x"), ("album.json", album)]);
        let ex = extract_album("ALB", &state).unwrap();
        assert_eq!(ex.docs[0].title, "Trip");
        assert_eq!(
            ex.docs[0].preview.as_deref(),
            Some("9y6dAXDaEwWqQN2K7DrLk2HKLNumkymZXgMGqKoUCBYm")
        );
        assert_eq!(ex.discovered.len(), 1);
        let sealed = container(
            &[0; 76],
            &[("index.html", b"x"), ("album.sealed", b"PXALBMv1")],
        );
        assert!(extract_album("S", &sealed).unwrap().docs.is_empty());
    }
}
