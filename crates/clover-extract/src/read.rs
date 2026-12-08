//! The UI's reader (DESIGN §6 "Reader"): a doc's text, extracted live from its
//! contract with the crawler's own extractors.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::calliope::{self, CalliopeKind};
use crate::kinds::*;
use crate::{
    Doc, asocial, delta, feed, freebird, freenames, generic, pixie, radica, river, website,
};

/// Every doc in contract `id` (base58 `code_hash`, `params`) of kind `kind` (a
/// [`crate::kinds`] name): its extractor's docs, or for kinds without one (unknown
/// contracts and the rest) the generic JSON / CBOR / text pull. Media files give none.
pub fn read(
    kind: &str,
    id: &str,
    code_hash: &str,
    state: &[u8],
    params: &[u8],
) -> Result<Vec<Doc>> {
    read_with_progress(kind, id, code_hash, state, params, &mut |_| {})
}

/// What the reader shows for one item.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reading {
    /// Every doc in the contract.
    pub docs: Vec<Doc>,
    /// The item's page HTML, for a website page.
    pub page: Option<String>,
}

/// [`read`] for item `item`, with its page's HTML ([`page_html`], for that page only:
/// every lookup decodes the archive again). `progress` hears the share done (0..=1).
pub fn read_item(
    kind: &str,
    id: &str,
    code_hash: &str,
    state: &[u8],
    params: &[u8],
    item: &str,
    progress: &mut dyn FnMut(f32),
) -> Result<Reading> {
    let is_page = is_page(kind, item);
    // A page's HTML is a second pass over the archive: the first gets 80 %.
    let share = if is_page { 0.8 } else { 1.0 };
    let docs = read_with_progress(kind, id, code_hash, state, params, &mut |p| {
        progress(p * share)
    })?;
    let page = if is_page && docs.iter().any(|d| d.item_key == item) {
        page_html(kind, state, item)
    } else {
        None
    };
    progress(1.0);
    Ok(Reading { docs, page })
}

/// [`read`], telling `progress` the share done (only web archives report on the way).
pub fn read_with_progress(
    kind: &str,
    id: &str,
    code_hash: &str,
    state: &[u8],
    params: &[u8],
    progress: &mut dyn FnMut(f32),
) -> Result<Vec<Doc>> {
    let need = || {
        Some(params)
            .filter(|p| !p.is_empty())
            .context("the node returned no contract parameters")
    };
    let ex = match kind {
        WEBSITE => website::extract_with_progress(id, state, None, progress)?,
        FREENAMES_REGISTRY => freenames::extract_registry(state)?.0,
        FREEBIRD_DIRECTORY => freebird::extract_directory(state)?.0,
        FREEBIRD_INBOX => freebird::extract_inbox(state)?.0,
        FREEBIRD_FEED => {
            freebird::extract_feed(id, &freebird::author_from_params(need()?)?, state)?.0
        }
        RADICA_FEED => radica::extract_feed(id, state)?,
        RADICA_LOG => radica::extract_log(id, state)?,
        CALLIOPE_BOARD | CALLIOPE_THREAD => {
            let k = if kind == CALLIOPE_BOARD {
                CalliopeKind::Board
            } else {
                CalliopeKind::Thread
            };
            let slug = calliope::require_slug(k, id, Some(need()?))?;
            match k {
                CalliopeKind::Board => calliope::extract_board(id, &slug, state)?,
                _ => calliope::extract_thread(id, &slug, state)?,
            }
        }
        PIXIE_IMAGE => pixie::extract_image(id, state)?,
        PIXIE_ALBUM => pixie::extract_album(id, state)?,
        ASOCIAL_STORE => asocial::extract(id, state, Some(need()?))?,
        RIVER_ROOM => river::extract_room(&river::owner_from_params(need()?)?, id, state)?,
        DELTA_SITE => delta::extract_site(id, code_hash, state)?,
        FEED => feed::extract(id, state)?,
        RADICA_MEDIA | CALLIOPE_BLOB | PIXIE_SEALED => return Ok(vec![]),
        _ => generic::extract(id, id, "", state),
    };
    Ok(ex.docs)
}

fn is_page(kind: &str, item: &str) -> bool {
    let l = item.to_ascii_lowercase();
    kind == WEBSITE && (l.ends_with(".html") || l.ends_with(".htm"))
}

/// The HTML of website page `item`, for the reader's page view; `None` for other kinds
/// and files.
pub fn page_html(kind: &str, state: &[u8], item: &str) -> Option<String> {
    if !is_page(kind, item) {
        return None;
    }
    let bytes = website::read_file(state, item).ok().flatten()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// The thread item `item` is in, as `(doc, depth)`: the doc it ultimately answers
/// (following [`Doc::reply_to`] within the contract: a comment's post), then every reply
/// under the doc it answers, depth first, in the contract's order. An item that answers
/// nothing is the thread's root. Empty when the contract no longer holds it.
pub fn thread<'a>(docs: &'a [Doc], item: &str) -> Vec<(&'a Doc, usize)> {
    let find = |key: &str| docs.iter().find(|d| d.item_key == key);
    let Some(mut root) = find(item) else {
        return vec![];
    };
    // Bounded: a reply_to loop cannot hang the reader.
    for _ in 0..docs.len() {
        match root.reply_to.as_deref().and_then(find) {
            Some(parent) if parent.item_key != root.item_key => root = parent,
            _ => break,
        }
    }
    let mut out = vec![(root, 0)];
    let mut stack = vec![(root.item_key.as_str(), 0)];
    let mut seen = std::collections::HashSet::from([root.item_key.as_str()]);
    while let Some((key, depth)) = stack.pop() {
        let at = out
            .iter()
            .position(|(d, _)| d.item_key == key)
            .expect("pushed with its doc");
        let children: Vec<&Doc> = docs
            .iter()
            .filter(|d| d.reply_to.as_deref() == Some(key) && seen.insert(d.item_key.as_str()))
            .collect();
        // Insert right after the parent's subtree so far: the parent, then its replies.
        for (i, c) in children.iter().enumerate() {
            out.insert(at + 1 + i, (*c, depth + 1));
        }
        for c in children.iter().rev() {
            stack.push((c.item_key.as_str(), depth + 1));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DocKind;

    fn doc(item: &str) -> Doc {
        Doc {
            item_key: item.into(),
            kind: DocKind::Page,
            title: String::new(),
            text: item.into(),
            link: String::new(),
            author: None,
            ts: None,
            noindex: false,
            nsfw: false,
            preview: None,
            media: None,
            reply_to: None,
            repost_of: None,
            attachments: Vec::new(),
        }
    }

    #[test]
    fn threads_follow_reply_to() {
        let reply = |item: &str, to: &str| Doc {
            reply_to: Some(to.into()),
            ..doc(item)
        };
        let docs: Vec<Doc> = vec![
            doc("profile"),
            doc("post/1"),
            reply("comment/1/a", "post/1"),
            doc("post/2"),
            reply("comment/2/b", "post/2"),
            reply("comment/1/c", "post/1"),
            reply("comment/1/d", "comment/1/a"),
            reply("comment/1/e", "comment/1/d"),
            // Answers a comment the post no longer has: not in the thread.
            reply("comment/1/f", "comment/1/gone"),
        ];
        let keys = |item| {
            thread(&docs, item)
                .iter()
                .map(|(d, depth)| format!("{}@{depth}", d.item_key))
                .collect::<Vec<_>>()
        };
        let one = [
            "post/1@0",
            "comment/1/a@1",
            "comment/1/d@2",
            "comment/1/e@3",
            "comment/1/c@1",
        ];
        assert_eq!(keys("post/1"), one);
        assert_eq!(keys("comment/1/e"), one, "a comment shows its whole thread");
        assert_eq!(keys("profile"), ["profile@0"]);
        assert_eq!(keys("comment/1/f"), ["comment/1/f@0"]);
        assert!(keys("post/9").is_empty());
        // A loop ends.
        let looped = vec![reply("x", "y"), reply("y", "x")];
        assert_eq!(thread(&looped, "x").len(), 2);
    }

    #[test]
    fn unknown_contracts_get_the_generic_pull() {
        let state = br#"{"notes":[{"title":"Garden","body":"Plant tulips in autumn please"}]}"#;
        let docs = read(UNKNOWN, "ID", "", state, b"").unwrap();
        assert!(docs.iter().any(|d| d.text.contains("tulips")), "{docs:?}");
        assert!(
            read(RADICA_MEDIA, "ID", "", b"\x89PNG", b"")
                .unwrap()
                .is_empty()
        );
        assert!(
            read(RIVER_ROOM, "ID", "", b"", b"").is_err(),
            "needs parameters"
        );
    }

    /// Reads contracts of several kinds through the local node, as the UI does.
    #[cfg(test)]
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs a local Freenet node"]
    async fn live_reader() {
        use clover_crawl::node::{DEFAULT_URL, Node};
        let node = Node::new(DEFAULT_URL, 2, std::time::Duration::from_secs(90));
        let scobru = "464b576da4cc5bcf31febd41a863ac251d04024c19f1786b24ca6620a0cce53b";
        let radica = crate::radica::feed_id(scobru).unwrap();
        let cases = [
            (
                RADICA_FEED,
                radica.as_str(),
                "post/post_1795534632682_jaczs6",
            ),
            (
                RIVER_ROOM,
                "12Ee3PZYwhwJPNdsayaJ5wGZBcXgmL5NLrX4qyQcSJzc",
                "room",
            ),
            (
                FREEBIRD_FEED,
                "2FktEfxJCLqpxpgsJtit9odXioQqiKDvdq8zHDvhRTp1",
                "",
            ),
            (
                WEBSITE,
                "122f6AR7PyF8d8mhczuNQM4xrLtBf5t8g2iB7PEVT7KC",
                "index.html",
            ),
            (
                APP_OWNED,
                "29VgmXdgZwLBmi9FM8cRjje74vTyL3Y112oyWWmEiaY5",
                "",
            ),
            (UNKNOWN, "124dwqZZ2y5DdaA5cfP2xFAY5HpXzPnWa7zuN1dJJeGk", ""),
        ];
        for (kind, id, item) in cases {
            let Some(f) = node.get(id, true).await.unwrap() else {
                println!("{kind} {id}: not found");
                continue;
            };
            let code = f.code.unwrap();
            match read(kind, id, &code.hash, &f.state, &code.params) {
                Ok(docs) => {
                    let sel: Vec<&Doc> = thread(&docs, item).into_iter().map(|(d, _)| d).collect();
                    println!(
                        "{kind} {id}: {} docs, {} for {item:?}",
                        docs.len(),
                        sel.len()
                    );
                    for d in sel.iter().copied().chain(docs.iter().take(1)).take(3) {
                        let t: String = d.text.chars().take(90).collect();
                        println!("  [{}] {:?} {t:?}", d.item_key, d.title);
                    }
                }
                Err(e) => println!("{kind} {id}: error {e:#}"),
            }
        }
    }
}
