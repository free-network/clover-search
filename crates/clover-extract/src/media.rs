//! What kind of file a contract's state is (DESIGN §6 "Media"): MIME type by magic bytes
//! (`infer`), and for images their size and a BlurHash, so the UI can draw a blurred
//! preview without fetching the image.

use clover_index::Media;
use serde::{Deserialize, Serialize};

use crate::{Doc, DocKind};

/// A contract state that is a media file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaInfo {
    pub mime: String,
    /// 0 when unknown (an image format we can't decode, or not an image).
    pub width: u32,
    pub height: u32,
    /// Empty when unknown.
    pub blurhash: String,
    /// The file inside the contract's web container, when the state is not the file.
    pub file: Option<String>,
}

/// BlurHash components: enough for a recognizable blur, ~30 characters.
#[cfg(feature = "media")]
const COMPONENTS: (u32, u32) = (4, 3);
/// Images are scaled to fit this before hashing (BlurHash needs no more).
#[cfg(feature = "media")]
const HASH_SIZE: u32 = 32;

/// The media file `state` is, if any (images, video, audio, PDF). Image size and
/// BlurHash need the `media` feature (the crawler); without it they stay unknown.
pub fn sniff(state: &[u8]) -> Option<MediaInfo> {
    let mime = infer::get(state)?.mime_type();
    let media = Media::of_mime(mime)?;
    #[cfg_attr(not(feature = "media"), allow(unused_mut))]
    let mut info = MediaInfo {
        mime: mime.to_owned(),
        width: 0,
        height: 0,
        blurhash: String::new(),
        file: None,
    };
    #[cfg(not(feature = "media"))]
    let _ = media;
    #[cfg(feature = "media")]
    if media == Media::Image {
        match image::load_from_memory(state) {
            Ok(img) => {
                info.width = img.width();
                info.height = img.height();
                let small = img.thumbnail(HASH_SIZE, HASH_SIZE).to_rgba8();
                match blurhash::encode(
                    COMPONENTS.0,
                    COMPONENTS.1,
                    small.width(),
                    small.height(),
                    small.as_raw(),
                ) {
                    Ok(h) => info.blurhash = h,
                    Err(e) => tracing::debug!(mime, "no BlurHash: {e}"),
                }
            }
            // Formats without a decoder here (SVG, AVIF, …) keep their type, no preview.
            Err(e) => tracing::debug!(mime, "image not decoded: {e}"),
        }
    }
    Some(info)
}

/// The image a media contract's state holds and its MIME type: the state itself, or the
/// file a web container's metadata names (Pixie images).
pub fn image(state: &[u8]) -> Option<(Vec<u8>, String)> {
    let is_image = |b: &[u8]| {
        let mime = infer::get(b)?.mime_type();
        (Media::of_mime(mime) == Some(Media::Image)).then(|| mime.to_owned())
    };
    if let Some(mime) = is_image(state) {
        return Some((state.to_vec(), mime));
    }
    let meta: serde_json::Value = serde_json::from_slice(crate::website::web_meta(state)?).ok()?;
    let bytes = crate::website::read_file(state, meta.get("file")?.as_str()?).ok()??;
    let mime = is_image(&bytes)?;
    Some((bytes, mime))
}

/// The doc of a contract that is nothing but a media file: findable by `type:image` etc.,
/// titled by its format and size, previewed from itself.
pub fn doc(id: &str, info: &MediaInfo, link: String) -> Doc {
    let format = info
        .mime
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    let class = Media::of_mime(&info.mime).map_or("file", Media::name);
    let title = if info.width > 0 {
        format!("{format} {class}, {}×{}", info.width, info.height)
    } else {
        format!("{format} {class}")
    };
    Doc {
        item_key: "media".into(),
        kind: DocKind::Page,
        title,
        text: String::new(),
        link,
        author: None,
        ts: None,
        noindex: false,
        nsfw: false,
        preview: Some(id.to_owned()),
        media: None,
        reply_to: None,
        repost_of: None,
        attachments: Vec::new(),
    }
}

#[cfg(any(test, feature = "test-util"))]
#[cfg_attr(not(test), allow(dead_code, unused_imports))]
pub mod tests {
    use super::*;

    pub fn png(w: u32, h: u32) -> Vec<u8> {
        let img = image::RgbaImage::from_fn(w, h, |x, y| {
            image::Rgba([(x * 255 / w) as u8, (y * 255 / h) as u8, 128, 255])
        });
        let mut out = std::io::Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    #[test]
    fn sniffs_images_and_others() {
        let info = sniff(&png(40, 20)).unwrap();
        assert_eq!(
            (info.mime.as_str(), info.width, info.height),
            ("image/png", 40, 20)
        );
        assert!(info.blurhash.len() > 10, "{}", info.blurhash);
        let pdf = sniff(b"%PDF-1.7\n...").unwrap();
        assert_eq!((pdf.mime.as_str(), pdf.width), ("application/pdf", 0));
        assert!(sniff(b"{\"posts\": []}").is_none());
        assert!(sniff(b"PK\x03\x04zip").is_none(), "archives are not media");
        let d = doc("ID", &info, "freenet:ID".into());
        assert_eq!(d.title, "PNG image, 40×20");
        assert_eq!(d.preview.as_deref(), Some("ID"));
    }
}
