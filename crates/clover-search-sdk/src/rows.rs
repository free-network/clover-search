//! A merged hit as the SDK hands it to JavaScript: plain JSON, no markup. The
//! snippet comes as runs (`{text, match}`) for the page to mark up safely.

use clover_engine::link::{self, Target};
use clover_engine::multi::MergedHit;
use clover_index::{SNIPPET_CHARS, highlight, snippet_window};
use serde_json::{Value, json};

/// `{title, link, href, external, kind, ts, author, snippet: [{text, match}], contract, contractKind}`.
/// `link` is the doc's own (`freenet:…` or a web URL); `href` is where it opens:
/// a path on the visitor's node, or the web URL (`external`). `contract` is the
/// contract the doc lives in (a social post's feed, not the app site its link
/// opens), `contractKind` the crawler's kind for it; without the index's read
/// reference, `contract` is the link's and `contractKind` null.
pub fn row(hit: &MergedHit, words: &[String]) -> Value {
    let h = &hit.hit;
    let kind = h.ranked.inputs.kind.name();
    let author = h.meta.as_ref().and_then(|m| m.author.clone());
    let title = match h.title().trim() {
        "" => capitalized(kind),
        t => t.to_owned(),
    };
    let runs = match (&h.passage, &h.ranked.display) {
        (Some(p), _) => snippet_window(&highlight(p, words), SNIPPET_CHARS).0,
        (None, Some(d)) => vec![(d.teaser.clone(), false)],
        (None, None) => vec![],
    };
    let link = h.link().unwrap_or_default().to_owned();
    let (href, external) = match link::resolve(&link) {
        Ok(t @ Target::External(_)) => (Some(t.href().to_owned()), true),
        Ok(t) => (Some(t.href().to_owned()), false),
        Err(_) => (None, false),
    };
    let read = h.meta.as_ref().and_then(|m| m.read.as_ref());
    let contract = read.map(|r| r.contract.as_str()).or_else(|| {
        link.strip_prefix("freenet:")
            .and_then(|l| l.split(['/', '?', '#']).next())
            .filter(|id| !id.is_empty())
    });
    json!({
        "title": title,
        "link": link,
        "href": href,
        "external": external,
        "kind": kind,
        "ts": h.meta.as_ref().and_then(|m| m.ts).or(h.ranked.inputs.ts),
        "author": author,
        "snippet": runs.into_iter().map(|(text, m)| json!({"text": text, "match": m})).collect::<Vec<_>>(),
        "contract": contract,
        "contractKind": read.map(|r| r.kind.as_str()),
    })
}

fn capitalized(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capitalizes_kinds() {
        assert_eq!(capitalized("peep"), "Peep");
        assert_eq!(capitalized(""), "");
    }
}
