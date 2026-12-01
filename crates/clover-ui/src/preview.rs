//! Media previews on results (DESIGN §6 "Media"): the blurred placeholder drawn from a
//! BlurHash, sized to the image. The image itself is fetched from the node only when the
//! user clicks it (see `app.rs`).

/// The placeholder grid: BlurHash needs no more cells to look right once blurred.
pub const GRID: (u32, u32) = (8, 6);

/// The longest side of a preview box, in CSS pixels.
pub const MAX_SIDE: u32 = 120;

/// The colours of the placeholder's cells, row by row, `None` for a hash that does not
/// decode.
pub fn cells(blurhash: &str) -> Option<Vec<[u8; 3]>> {
    let px = blurhash::decode(blurhash, GRID.0, GRID.1, 1.0).ok()?;
    Some(
        px.as_chunks::<4>()
            .0
            .iter()
            .map(|c| [c[0], c[1], c[2]])
            .collect(),
    )
}

/// The preview box for an image of `width`×`height` (a square when unknown).
pub fn box_size(width: u32, height: u32) -> (u32, u32) {
    if width == 0 || height == 0 {
        return (MAX_SIDE, MAX_SIDE);
    }
    if width >= height {
        (MAX_SIDE, (MAX_SIDE * height / width).max(24))
    } else {
        ((MAX_SIDE * width / height).max(24), MAX_SIDE)
    }
}

/// Whether the UI can show a file of this type as an image.
pub fn is_image(mime: &str) -> bool {
    mime.starts_with("image/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholder() {
        let c = cells("LEHV6nWB2yk8pyo0adR*.7kCMdnj").unwrap();
        assert_eq!(c.len(), (GRID.0 * GRID.1) as usize);
        assert!(cells("nope").is_none());
        assert_eq!(box_size(400, 200), (120, 60));
        assert_eq!(box_size(100, 400), (30, 120));
        assert_eq!(box_size(1000, 1), (120, 24));
        assert_eq!(box_size(0, 0), (120, 120));
        assert!(is_image("image/webp") && !is_image("application/pdf"));
    }
}
