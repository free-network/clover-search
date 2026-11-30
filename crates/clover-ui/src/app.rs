//! The page: search box with autocomplete, results, footer (DESIGN §6 "Look").

use std::rc::Rc;

use clover_index::{DocKind, Manifest, query_prefix, tokenize_query};
use dioxus::prelude::*;
use ed25519_dalek::VerifyingKey;
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::Closure;
use wasm_bindgen::JsValue;

use crate::config::{PUBLISHER_VK, SHARD_CODE_HASH};
use crate::engine::{Engine, Hit, Outcome, SearchError, Stage};
use crate::link::{self, Target};
use crate::node::Node;
use crate::suggest::{
    DEBOUNCE_MS, KeyOutcome, LISTBOX_ID, Nav, Suggestions, complete_last_word, option_id,
    split_completion,
};

const CSS: &str = include_str!("../assets/main.css");

/// The clover as a favicon (the logo's leaves, without the stem).
const FAVICON: &str = "data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 100 100'%3E%3Cg fill='%23c8323e'%3E%3Cpath id='l' d='M50 50C34 40 26 26 32 17C37 10 47 11 50 20C53 11 63 10 68 17C74 26 66 40 50 50Z'/%3E%3Cuse href='%23l' transform='rotate(90 50 50)'/%3E%3Cuse href='%23l' transform='rotate(180 50 50)'/%3E%3Cuse href='%23l' transform='rotate(270 50 50)'/%3E%3C/g%3E%3C/svg%3E";

/// One heart-shaped leaf, tip at the centre (50, 50), pointing up.
const LEAF: &str = "M50 50C34 40 26 26 32 17C37 10 47 11 50 20C53 11 63 10 68 17C74 26 66 40 50 50Z";

type SharedEngine = Rc<Engine<Rc<Node>>>;

#[component]
pub fn App() -> Element {
    let engine: SharedEngine = use_hook(|| {
        let vk = VerifyingKey::from_bytes(&PUBLISHER_VK)
            .expect("CLOVER_PUBLISHER_VK is not a valid ed25519 public key");
        Rc::new(Engine::new(Rc::new(Node::default()), vk, SHARD_CODE_HASH))
    });

    let initial = use_hook(|| current_hash().and_then(|h| link::hash_query(&h)).unwrap_or_default());
    let mut draft = use_signal(|| initial.clone());
    let mut query = use_signal(|| initial.clone());
    let mut progress = use_signal(|| None::<Stage>);
    let mut manifest = use_signal(|| None::<Manifest>);
    let mut suggestions = use_signal(Suggestions::default);
    let mut suggest_error = use_signal(|| None::<SearchError>);
    // Bumped on every keystroke and search: a completion fetch started for an
    // older value is dropped.
    let mut typed = use_signal(|| 0u64);

    // The query lives in the URL hash: from the node's shell on load and on
    // back/forward (postMessage), or from our own hash outside a shell.
    use_hook(move || {
        listen_for_hash(move |hash| {
            let q = link::hash_query(&hash).unwrap_or_default();
            if *query.peek() != q {
                draft.set(q.clone());
                query.set(q);
                suggestions.write().close();
            }
        })
    });

    let search_engine = engine.clone();
    let mut results = use_resource(move || {
        let engine = search_engine.clone();
        let q = query();
        async move {
            if q.trim().is_empty() {
                return None;
            }
            progress.set(None);
            let now = js_sys::Date::now() as u64;
            let outcome = engine.search(&q, now, |s| progress.set(Some(s))).await;
            if let Some(m) = engine.manifest() {
                manifest.set(Some(m));
            }
            Some(outcome)
        }
    });

    // A trailing space is kept: it marks the last word as finished, so it is
    // not also matched as a prefix.
    let mut run = move |q: String| {
        let q = q.trim_start().to_owned();
        typed += 1;
        suggestions.write().close();
        set_hash(&link::query_hash(&q));
        if *query.peek() == q {
            // Searching the same words again retries a failed search.
            results.restart();
        } else {
            query.set(q);
        }
    };
    let submit = move |e: FormEvent| {
        e.prevent_default();
        run(draft.peek().clone());
    };
    let mut choose = move |completion: String| {
        let q = complete_last_word(&draft.peek(), &completion);
        draft.set(q.clone());
        run(q);
    };

    let complete_engine = engine.clone();
    let on_input = move |e: FormEvent| {
        let value = e.value();
        draft.set(value.clone());
        typed += 1;
        let n = *typed.peek();
        let engine = complete_engine.clone();
        spawn(async move {
            sleep(DEBOUNCE_MS).await;
            if *typed.peek() != n {
                return;
            }
            let Some(prefix) = query_prefix(&value) else {
                suggestions.set(Suggestions::default());
                suggest_error.set(None);
                return;
            };
            let result = engine.complete(&value).await;
            if *typed.peek() != n {
                return;
            }
            match result {
                Ok(items) => {
                    suggestions.set(Suggestions::show(prefix, items));
                    suggest_error.set(None);
                }
                Err(e) => {
                    suggestions.set(Suggestions::default());
                    suggest_error.set(Some(e));
                }
            }
            if manifest.peek().is_none() {
                manifest.set(engine.manifest());
            }
        });
    };
    let on_key = move |e: KeyboardEvent| {
        let nav = match e.key() {
            Key::ArrowDown => Nav::Down,
            Key::ArrowUp => Nav::Up,
            Key::Enter => Nav::Enter,
            Key::Escape => Nav::Escape,
            _ => return,
        };
        let outcome = suggestions.write().key(nav);
        match outcome {
            KeyOutcome::Ignored => {}
            KeyOutcome::Handled => e.prevent_default(),
            KeyOutcome::Choose(c) => {
                e.prevent_default();
                choose(c);
            }
        }
    };

    let home = query().trim().is_empty();
    let q = query();

    rsx! {
        document::Title { if home { "clover-search — search Freenet" } else { "{q} — clover-search" } }
        document::Link { rel: "icon", href: FAVICON }
        style { {CSS} }
        div { class: if home { "page home" } else { "page" },
            header { class: "top",
                a {
                    class: "brand",
                    href: "#",
                    aria_label: "clover home",
                    onclick: move |e| {
                        e.prevent_default();
                        set_hash("#");
                        typed += 1;
                        suggestions.write().close();
                        draft.set(String::new());
                        query.set(String::new());
                    },
                    Clover { class: "logo", stem: true }
                    span { "clo" span { class: "accent", "ver" } "-search" }
                }
                if home {
                    p { class: "tagline", "Full-text search for Freenet, answered by your own node." }
                }
                form { class: "search", role: "search", onsubmit: submit,
                    label { r#for: "q", class: "visually-hidden", "Search Freenet" }
                    div { class: "combo",
                        input {
                            id: "q",
                            r#type: "search",
                            name: "q",
                            role: "combobox",
                            aria_autocomplete: "list",
                            aria_controls: LISTBOX_ID,
                            aria_expanded: "{suggestions.read().is_open()}",
                            aria_activedescendant: suggestions.read().active_id(),
                            autofocus: true,
                            autocomplete: "off",
                            spellcheck: false,
                            placeholder: "Search Freenet",
                            value: "{draft}",
                            oninput: on_input,
                            onkeydown: on_key,
                            onblur: move |_| suggestions.write().close(),
                            onmounted: move |e| async move {
                                let _ = e.set_focus(true).await;
                            },
                        }
                        SuggestionList { suggestions: suggestions(), choose }
                        if let Some(err) = suggest_error() {
                            div { class: "suggest-error", role: "status", "Suggestions unavailable. {err}" }
                        }
                    }
                    button { class: "button", r#type: "submit", "Search" }
                }
            }
            main { id: "results",
                if !home {
                    match &*results.read() {
                        None => rsx! { Progress { stage: progress() } },
                        Some(None) => rsx! {},
                        Some(Some(Err(e))) => rsx! {
                            Failure { error: e.clone(), retry: move |_| results.restart() }
                        },
                        Some(Some(Ok(o))) => rsx! { Results { outcome: o.clone(), query: q.clone() } },
                    }
                }
            }
            Footer { manifest: manifest() }
        }
    }
}

#[component]
fn Clover(class: &'static str, stem: bool) -> Element {
    rsx! {
        svg {
            class,
            view_box: "0 0 100 100",
            "aria-hidden": "true",
            "focusable": "false",
            if stem {
                path {
                    d: "M52 54C60 70 66 82 78 94",
                    fill: "none",
                    stroke: "var(--stem)",
                    stroke_width: "6",
                    stroke_linecap: "round",
                }
            }
            g { fill: "var(--leaf)",
                for angle in [0, 90, 180, 270] {
                    path { key: "{angle}", d: LEAF, transform: "rotate({angle} 50 50)" }
                }
            }
            if stem {
                g {
                    stroke: "rgba(255,255,255,0.45)",
                    stroke_width: "2",
                    stroke_linecap: "round",
                    for angle in [0, 90, 180, 270] {
                        path {
                            key: "{angle}",
                            d: "M50 46L50 24",
                            transform: "rotate({angle} 50 50)",
                        }
                    }
                }
            }
        }
    }
}

#[component]
fn Progress(stage: Option<Stage>) -> Element {
    let plural = |n: usize| if n == 1 { "" } else { "s" };
    let text = match stage {
        None => "Connecting to your Freenet node…".to_owned(),
        Some(Stage::Manifest) => "Fetching the index manifest…".to_owned(),
        Some(Stage::Prefix) => "Completing your last word…".to_owned(),
        Some(Stage::Terms(n)) => format!("Looking up your words in {n} term shard{}…", plural(n)),
        Some(Stage::Factors(n)) => format!("Ranking with {n} factor shard{}…", plural(n)),
        Some(Stage::Docs(n)) => format!("Fetching titles and snippets from {n} doc shard{}…", plural(n)),
    };
    rsx! {
        div { class: "status", role: "status", aria_live: "polite",
            Clover { class: "logo", stem: false }
            span { "{text}" }
        }
    }
}

/// The autocomplete listbox. Always rendered (the input's `aria-controls`
/// names it), hidden while closed. Options are chosen by click; mousedown is
/// cancelled so the input keeps focus and the list isn't closed by its blur.
#[component]
fn SuggestionList(suggestions: Suggestions, choose: EventHandler<String>) -> Element {
    let open = suggestions.is_open();
    rsx! {
        ul {
            id: LISTBOX_ID,
            class: "suggestions",
            role: "listbox",
            aria_label: "Suggestions",
            hidden: !open,
            for (i, item) in suggestions.items.iter().enumerate() {
                {
                    let (typed, rest) = split_completion(&suggestions.prefix, item);
                    let active = suggestions.active == Some(i);
                    let item = item.clone();
                    rsx! {
                        li {
                            key: "{item}",
                            id: option_id(i),
                            role: "option",
                            class: if active { "active" },
                            aria_selected: "{active}",
                            onmousedown: move |e| e.prevent_default(),
                            onclick: move |_| choose.call(item.clone()),
                            strong { "{typed}" }
                            "{rest}"
                        }
                    }
                }
            }
        }
    }
}

#[component]
fn Failure(error: SearchError, retry: EventHandler<MouseEvent>) -> Element {
    rsx! {
        div { class: "error", role: "alert",
            h2 { "Search failed" }
            p { "{error}" }
            button { class: "button", onclick: move |e| retry.call(e), "Try again" }
        }
    }
}

#[component]
fn Results(outcome: Outcome, query: String) -> Element {
    let now = js_sys::Date::now() as u64;
    let no_words = tokenize_query(&query).is_empty();
    let count = outcome.hits.len();
    rsx! {
        if outcome.stale {
            div { class: "notice", role: "status",
                strong { "Index updating. " }
                "Some shards come from a different index build than the manifest, so a few results may be missing or ranked slightly off."
            }
        }
        if count == 0 {
            p { class: "empty", role: "status",
                if no_words {
                    "“{query}” has no searchable words. Try letters or numbers."
                } else {
                    "No results for “{query}”."
                }
            }
        } else {
            h2 { class: "visually-hidden", "{count} results" }
            ol { class: "results",
                for hit in outcome.hits {
                    ResultItem { key: "{hit.doc_id}", hit, now }
                }
            }
        }
    }
}

#[component]
fn ResultItem(hit: Hit, now: u64) -> Element {
    let m = &hit.meta;
    let kind = match m.kind {
        DocKind::Page => "page",
        DocKind::Peep => "peep",
        DocKind::Profile => "profile",
        DocKind::Room => "room",
        DocKind::App => "app",
    };
    let title = if !m.title.trim().is_empty() {
        m.title.clone()
    } else if let Some(author) = &m.author {
        format!("{} by {author}", capitalized(kind))
    } else {
        capitalized(kind)
    };
    let target = link::resolve(&m.link);
    let when = match (m.kind, m.ts) {
        (DocKind::Peep, Some(ts)) => Some(link::relative_time(ts, now)),
        _ => None,
    };
    let source = m.source.as_deref().map(|s| (s.to_owned(), link::source(s)));
    rsx! {
        li { class: "result",
            Clover { class: "bullet", stem: false }
            div { class: "result-body",
                match &target {
                    Ok(t) => rsx! {
                        h2 {
                            a {
                                href: "{t.href()}",
                                target: "_blank",
                                rel: if matches!(t, Target::External(_)) { "noopener noreferrer" } else { "noopener" },
                                "{title}"
                            }
                        }
                        div { class: "url", "{m.link}" }
                    },
                    Err(e) => rsx! {
                        h2 { "{title}" }
                        div { class: "bad-link", "Can't open this result: {e}" }
                    },
                }
                if !m.snippet.is_empty() {
                    p { class: "snippet", "{m.snippet}" }
                }
                div { class: "meta",
                    span { class: "badge kind kind-{kind}", "{kind}" }
                    if let Some(author) = &m.author {
                        span { "by {author}" }
                    }
                    if let Some(when) = when {
                        span { "· {when}" }
                    }
                    for alias in m.aliases.iter() {
                        span { key: "{alias}", class: "badge alias", title: "FreeNames name", "{alias}" }
                    }
                    match source {
                        Some((_, Some((href, label)))) => rsx! {
                            a {
                                class: "badge source",
                                href,
                                target: "_blank",
                                rel: "noopener noreferrer",
                                title: "Source repository",
                                "source: {label}"
                            }
                        },
                        Some((raw, None)) => rsx! {
                            span { class: "badge alias", title: "Source (not a repository URL)", "source: {raw}" }
                        },
                        None => rsx! {},
                    }
                }
            }
        }
    }
}

#[component]
fn Footer(manifest: Option<Manifest>) -> Element {
    let vk = bs58::encode(PUBLISHER_VK).into_string();
    rsx! {
        footer {
            match manifest {
                Some(m) => {
                    let built = js_sys::Date::new(&JsValue::from_f64(m.built_at as f64))
                        .to_locale_string("default", &JsValue::UNDEFINED);
                    rsx! {
                        p {
                            "Index generation {m.generation} · built {built} · {m.n_docs} documents"
                        }
                    }
                }
                None => rsx! { p { "The index manifest is fetched with your first search." } },
            }
            p { "Shards signed by " code { "{vk}" } }
        }
    }
}

fn capitalized(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

/// Resolve after `ms` milliseconds (a `setTimeout`).
async fn sleep(ms: i32) {
    let promise = js_sys::Promise::new(&mut |resolve, _reject| {
        web_sys::window()
            .expect("no window")
            .set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, ms)
            .expect("setTimeout failed");
    });
    let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
}

fn current_hash() -> Option<String> {
    web_sys::window()?.location().hash().ok()
}

/// Put `hash` in our own URL and, inside the node's shell, in the address bar
/// (the shell's `{__freenet_shell__, type: "hash"}` message).
fn set_hash(hash: &str) {
    let Some(window) = web_sys::window() else { return };
    let _ = window.location().set_hash(hash);
    if let Some(parent) = window.parent().ok().flatten()
        && !js_sys::Object::is(&parent, &window)
    {
        let msg = js_sys::Object::new();
        let _ = js_sys::Reflect::set(&msg, &"__freenet_shell__".into(), &JsValue::TRUE);
        let _ = js_sys::Reflect::set(&msg, &"type".into(), &"hash".into());
        let _ = js_sys::Reflect::set(&msg, &"hash".into(), &hash.into());
        // A sandboxed frame cannot know its parent's origin; the shell
        // checks the sender instead (as River does).
        let _ = parent.post_message(&msg, "*");
    }
}

/// Call `on_hash` with every new hash: our own `hashchange`, and the shell's
/// `{__freenet_shell__, type: "hash", hash}` messages from the parent frame.
fn listen_for_hash(on_hash: impl FnMut(String) + 'static) {
    let Some(window) = web_sys::window() else { return };
    let on_hash = Rc::new(std::cell::RefCell::new(on_hash));

    let own = {
        let on_hash = on_hash.clone();
        Closure::<dyn FnMut(web_sys::Event)>::new(move |_| {
            if let Some(h) = current_hash() {
                on_hash.borrow_mut()(h);
            }
        })
    };
    let _ = window.add_event_listener_with_callback("hashchange", own.as_ref().unchecked_ref());
    own.forget();

    let parent = window.parent().ok().flatten();
    let shell = Closure::<dyn FnMut(web_sys::MessageEvent)>::new(move |e: web_sys::MessageEvent| {
        let from_parent = match (&parent, e.source()) {
            (Some(p), Some(src)) => js_sys::Object::is(p, &src),
            _ => false,
        };
        if !from_parent {
            return;
        }
        let data = e.data();
        let get = |k: &str| js_sys::Reflect::get(&data, &k.into()).ok();
        let is_shell = get("__freenet_shell__").is_some_and(|v| v.is_truthy());
        let is_hash = get("type").and_then(|v| v.as_string()).as_deref() == Some("hash");
        if let (true, true, Some(h)) = (is_shell, is_hash, get("hash").and_then(|v| v.as_string())) {
            on_hash.borrow_mut()(h);
        }
    });
    let _ = window.add_event_listener_with_callback("message", shell.as_ref().unchecked_ref());
    shell.forget();
}
