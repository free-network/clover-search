//! Craftworks (<https://github.com/craft-ec/craftworks>) video references in websites:
//! FreenetTube (`demo/tube`, site `DkG6Jqkc…`) ships its film as a `video.json` beside its
//! player page, `{"title","about","by","file":{"type":"application/vnd.craftworks.video+json",
//! "duration","width","height",…}}`. The film itself is spread over encrypted, coded
//! `piece` contracts only Craftworks' player reads, so the doc is the reference's text,
//! marked `type:video`, linking to the page that plays it (user decision 2026-12-02).

use serde::Deserialize;

use super::{Doc, DocKind, Media};

const VIDEO_TYPE: &str = "application/vnd.craftworks.video+json";

#[derive(Deserialize)]
struct Reference {
    title: String,
    #[serde(default)]
    about: String,
    #[serde(default)]
    by: Option<String>,
    file: File,
}

#[derive(Deserialize)]
struct File {
    #[serde(rename = "type")]
    mime: String,
    #[serde(default)]
    duration: Option<f64>,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
}

/// The video doc of archive file `path` of site `contract_id`, if it is a Craftworks video
/// reference. Links to the `index.html` beside it.
pub fn video_doc(contract_id: &str, path: &str, bytes: &[u8]) -> Option<Doc> {
    let r: Reference = serde_json::from_slice(bytes).ok()?;
    if r.file.mime != VIDEO_TYPE || r.title.trim().is_empty() {
        return None;
    }
    let dir = path.rsplit_once('/').map_or("", |(d, _)| d);
    let mut facts = Vec::new();
    if let Some(s) = r.file.duration.filter(|d| *d > 0.0) {
        let s = s.round() as u64;
        facts.push(format!("{}:{:02}", s / 60, s % 60));
    }
    if let (Some(w), Some(h)) = (r.file.width, r.file.height) {
        facts.push(format!("{w}×{h}"));
    }
    let text = super::website::normalize(&format!("{} {}", r.about, facts.join(" · ")));
    Some(Doc {
        item_key: path.to_owned(),
        kind: DocKind::Page,
        title: r.title.trim().to_owned(),
        text,
        link: if dir.is_empty() {
            format!("freenet:{contract_id}/")
        } else {
            format!("freenet:{contract_id}/{dir}/")
        },
        author: r.by.filter(|b| !b.trim().is_empty()),
        ts: None,
        noindex: false,
        nsfw: false,
        preview: None,
        media: Some(Media::Video),
        reply_to: None,
        repost_of: None,
        attachments: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// FreenetTube's `demo/tube/video.json` (craftworks `1ca6240`).
    const TUBE: &str = r#"{
 "title": "Big Buck Bunny (4K, full length)",
 "about": "Blender Foundation open movie (CC BY 3.0, peach.blender.org).",
 "by": "Wren#BZ6QnL",
 "file": {"id": "b1", "size": 44713, "name": "bbb4k.mp4.video.json",
  "type": "application/vnd.craftworks.video+json", "duration": 634.6, "width": 3840, "height": 2160}
}"#;

    #[test]
    fn freenettube_video() {
        let d = video_doc("SITE", "video.json", TUBE.as_bytes()).unwrap();
        assert_eq!(d.title, "Big Buck Bunny (4K, full length)");
        assert_eq!(d.link, "freenet:SITE/");
        assert_eq!(d.author.as_deref(), Some("Wren#BZ6QnL"));
        assert_eq!(d.media, Some(Media::Video));
        assert!(d.text.contains("Blender Foundation"), "{}", d.text);
        assert!(
            d.text.contains("10:35") && d.text.contains("3840×2160"),
            "{}",
            d.text
        );
        let nested = video_doc("SITE", "tube/video.json", TUBE.as_bytes()).unwrap();
        assert_eq!(nested.link, "freenet:SITE/tube/");
    }

    #[test]
    fn other_json_is_not_a_video() {
        assert!(video_doc("S", "package.json", br#"{"name":"x"}"#).is_none());
        let other = TUBE.replace("vnd.craftworks.video+json", "json");
        assert!(video_doc("S", "video.json", other.as_bytes()).is_none());
    }
}
