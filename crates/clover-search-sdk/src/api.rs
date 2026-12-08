//! What `search.js` calls (wasm-bindgen exports). One engine per page, against
//! the built-in index (the publisher compiled in, as the UI's default trust list).

use std::cell::OnceCell;
use std::rc::Rc;

use clover_engine::engine::{Engine, Mode};
use clover_engine::multi;
use clover_engine::trust::TrustList;
use ed25519_dalek::VerifyingKey;
use serde_json::json;
use wasm_bindgen::prelude::*;

use crate::config;
use crate::node::Node;
use crate::rows::row;

thread_local! {
    static ENGINE: OnceCell<Rc<Engine<Rc<Node>>>> = const { OnceCell::new() };
}

fn engine() -> Result<Rc<Engine<Rc<Node>>>, JsValue> {
    ENGINE.with(|e| {
        if let Some(e) = e.get() {
            return Ok(e.clone());
        }
        let vk = VerifyingKey::from_bytes(&config::PUBLISHER_VK)
            .map_err(|e| JsValue::from_str(&format!("bad built-in publisher key: {e}")))?;
        let engine = Rc::new(Engine::new(
            Rc::new(Node::default()),
            vk,
            config::SHARD_CODE_HASH,
            config::CHUNK_CODE_HASH,
        ));
        Ok(e.get_or_init(|| engine).clone())
    })
}

fn to_js(v: serde_json::Value) -> Result<JsValue, JsValue> {
    js_sys::JSON::parse(&v.to_string())
}

/// Searches Freenet for `query` (the UI's syntax: words, `"phrases"`,
/// `type:peep`, …) and returns page `page` (1-based) of the results:
/// `{query, page, pages, total, totalExact, approximate, words, hits: [row]}`
/// (rows: `rows::row`). Rejects with a message when the index can't be read.
#[wasm_bindgen]
pub async fn search(query: String, page: Option<u32>) -> Result<JsValue, JsValue> {
    let engine = engine()?;
    let publishers = TrustList::new(config::PUBLISHER_VK).all();
    let indexes: Vec<_> = publishers.into_iter().map(|p| (p, &*engine)).collect();
    let now = js_sys::Date::now() as u64;
    let page = page.unwrap_or(1).max(1) as usize;
    let s = multi::search_all(&indexes, &query, now, page, Mode::Exact, true, false, |_, _| {}).await;
    if let Some(failed) = s.all_failed() {
        let why: Vec<String> = failed.iter().map(|(_, e)| e.to_string()).collect();
        return Err(JsValue::from_str(&format!("clover-search could not search: {}", why.join("; "))));
    }
    to_js(json!({
        "query": query,
        "page": s.page,
        "pages": s.pages,
        "total": s.total,
        "totalExact": s.total_exact,
        "approximate": s.approximate,
        "words": s.words,
        "hits": s.hits.iter().map(|h| row(h, &s.words)).collect::<Vec<_>>(),
    }))
}

/// Completions of the query's last word, most frequent first.
#[wasm_bindgen]
pub async fn complete(query: String) -> Result<JsValue, JsValue> {
    let engine = engine()?;
    let words = engine.complete(&query).await.map_err(|e| JsValue::from_str(&e.to_string()))?;
    to_js(json!(words))
}
