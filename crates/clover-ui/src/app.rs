//! The page: search box with autocomplete, results with numbered pages, index
//! settings, footer (DESIGN §6 "Look", "Several indexes", "Prefix search",
//! "Types", "Paging"), the search tips page (`#help`) and the top sites page
//! (`#top`, DESIGN §6 "Top sites"), and media previews loaded on click (§6 "Media"). Every index in the trust list is searched (each
//! expands the last word with its own prefix shards and filters `type:` with
//! its own app table); word suggestions come from the built-in index only.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::str::FromStr;

use clover_index::{
    BUILTIN_APPS, DocKind, EXPAND_TOP, Manifest, Preview, ReadRef, SNIPPET_CHARS, TopSite,
    highlight, known_types, page_range, parse_query, query_prefix, remove_type, snippet_window,
    tokenize_query, type_prefix,
};
use dioxus::prelude::*;
use ed25519_dalek::VerifyingKey;
use freenet_stdlib::prelude::ContractInstanceId;
use wasm_bindgen::JsCast;
use wasm_bindgen::JsValue;
use wasm_bindgen::prelude::Closure;

use crate::config::{CHUNK_CODE_HASH, PUBLISHER_VK, SHARD_CODE_HASH};
use crate::engine::{Engine, Fetch, Mode, SearchError, Stage};
use crate::graph_view::GraphPage;
use crate::link::{self, Target};
use crate::multi::{self, MergedHit, Search, TopList};
use crate::node::Node;
use crate::pager::page_items;
use crate::preview;
use crate::progress::Bar;
use crate::report_dialog::{ReportButton, ReportDialog, ReportIdentity};
use crate::rich;
use crate::settings;
use crate::suggest::{
    DEBOUNCE_MS, KeyOutcome, LISTBOX_ID, Nav, Suggestions, apply_choice, option_id,
    split_completion, type_suggestions,
};
use crate::trust::{Publisher, TrustList};
use crate::worker;

const CSS: &str = include_str!("../assets/main.css");

/// The clover as a favicon (the logo's leaves, without the stem).
const FAVICON: &str = "data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 100 100'%3E%3Cg fill='%23c8323e'%3E%3Cpath id='l' d='M50 50C34 40 26 26 32 17C37 10 47 11 50 20C53 11 63 10 68 17C74 26 66 40 50 50Z'/%3E%3Cuse href='%23l' transform='rotate(90 50 50)'/%3E%3Cuse href='%23l' transform='rotate(180 50 50)'/%3E%3Cuse href='%23l' transform='rotate(270 50 50)'/%3E%3C/g%3E%3C/svg%3E";

/// One heart-shaped leaf, tip at the centre (50, 50), pointing up.
const LEAF: &str =
    "M50 50C34 40 26 26 32 17C37 10 47 11 50 20C53 11 63 10 68 17C74 26 66 40 50 50Z";

type SharedEngine = Rc<Engine<Rc<Node>>>;

/// The next page is prefetched this long after a page is shown (the user is reading).
const PREFETCH_DELAY_MS: i32 = 1_000;

/// One engine per publisher key, kept across trust-list edits so each keeps
/// its session cache.
#[derive(Default)]
struct Engines {
    node: Rc<Node>,
    by_vk: RefCell<HashMap<[u8; 32], SharedEngine>>,
}

impl Engines {
    fn get(&self, vk: &[u8; 32]) -> SharedEngine {
        self.by_vk
            .borrow_mut()
            .entry(*vk)
            .or_insert_with(|| {
                // The built-in key is checked at startup, the others when added.
                let key = VerifyingKey::from_bytes(vk).expect("trust-list keys are validated");
                Rc::new(Engine::new(
                    self.node.clone(),
                    key,
                    SHARD_CODE_HASH,
                    CHUNK_CODE_HASH,
                ))
            })
            .clone()
    }
}

/// What the settings panel shows about an index: from its last search.
#[derive(Debug, Clone, PartialEq, Default)]
struct IndexStatus {
    manifest: Option<Manifest>,
    error: Option<SearchError>,
}

#[component]
pub fn App() -> Element {
    let engines: Rc<Engines> = use_hook(|| {
        VerifyingKey::from_bytes(&PUBLISHER_VK)
            .expect("CLOVER_PUBLISHER_VK is not a valid ed25519 public key");
        Rc::new(Engines::default())
    });
    // Media previews fetch their file from the same node.
    use_context_provider(|| engines.node.clone());
    // The node connection, for the indicator: None until the first try settles.
    let connected = use_signal(|| None::<bool>);
    use_hook(|| {
        engines.node.keep_connected(move |up| {
            let mut c = connected;
            c.set(Some(up))
        })
    });
    // Error reports (DESIGN §6 "Error reports"): captured from now, sent once enabled.
    use_hook(|| crate::report::install(engines.node.clone()));
    // Content reports (DESIGN §14): the dialog, and a Viso sign-in coming back.
    crate::report_dialog::use_reports(engines.node.clone());
    // The shell's tab shows its own icon unless told ours.
    use_hook(|| to_shell("favicon", "href", FAVICON));

    let initial_hash = use_hook(|| current_hash().unwrap_or_default());
    let initial = use_hook(|| link::hash_query(&initial_hash).unwrap_or_default());
    let mut draft = use_signal(|| initial.clone());
    let mut query = use_signal(|| initial.clone());
    // The results page, 1-based (`&p=` in the hash).
    let mut page = use_signal(|| link::hash_page(&initial_hash));
    let (initial_trust, initial_problems) =
        use_hook(|| TrustList::from_hash(PUBLISHER_VK, &initial_hash));
    let mut trust = use_signal(|| initial_trust);
    let mut trust_problems = use_signal(|| initial_problems);
    let mut settings_open = use_signal(|| false);
    let mut help = use_signal(|| link::is_help(&initial_hash));
    // The top sites page (`#top`); never at the same time as the tips page.
    let mut top_page = use_signal(|| link::is_top(&initial_hash) && !link::is_help(&initial_hash));
    let mut top_progress = use_signal(Bar::default);
    // The link graph page (`#graph=<id>`, DESIGN §6 "Link graph"), centred on a contract
    // (`""`: its start). Results open it through the context.
    let mut graph_page = use_context_provider(|| {
        Signal::new(
            Some(&initial_hash)
                .filter(|h| !link::is_help(h) && !link::is_top(h))
                .and_then(|h| link::hash_graph(h))
                .map(GraphAt),
        )
    });
    let mut graph_progress = use_signal(Bar::default);
    // Per index, in trust-list order.
    // The GETs of the search under way, for the progress bar.
    let mut progress = use_signal(Bar::default);
    let mut status = use_signal(HashMap::<[u8; 32], IndexStatus>::new);
    let mut suggestions = use_signal(Suggestions::default);
    let mut suggest_error = use_signal(|| None::<SearchError>);
    // What a single-index search shows before it is done: the rows from wave 1, then
    // with their passages, while the page's order is made exact. Keyed by query and
    // page, so a new search never shows the last one's rows.
    let mut partial = use_signal(|| None::<(String, usize, Search)>);
    // The unfinished last word expands to all its completions, not only the most
    // frequent ("Show all words starting with …"); a new search resets it.
    let mut all_words = use_signal(|| link::hash_all(&initial_hash));
    // Show NSFW results (DESIGN §6 "NSFW"): kept in the URL hash, off by default.
    let mut show_nsfw = use_signal(|| link::hash_nsfw(&initial_hash));
    // The doc the reader shows (`&read=` in the hash, over the search; DESIGN §6
    // "Reader"). Results open it through the context.
    let mut reading = use_context_provider(|| {
        Signal::new(
            Some(&initial_hash)
                .filter(|h| !link::is_help(h) && !link::is_top(h) && link::hash_graph(h).is_none())
                .and_then(|h| link::hash_read(h)),
        )
    });
    // Settings kept on the node by the settings delegate (DESIGN §6 "Settings"): the
    // reader beside the results, and a line about saving / loading them.
    let mut side = use_signal(|| false);
    // Results show the LLM's titles and descriptions (DESIGN §6 "LLM summaries").
    let mut llm_summaries = use_context_provider(|| LlmSummaries(Signal::new(false))).0;
    let mut reports = use_signal(|| false);
    let mut settings_note = use_signal(|| None::<String>);
    let settings_node = engines.node.clone();
    // Apply stored settings: the URL's `idx=` / `nsfw=1` win unless `replace`.
    let mut apply_settings = move |entries: &clover_settings::Entries, replace: bool| {
        side.set(entries.get(settings::SIDE).map(String::as_str) == Some("1"));
        llm_summaries.set(entries.get(settings::LLM).map(String::as_str) == Some("1"));
        let on = entries.get(settings::REPORTS).map(String::as_str) == Some("1");
        reports.set(on);
        crate::report::set_enabled(on);
        let h = current_hash().unwrap_or_default();
        let new = settings::apply_to_hash(&h, entries, replace);
        if new != h {
            let (t, problems) = TrustList::from_hash(PUBLISHER_VK, &new);
            trust.set(t);
            trust_problems.set(problems);
            show_nsfw.set(link::hash_nsfw(&new));
            set_hash(&new, false);
        }
    };
    // The search history (DESIGN §6 "Search history"), newest first, kept by the
    // settings delegate; shown when the empty search field is clicked.
    let mut history = use_signal(Vec::<String>::new);
    let mut history_open = use_signal(|| false);
    use_hook(|| {
        let node = settings_node.clone();
        spawn(async move {
            match load_settings(&node).await {
                Ok((entries, h)) => {
                    apply_settings(&entries, false);
                    history.set(h);
                }
                Err(e) => settings_note.set(Some(format!(
                    "Your saved settings could not be loaded from your node: {e}"
                ))),
            }
        });
    });
    // Ask the delegate's history and show its answer.
    let history_node = settings_node.clone();
    let ask_history = use_callback(move |req: clover_settings::Request| {
        let node = history_node.clone();
        spawn(async move {
            match node.setting(req).await {
                Ok(clover_settings::Response::History { items }) => history.set(items),
                Ok(r) => web_sys::console::warn_1(&format!("history: {r:?}").into()),
                Err(e) => web_sys::console::warn_1(&format!("history: {e}").into()),
            }
        });
    });
    // Saved on the user's own changes only (a link's settings apply to its visit).
    let save_setting = {
        let node = settings_node.clone();
        move |key: &'static str, value: String| {
            let node = node.clone();
            spawn(async move {
                let req = clover_settings::Request::Set {
                    key: key.into(),
                    value: Some(value),
                };
                if let Err(e) = node.setting(req).await {
                    settings_note.set(Some(format!(
                        "The setting could not be saved on your node: {e}"
                    )));
                }
            });
        }
    };

    // Bumped on every keystroke and search: a completion fetch started for an
    // older value is dropped.
    let mut typed = use_signal(|| 0u64);

    // The query and the trust list live in the URL hash: from the node's
    // shell on load and on back/forward (postMessage), or from our own hash
    // outside a shell.
    use_hook(move || {
        listen_for_hash(move |hash| {
            let (t, problems) = TrustList::from_hash(PUBLISHER_VK, &hash);
            if *trust.peek() != t {
                trust.set(t);
            }
            if *trust_problems.peek() != problems {
                trust_problems.set(problems);
            }
            let nsfw = link::hash_nsfw(&hash);
            if *show_nsfw.peek() != nsfw {
                show_nsfw.set(nsfw);
            }
            let wants_help = link::is_help(&hash);
            if *help.peek() != wants_help {
                help.set(wants_help);
            }
            let wants_top = link::is_top(&hash) && !wants_help;
            if *top_page.peek() != wants_top {
                top_page.set(wants_top);
            }
            let g = if wants_help || wants_top {
                None
            } else {
                link::hash_graph(&hash).map(GraphAt)
            };
            let wants_graph = g.is_some();
            if *graph_page.peek() != g {
                graph_page.set(g);
            }
            let r = if wants_help || wants_top || wants_graph {
                None
            } else {
                link::hash_read(&hash)
            };
            if *reading.peek() != r {
                reading.set(r);
            }
            if wants_help || wants_top || wants_graph {
                // The search behind the tips and top sites pages stays as it was.
                return;
            }
            let q = link::hash_query(&hash).unwrap_or_default();
            let p = link::hash_page(&hash);
            if *page.peek() != p {
                page.set(p);
            }
            let all = link::hash_all(&hash);
            if *all_words.peek() != all {
                all_words.set(all);
            }
            if *query.peek() != q {
                draft.set(q.clone());
                query.set(q);
                suggestions.write().close();
            }
        })
    });

    // Suggestions come from the built-in index only (DESIGN §11).
    let complete_engine = engines.get(&PUBLISHER_VK);
    let top_engines = engines.clone();
    let graph_engines = engines.clone();
    let names_engines = engines.clone();

    let mut results = use_resource(move || {
        let engines = engines.clone();
        let q = query();
        let p = page();
        let all = all_words();
        let asked = link::search_query(&q, show_nsfw());
        let publishers = trust.read().all();
        async move {
            partial.set(None);
            if q.trim().is_empty() {
                return None;
            }
            let indexes: Vec<(Publisher, SharedEngine)> = publishers
                .into_iter()
                .map(|p| (p.clone(), engines.get(&p.vk)))
                .collect();
            progress.set(Bar::new(indexes.len()));
            let now = js_sys::Date::now() as u64;
            let refs: Vec<_> = indexes.iter().map(|(p, e)| (p.clone(), &**e)).collect();
            let report = move |i: usize, s: Stage| progress.write().event(i, s);
            let search = if refs.len() == 1 {
                // Wave 1 renders the page from the heads' titles and teasers; wave 2
                // adds the passages; then, if the order isn't proven, more postings.
                let first =
                    multi::search_all(&refs, &asked, now, p, Mode::TierA, false, all, report).await;
                if first.all_failed().is_some() {
                    first
                } else {
                    partial.set(Some((q.clone(), p, first)));
                    let shown =
                        multi::search_all(&refs, &asked, now, p, Mode::TierA, true, all, report)
                            .await;
                    if shown.approximate && shown.all_failed().is_none() {
                        partial.set(Some((q.clone(), p, shown)));
                        multi::search_all(&refs, &asked, now, p, Mode::Exact, true, all, report)
                            .await
                    } else {
                        shown
                    }
                }
            } else {
                multi::search_all(&refs, &asked, now, p, Mode::Complete, true, all, report).await
            };
            status.with_mut(|st| {
                for (r, (_, engine)) in search.indexes.iter().zip(&indexes) {
                    let s = match &r.result {
                        Ok(o) => IndexStatus {
                            manifest: Some(o.manifest.clone()),
                            error: None,
                        },
                        Err(e) => IndexStatus {
                            manifest: engine.manifest(),
                            error: Some(e.clone()),
                        },
                    };
                    st.insert(r.publisher.vk, s);
                }
            });
            // Prefetch the next page while the user reads this one.
            if let [(_, engine)] = &indexes[..]
                && search.all_failed().is_none()
                && search.page < search.pages
            {
                let engine = engine.clone();
                let (q, next) = (q.clone(), search.page + 1);
                spawn(async move {
                    sleep(PREFETCH_DELAY_MS).await;
                    if let Ok(r) = engine.rank(&q, now, next, Mode::Exact, all, |_| {}).await {
                        let (range, _) = page_range(r.total, next);
                        let range = range.start.min(r.hits.len())..range.end.min(r.hits.len());
                        let _ = engine.docs(&r.manifest, &r.hits[range], true, |_| {}).await;
                    }
                });
            }
            partial.set(None);
            Some(search)
        }
    });

    // Every index's top sites list, while the top sites page is shown (from the
    // session cache after the first time).
    let mut top_lists = use_resource(move || {
        let engines = top_engines.clone();
        let wanted = top_page();
        let publishers = trust.read().all();
        async move {
            if !wanted {
                return None;
            }
            let indexes: Vec<(Publisher, SharedEngine)> = publishers
                .into_iter()
                .map(|p| (p.clone(), engines.get(&p.vk)))
                .collect();
            top_progress.set(Bar::new(indexes.len()));
            let refs: Vec<_> = indexes.iter().map(|(p, e)| (p.clone(), &**e)).collect();
            let lists =
                multi::top_sites_all(&refs, move |i, s| top_progress.write().event(i, s)).await;
            // The footer and the settings panel show the manifests it loaded.
            status.with_mut(|st| {
                for (p, engine) in &indexes {
                    if let Some(m) = engine.manifest() {
                        st.entry(p.vk).or_default().manifest = Some(m);
                    }
                }
            });
            Some(lists)
        }
    });

    // Every index's link graph, merged, while the graph page is shown (from the session
    // cache after the first time).
    // Only opening and closing the page reloads; moving within it does not.
    let graph_open = use_memo(move || graph_page.read().is_some());
    let mut graph_data = use_resource(move || {
        let engines = graph_engines.clone();
        let wanted = graph_open();
        let publishers = trust.read().all();
        async move {
            if !wanted {
                return None;
            }
            let indexes: Vec<(Publisher, SharedEngine)> = publishers
                .into_iter()
                .map(|p| (p.clone(), engines.get(&p.vk)))
                .collect();
            graph_progress.set(Bar::new(indexes.len()));
            let refs: Vec<_> = indexes.iter().map(|(p, e)| (p.clone(), &**e)).collect();
            let g = multi::graph_all(&refs, move |i, s| graph_progress.write().event(i, s)).await;
            Some(g.map(|g| g.map(Rc::new)))
        }
    });

    // Authors' names (DESIGN §6 "Author names"), every index's, once results or the reader
    // show authors (from the session cache after the first time).
    let wants_names = use_memo(move || !query.read().trim().is_empty() || reading.read().is_some());
    let names = use_resource(move || {
        let engines = names_engines.clone();
        let wanted = wants_names();
        let publishers = trust.read().all();
        async move {
            if !wanted {
                return Rc::new(HashMap::new());
            }
            let indexes: Vec<(Publisher, SharedEngine)> = publishers
                .into_iter()
                .map(|p| (p.clone(), engines.get(&p.vk)))
                .collect();
            let refs: Vec<_> = indexes.iter().map(|(p, e)| (p.clone(), &**e)).collect();
            let (names, errors) = multi::names_all(&refs).await;
            for e in errors {
                web_sys::console::warn_1(&format!("author names: {e}; showing keys").into());
            }
            Rc::new(names)
        }
    });
    use_context_provider(|| Names(names));

    // The page shown (tips, top sites or the search) stays.
    let save_trust = save_setting.clone();
    let change_trust = move |t: TrustList| {
        let idx = t.hash_value();
        save_trust(settings::IDX, idx.clone().unwrap_or_default());
        set_hash(
            &if *help.peek() {
                link::help_hash(idx.as_deref())
            } else if *top_page.peek() {
                link::top_hash(idx.as_deref())
            } else if let Some(GraphAt(c)) = &*graph_page.peek() {
                link::graph_hash(c, idx.as_deref())
            } else if let Some(r) = &*reading.peek() {
                link::read_hash(&query.peek(), r, idx.as_deref())
            } else {
                link::state_hash(
                    &query.peek(),
                    *page.peek(),
                    *all_words.peek(),
                    idx.as_deref(),
                )
            },
            *show_nsfw.peek(),
        );
        trust_problems.set(vec![]);
        trust.set(t);
    };

    // A trailing space is kept: it marks the last word as finished, so it is
    // not also matched as a prefix. A search starts on page 1.
    let mut run = move |q: String| {
        all_words.set(false);
        let q = q.trim_start().to_owned();
        history_open.set(false);
        if !q.trim().is_empty() {
            ask_history.call(clover_settings::Request::HistoryAdd {
                query: q.trim().to_owned(),
            });
        }
        typed += 1;
        suggestions.write().close();
        help.set(false);
        top_page.set(false);
        graph_page.set(None);
        reading.set(None);
        set_hash(
            &link::state_hash(&q, 1, false, trust.peek().hash_value().as_deref()),
            *show_nsfw.peek(),
        );
        if *query.peek() == q && *page.peek() == 1 {
            // Searching the same words again retries a failed search.
            results.restart();
        } else {
            page.set(1);
            query.set(q);
        }
    };
    // Another page of the same results: its doc shards are fetched (the rest
    // comes from the session cache).
    let go_page = move |p: usize| {
        set_hash(
            &link::state_hash(
                &query.peek(),
                p,
                *all_words.peek(),
                trust.peek().hash_value().as_deref(),
            ),
            *show_nsfw.peek(),
        );
        page.set(p);
        if let Some(w) = web_sys::window() {
            w.scroll_to_with_x_and_y(0.0, 0.0);
        }
    };
    let submit = move |e: FormEvent| {
        e.prevent_default();
        run(draft.peek().clone());
    };
    let mut choose = move |completion: String| {
        let q = apply_choice(&draft.peek(), &completion);
        draft.set(q.clone());
        run(q);
    };
    // An example query on the tips page, or a filter chip's removal.
    let run_query = move |q: String| {
        draft.set(q.clone());
        run(q);
    };
    let open_help = move |e: MouseEvent| {
        e.prevent_default();
        typed += 1;
        suggestions.write().close();
        settings_open.set(false);
        top_page.set(false);
        graph_page.set(None);
        reading.set(None);
        set_hash(
            &link::help_hash(trust.peek().hash_value().as_deref()),
            *show_nsfw.peek(),
        );
        help.set(true);
    };
    let open_top = move |e: MouseEvent| {
        e.prevent_default();
        typed += 1;
        suggestions.write().close();
        settings_open.set(false);
        help.set(false);
        graph_page.set(None);
        reading.set(None);
        set_hash(
            &link::top_hash(trust.peek().hash_value().as_deref()),
            *show_nsfw.peek(),
        );
        top_page.set(true);
    };
    let open_graph = move |e: MouseEvent| {
        e.prevent_default();
        typed += 1;
        suggestions.write().close();
        settings_open.set(false);
        help.set(false);
        top_page.set(false);
        reading.set(None);
        set_hash(
            &link::graph_hash("", trust.peek().hash_value().as_deref()),
            *show_nsfw.peek(),
        );
        graph_page.set(Some(GraphAt(String::new())));
    };

    let mut on_input = move |e: FormEvent| {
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
            // After `type:`, the types the indexes know (the built-in one's,
            // plus those of the others' manifests from earlier searches).
            if let Some((_, typed_value)) = type_prefix(&value) {
                let result = engine.types().await;
                if *typed.peek() != n {
                    return;
                }
                match result {
                    Ok(mut known) => {
                        for st in status.peek().values() {
                            for t in st.manifest.iter().flat_map(known_types) {
                                if !known.contains(&t) {
                                    known.push(t);
                                }
                            }
                        }
                        let items = type_suggestions(&known, &typed_value);
                        suggestions.set(Suggestions::show(typed_value, items));
                        suggest_error.set(None);
                    }
                    Err(e) => {
                        suggestions.set(Suggestions::default());
                        suggest_error.set(Some(e));
                    }
                }
                return;
            }
            let Some(prefix) = query_prefix(&parse_query(&value).text) else {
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
            // Show the built-in index in the footer before the first search.
            if status
                .peek()
                .get(&PUBLISHER_VK)
                .is_none_or(|s| s.manifest.is_none())
                && let Some(m) = engine.manifest()
            {
                status.write().entry(PUBLISHER_VK).or_default().manifest = Some(m);
            }
        });
    };
    let mut on_key = move |e: KeyboardEvent| {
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

    let home = query().trim().is_empty() && !help() && !top_page() && graph_page().is_none();
    // While a search runs, `results` still holds the previous one: show this
    // search's progress (and partial rows) instead, on every search, not only the
    // first. Reading the state subscribes to it.
    let pending = matches!(*results.state().read(), UseResourceState::Pending);
    let shown = if pending {
        None
    } else {
        results.read().clone()
    };
    let q = query();
    let names: Vec<String> = trust.read().all().iter().map(Publisher::name).collect();
    let n_indexes = names.len();
    let top_shown = if matches!(*top_lists.state().read(), UseResourceState::Pending) {
        None
    } else {
        top_lists.read().clone().flatten()
    };
    let graph_shown = if matches!(*graph_data.state().read(), UseResourceState::Pending) {
        None
    } else {
        graph_data.read().clone().flatten()
    };
    let idx_value = trust.read().hash_value();
    let builtin_manifest = status
        .read()
        .get(&PUBLISHER_VK)
        .and_then(|s| s.manifest.clone());

    let page_title = if help() {
        "Search tips — clover-search".to_owned()
    } else if top_page() {
        "Top sites — clover-search".to_owned()
    } else if graph_page().is_some() {
        "Link graph — clover-search".to_owned()
    } else if home {
        "clover-search — search Freenet".to_owned()
    } else {
        format!("{q} — clover-search")
    };
    let (save_nsfw, save_side, save_llm, save_reports) = (
        save_setting.clone(),
        save_setting.clone(),
        save_setting.clone(),
        save_setting.clone(),
    );
    let (export_node, import_node) = (settings_node.clone(), settings_node.clone());
    // The results (or the search's progress), also beside the reader.
    let results_view = rsx! {
                // While a search runs, `results` still holds the previous one: show the
                // progress (and this search's partial rows), never the old results.
                match shown {
                    None => match partial() {
                        Some((pq, pp, s)) if pq == q && pp == page() => rsx! {
                            Progress { bar: progress(), names: names.clone() }
                            Results {
                                search: s,
                                query: q.clone(),
                                names: names.clone(),
                                idx: trust.read().hash_value(),
                                on_page: go_page,
                                all: all_words(),
                                on_all_words: move |_| {
                                    set_hash(&link::state_hash(
                                        &query.peek(),
                                        1,
                                        true,
                                        trust.peek().hash_value().as_deref(),
                                    ),*show_nsfw.peek());
                                    page.set(1);
                                    all_words.set(true);
                                },
                            }
                        },
                        _ => rsx! { Progress { bar: progress(), names: names.clone() } },
                    },
                    Some(None) => rsx! {},
                    Some(Some(s)) => match s.all_failed() {
                        Some(errors) => {
                            let errors: Vec<(String, SearchError)> =
                                errors.into_iter().map(|(p, e)| (p.name(), e.clone())).collect();
                            rsx! { Failure { errors, retry: move |_| results.restart() } }
                        }
                        None => rsx! {
                            Results {
                                search: s.clone(),
                                query: q.clone(),
                                names: names.clone(),
                                idx: trust.read().hash_value(),
                                on_page: go_page,
                                all: all_words(),
                                on_all_words: move |_| {
                                    set_hash(&link::state_hash(
                                        &query.peek(),
                                        1,
                                        true,
                                        trust.peek().hash_value().as_deref(),
                                    ),*show_nsfw.peek());
                                    page.set(1);
                                    all_words.set(true);
                                },
                            }
                        },
                    },
                }
    };
    rsx! {
        // Title takes a single text node, not an `if`.
        document::Title { "{page_title}" }
        document::Link { rel: "icon", href: FAVICON }
        style { {CSS} }
        div { class: if home { "page home" } else if side() && reading.read().is_some() { "page split-on" } else { "page" },
            header { class: "top",
                a {
                    // Ours, not a page change: else the node shell's link interceptor
                    // turns it into a navigation that closes our WebSocket.
                    "data-freenet-no-intercept": "true",
                    class: "brand",
                    href: "#",
                    aria_label: "clover home",
                    onclick: move |e| {
                        e.prevent_default();
                        help.set(false);
                        top_page.set(false);
                        graph_page.set(None);
                        reading.set(None);
                        set_hash(&link::state_hash("", 1, false, trust.peek().hash_value().as_deref()), *show_nsfw.peek());
                        typed += 1;
                        suggestions.write().close();
                        draft.set(String::new());
                        query.set(String::new());
                    },
                    Clover { class: "logo", stem: true }
                    span { "clo" span { class: "accent", "ver" } "-se" span { class: "accent-green", "arch" } }
                }
                if home {
                    p { class: "tagline", "everything from everywhere, constantly expanding" }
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
                            oninput: move |e: FormEvent| {
                                history_open.set(false);
                                on_input(e)
                            },
                            onkeydown: move |e: KeyboardEvent| {
                                if e.key() == Key::Escape {
                                    history_open.set(false);
                                }
                                on_key(e)
                            },
                            onclick: move |_| history_open.set(true),
                            onblur: move |_| {
                                suggestions.write().close();
                                history_open.set(false);
                            },
                            onmounted: move |e| async move {
                                let _ = e.set_focus(true).await;
                            },
                        }
                        SuggestionList { suggestions: suggestions(), choose }
                        if history_open() && draft.read().is_empty() && !history.read().is_empty()
                            && !suggestions.read().is_open()
                        {
                            HistoryList {
                                items: history(),
                                choose: move |q: String| {
                                    draft.set(q.clone());
                                    run(q);
                                },
                                remove: move |q: String| {
                                    ask_history.call(clover_settings::Request::HistoryRemove { query: q })
                                },
                                clear: move |_| {
                                    history_open.set(false);
                                    ask_history.call(clover_settings::Request::HistoryClear)
                                },
                            }
                        }
                        if let Some(err) = suggest_error() {
                            div { class: "suggest-error", role: "status", "Suggestions unavailable. {err}" }
                        }
                    }
                    button { class: "button", r#type: "submit", "Search" }
                }
                button {
                    class: "settings-toggle",
                    r#type: "button",
                    title: "Indexes searched",
                    aria_expanded: "{settings_open}",
                    aria_controls: "settings",
                    onclick: move |_| settings_open.toggle(),
                    Gear {}
                    span { class: "visually-hidden", "Indexes searched" }
                    if n_indexes > 1 {
                        span { class: "count", "{n_indexes}" }
                    }
                }
            }
            div { class: "search-extras",
                TypeChips { query: q.clone(), on_change: run_query }
                a {
                    // Ours, not a page change: else the node shell's link interceptor
                    // turns it into a navigation that closes our WebSocket.
                    "data-freenet-no-intercept": "true",
                    class: "tips-link",
                    href: link::help_hash(idx_value.as_deref()),
                    onclick: open_help,
                    span { class: "tips-mark", "aria-hidden": "true", "?" }
                    "Search tips"
                }
                a {
                    // Ours, not a page change: else the node shell's link interceptor
                    // turns it into a navigation that closes our WebSocket.
                    "data-freenet-no-intercept": "true",
                    class: "tips-link",
                    href: link::top_hash(idx_value.as_deref()),
                    onclick: open_top,
                    Clover { class: "tips-clover", stem: false }
                    "Top sites"
                }
                a {
                    // Ours, not a page change: else the node shell's link interceptor
                    // turns it into a navigation that closes our WebSocket.
                    "data-freenet-no-intercept": "true",
                    class: "tips-link",
                    href: link::graph_hash("", idx_value.as_deref()),
                    onclick: open_graph,
                    GraphIcon {}
                    "Link graph"
                }
                {
                    let (class, text) = match connected() {
                        Some(true) => ("node-status up", "Connected"),
                        Some(false) => ("node-status down", "Disconnected"),
                        None => ("node-status connecting", "Connecting..."),
                    };
                    rsx! {
                        span { class, role: "status", title: "Connection to your Freenet node",
                            span { class: "node-dot", "aria-hidden": "true" }
                            "{text}"
                        }
                    }
                }
            }
            if settings_open() {
                Settings {
                    nsfw: show_nsfw(),
                    on_nsfw: move |on: bool| {
                        save_nsfw(settings::NSFW, if on { "1" } else { "0" }.into());
                        show_nsfw.set(on);
                        set_hash(
                            &if *help.peek() {
                                link::help_hash(trust.peek().hash_value().as_deref())
                            } else if *top_page.peek() {
                                link::top_hash(trust.peek().hash_value().as_deref())
                            } else if let Some(GraphAt(c)) = &*graph_page.peek() {
                                link::graph_hash(c, trust.peek().hash_value().as_deref())
                            } else if let Some(r) = &*reading.peek() {
                                link::read_hash(&query.peek(), r, trust.peek().hash_value().as_deref())
                            } else {
                                link::state_hash(
                                    &query.peek(),
                                    *page.peek(),
                                    *all_words.peek(),
                                    trust.peek().hash_value().as_deref(),
                                )
                            },
                            on,
                        );
                    },
                    trust: trust(),
                    status: status(),
                    problems: trust_problems(),
                    on_change: change_trust,
                    on_close: move |_| settings_open.set(false),
                    side: side(),
                    on_side: move |on: bool| {
                        side.set(on);
                        save_side(settings::SIDE, if on { "1" } else { "0" }.into());
                    },
                    llm: llm_summaries(),
                    on_llm: move |on: bool| {
                        llm_summaries.set(on);
                        save_llm(settings::LLM, if on { "1" } else { "0" }.into());
                    },
                    reports: crate::report::available().then(|| reports()),
                    on_reports: move |on: bool| {
                        reports.set(on);
                        crate::report::set_enabled(on);
                        save_reports(settings::REPORTS, if on { "1" } else { "0" }.into());
                    },
                    note: settings_note(),
                    on_export: move |_| {
                        let node = export_node.clone();
                        spawn(async move {
                            let r = node.setting(clover_settings::Request::Export).await;
                            settings_note.set(Some(match r {
                                Ok(clover_settings::Response::Exported { entries, history }) => {
                                    match download("clover-search-settings.json", &settings::export_file(&entries, &history)) {
                                        Ok(()) => format!(
                                            "Exported {} settings and {} searches.",
                                            entries.len(),
                                            history.len()
                                        ),
                                        Err(e) => format!("Export failed: {e}"),
                                    }
                                }
                                Ok(_) => "Export failed: unexpected answer".into(),
                                Err(e) => format!("Export failed: {e}"),
                            }));
                        });
                    },
                    on_import: move |text: String| {
                        let node = import_node.clone();
                        spawn(async move {
                            let (entries, imported) = match settings::import_file(&text) {
                                Ok(e) => e,
                                Err(e) => {
                                    settings_note.set(Some(format!("Import failed: {e}")));
                                    return;
                                }
                            };
                            let n = imported.len();
                            let req = clover_settings::Request::Import {
                                entries: entries.clone(),
                                history: imported,
                            };
                            settings_note.set(Some(match node.setting(req).await {
                                Ok(_) => {
                                    apply_settings(&entries, true);
                                    if let Ok(clover_settings::Response::History { items }) =
                                        node.setting(clover_settings::Request::HistoryGet).await
                                    {
                                        history.set(items);
                                    }
                                    format!("Imported {} settings and {n} searches.", entries.len())
                                }
                                Err(e) => format!("Import failed: {e}"),
                            }));
                        });
                    },
                }
            } else if !trust_problems.read().is_empty() {
                Problems { problems: trust_problems() }
            }
            main { id: "results",
                if help() {
                    Help {
                        manifest: builtin_manifest.clone(),
                        idx: trust.read().hash_value(),
                        run_query,
                        on_top: open_top,
                    }
                } else if top_page() {
                    TopSitesPage {
                        lists: top_shown,
                        bar: top_progress(),
                        names: names.clone(),
                        retry: move |_| top_lists.restart(),
                    }
                } else if let Some(GraphAt(centre)) = graph_page() {
                    GraphPage {
                        graph: graph_shown,
                        centre,
                        idx: idx_value.clone(),
                        bar: graph_progress(),
                        names: names.clone(),
                        on_centre: move |id: String| {
                            set_hash(
                                &link::graph_hash(&id, trust.peek().hash_value().as_deref()),
                                *show_nsfw.peek(),
                            );
                            graph_page.set(Some(GraphAt(id)));
                            if let Some(w) = web_sys::window() {
                                w.scroll_to_with_x_and_y(0.0, 0.0);
                            }
                        },
                        retry: move |_| graph_data.restart(),
                    }
                } else if let Some(r) = reading() {
                    {
                        // In a (one-item) list so the key counts: a new item remounts the
                        // reader and fetches again. A lone keyed component is reused with
                        // new props and kept the first item's fetch.
                        let reader_view = rsx! {
                            for r in std::iter::once(r) {
                            Reader {
                                key: "{r.contract}~{r.item}",
                                r,
                                query: q.clone(),
                                back: link::with_nsfw(
                                    &link::state_hash(&q, page(), all_words(), idx_value.as_deref()),
                                    show_nsfw(),
                                ),
                                on_back: move |e: MouseEvent| {
                                    e.prevent_default();
                                    set_hash(
                                        &link::state_hash(
                                            &query.peek(),
                                            *page.peek(),
                                            *all_words.peek(),
                                            trust.peek().hash_value().as_deref(),
                                        ),
                                        *show_nsfw.peek(),
                                    );
                                    reading.set(None);
                                },
                            }
                            }
                        };
                        if side() && !home {
                            // Results left, reader right; narrow windows show only the reader.
                            rsx! {
                                div { class: "split",
                                    div { class: "split-results", {results_view} }
                                    div { class: "split-reader", {reader_view} }
                                }
                            }
                        } else {
                            reader_view
                        }
                    }
                } else if !home {
                    {results_view}
                }
            }
            Footer {
                manifest: builtin_manifest,
                others: n_indexes - 1,
                help_href: link::help_hash(idx_value.as_deref()),
                on_help: open_help,
                top_href: link::top_hash(idx_value.as_deref()),
                on_top: open_top,
            }
            ReportDialog {}
        }
    }
}

/// A node linked to three others, each a circle.
#[component]
fn GraphIcon() -> Element {
    rsx! {
        svg { class: "tips-graph", view_box: "0 0 24 24", "aria-hidden": "true", "focusable": "false",
            g { stroke: "currentColor", stroke_width: "1.8", stroke_linecap: "round",
                line { x1: "12", y1: "13", x2: "5", y2: "5" }
                line { x1: "12", y1: "13", x2: "19", y2: "6" }
                line { x1: "12", y1: "13", x2: "12", y2: "21" }
            }
            g { fill: "currentColor",
                circle { cx: "12", cy: "13", r: "3.6" }
                circle { cx: "5", cy: "5", r: "2.6" }
                circle { cx: "19", cy: "6", r: "2.6" }
                circle { cx: "12", cy: "21", r: "2.4" }
            }
        }
    }
}

/// The contract the link graph page is centred on (`""`: its start).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct GraphAt(pub String);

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

/// The progress bar of the search under way (nothing when every chunk it needs is
/// cached). `names` are the indexes' names, in trust-list order.
///
/// `loading`: what is fetched, for the bar's accessible name (a search's if `None`).
#[component]
pub(crate) fn Progress(bar: Bar, names: Vec<String>, loading: Option<&'static str>) -> Element {
    if !bar.visible() {
        return rsx! {};
    }
    let label = bar.label(&names);
    let n = names.len();
    let title = match loading {
        Some(what) => what.to_owned(),
        None if n > 1 => format!("Searching {n} indexes"),
        None => "Searching".to_owned(),
    };
    rsx! {
        div { class: "status progress", role: "status", aria_live: "polite",
            Clover { class: "logo", stem: false }
            div { class: "progress-body",
                match bar.value() {
                    Some((done, planned)) => rsx! {
                        progress {
                            max: "{planned.max(1)}",
                            value: "{done}",
                            aria_label: "{title}",
                            aria_valuetext: "{label}",
                        }
                    },
                    // The plan is not known before the manifest: no value.
                    None => rsx! {
                        progress { aria_label: "{title}", aria_valuetext: "{label}" }
                    },
                }
                span { class: "progress-label", "{label}" }
            }
        }
    }
}

/// The autocomplete listbox. Always rendered (the input's `aria-controls`
/// names it), hidden while closed. Options are chosen by click; mousedown is
/// cancelled so the input keeps focus and the list isn't closed by its blur.
#[component]
fn HistoryList(
    items: Vec<String>,
    choose: EventHandler<String>,
    remove: EventHandler<String>,
    clear: EventHandler<MouseEvent>,
) -> Element {
    // Mousedown is cancelled throughout so the field keeps focus and the list stays.
    rsx! {
        div { class: "suggestions history", onmousedown: move |e| e.prevent_default(),
            h2 { class: "history-title", "Recent searches" }
            ul {
                for q in items.into_iter() {
                    li { key: "{q}",
                        button {
                            class: "history-query",
                            r#type: "button",
                            onclick: {
                                let q = q.clone();
                                move |_| choose.call(q.clone())
                            },
                            "{q}"
                        }
                        button {
                            class: "history-remove",
                            r#type: "button",
                            title: "Remove from history",
                            aria_label: "Remove “{q}” from history",
                            onclick: {
                                let q = q.clone();
                                move |_| remove.call(q.clone())
                            },
                            "×"
                        }
                    }
                }
            }
            div { class: "history-foot",
                small { "Search history is local to your node" }
                button { class: "link-button", r#type: "button", onclick: move |e| clear.call(e), "Clear history" }
            }
        }
    }
}

/// The saved settings and search history. When the current delegate holds nothing,
/// the newest earlier generation that holds something is copied into it, once
/// (as River does, `settings::LEGACY_DELEGATES`).
async fn load_settings(node: &Node) -> Result<(clover_settings::Entries, Vec<String>), String> {
    use clover_settings::{Request, Response};
    let (entries, history) = match node.setting(Request::Export).await? {
        Response::Exported { entries, history } => (entries, history),
        r => return Err(format!("unexpected answer {r:?}")),
    };
    if !entries.is_empty() || !history.is_empty() {
        return Ok((entries, history));
    }
    let mut found = (entries, history);
    for key in settings::legacy_keys() {
        match node.legacy_setting(&key, Request::Export).await {
            Ok(Response::Exported { entries, history })
                if !entries.is_empty() || !history.is_empty() =>
            {
                node.setting(Request::Import {
                    entries: entries.clone(),
                    history: history.clone(),
                })
                .await?;
                web_sys::console::info_1(
                    &format!(
                        "settings: copied {} settings and {} searches from delegate {key}",
                        entries.len(),
                        history.len()
                    )
                    .into(),
                );
                found = (entries, history);
                break;
            }
            Ok(_) => {}
            // Not on this node (never used, or removed): nothing to copy.
            Err(e) => web_sys::console::info_1(&format!("settings: delegate {key}: {e}").into()),
        }
    }
    // Not empty any more: the search is not repeated.
    node.setting(Request::Set {
        key: settings::MIGRATED.into(),
        value: Some("1".into()),
    })
    .await?;
    Ok(found)
}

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

/// Every index failed: `(index name, error)`.
#[component]
fn Failure(errors: Vec<(String, SearchError)>, retry: EventHandler<MouseEvent>) -> Element {
    rsx! {
        div { class: "error", role: "alert",
            h2 { "Search failed" }
            if let [(_, error)] = &errors[..] {
                p { "{error}" }
            } else {
                for (name, error) in errors.iter() {
                    p { key: "{name}", strong { "{name}: " } "{error}" }
                }
            }
            button { class: "button", onclick: move |e| retry.call(e), "Try again" }
        }
    }
}

/// `names` are the indexes' names in trust-list order; `idx` the trust list's
/// hash value (for the page links); `on_page` shows another page.
#[component]
fn Results(
    search: Search,
    query: String,
    names: Vec<String>,
    idx: Option<String>,
    all: bool,
    on_page: EventHandler<usize>,
    on_all_words: EventHandler<MouseEvent>,
) -> Element {
    let now = js_sys::Date::now() as u64;
    let parsed = parse_query(&query);
    let no_words = tokenize_query(&parsed.text).is_empty();
    let (unknown, valid) = search.unknown_types();
    let count = search.hits.len();
    let total = search.total;
    // An inexact total is an upper bound (the documents of the words' lists).
    let up_to = if search.total_exact { "" } else { "up to " };
    let count_text = match (total, search.pages) {
        (1, _) => format!("{up_to}1 result"),
        (t, 1) => format!("{up_to}{t} results"),
        (t, pages) => format!("{up_to}{t} results · page {} of {pages}", search.page),
    };
    let words = search.words.clone();
    let several = names.len() > 1;
    rsx! {
        for r in search.indexes.iter() {
            match &r.result {
                // Indexes are independent: one failing doesn't fail the search.
                Err(e) => rsx! {
                    div { key: "{r.publisher.vk_base58()}", class: "notice index-error", role: "alert",
                        strong { "Index “{r.publisher.name()}” failed. " }
                        "Its results are missing: {e}"
                    }
                },
                Ok(_) => rsx! {},
            }
        }
        if search.approximate {
            div { class: "notice", role: "status",
                strong { "Order approximate. " }
                "These rows come from the first postings of your words; more are being read, and the order of this page may still change."
            }
        }
        if !unknown.is_empty() {
            div { class: "notice index-error", role: "alert",
                strong {
                    {format!("Unknown type{} ", if unknown.len() == 1 { "" } else { "s" })}
                    {unknown.iter().map(|t| format!("“{t}”")).collect::<Vec<_>>().join(", ")}
                    ". "
                }
                "Valid types: "
                {valid.join(", ")}
                "."
            }
        }
        if count == 0 {
            p { class: "empty", role: "status",
                if no_words && parsed.include.is_empty() && parsed.has_types() {
                    "A -type: filter only leaves types out. Add words, or a type: to list."
                } else if no_words && parsed.include.is_empty() {
                    "“{query}” has no searchable words. Try letters or numbers."
                } else if no_words {
                    "Nothing of that type in the index."
                } else {
                    "No results for “{query}”."
                }
            }
        } else {
            h2 { class: "result-count", "{count_text}" }
            ol { class: "results", start: "{(search.page - 1) * crate::engine::RESULTS + 1}",
                for hit in search.hits {
                    ResultItem {
                        key: "{hit.key}",
                        found_by: if several { hit.found_by.iter().map(|&i| names[i].clone()).collect() } else { vec![] },
                        hit,
                        words: words.clone(),
                        now,
                        query: query.clone(),
                        idx: idx.clone(),
                    }
                }
            }
            if let (Some(prefix), 1..) = (&search.prefix, search.more_completions) {
                p { class: "all-words",
                    button {
                        class: "link-button",
                        r#type: "button",
                        onclick: move |e| on_all_words.call(e),
                        "Show all words starting with “{prefix}”"
                    }
                    " — only the {EXPAND_TOP} most frequent of them were searched; {search.more_completions} more are left out."
                }
            }
            Pager { page: search.page, pages: search.pages, query, idx, all, on_page }
        }
    }
}

/// The page links under the results: Prev, the page numbers (with ellipses
/// for long ranges), Next. Nothing for a single page.
#[component]
fn Pager(
    page: usize,
    pages: usize,
    query: String,
    idx: Option<String>,
    all: bool,
    on_page: EventHandler<usize>,
) -> Element {
    let items = page_items(page, pages);
    if items.is_empty() {
        return rsx! {};
    }
    let href = |p: usize| link::state_hash(&query, p, all, idx.as_deref());
    let step = |p: usize, label: &'static str, rel: &'static str, enabled: bool| {
        if enabled {
            rsx! {
                a {
                    // Ours, not a page change: else the node shell's link interceptor
                    // turns it into a navigation that closes our WebSocket.
                    "data-freenet-no-intercept": "true",
                    href: href(p),
                    rel,
                    onclick: move |e: MouseEvent| {
                        e.prevent_default();
                        on_page.call(p);
                    },
                    "{label}"
                }
            }
        } else {
            rsx! { span { class: "disabled", aria_disabled: "true", "{label}" } }
        }
    };
    rsx! {
        nav { class: "pager", aria_label: "Pagination",
            ul {
                li { {step(page.saturating_sub(1), "‹ Prev", "prev", page > 1)} }
                for (i, item) in items.into_iter().enumerate() {
                    li { key: "{i}",
                        match item {
                            Some(p) if p == page => rsx! {
                                span { class: "current", aria_current: "page", "{p}" }
                            },
                            Some(p) => rsx! {
                                a {
                                    // Ours, not a page change: else the node shell's link interceptor
                                    // turns it into a navigation that closes our WebSocket.
                                    "data-freenet-no-intercept": "true",
                                    href: href(p),
                                    aria_label: "Page {p}",
                                    onclick: move |e: MouseEvent| {
                                        e.prevent_default();
                                        on_page.call(p);
                                    },
                                    "{p}"
                                }
                            },
                            None => rsx! { span { class: "gap", "aria-hidden": "true", "…" } },
                        }
                    }
                }
                li { {step(page + 1, "Next ›", "next", page < pages)} }
            }
        }
    }
}

/// `found_by`: the names of the indexes that found it, empty if only one
/// index is searched; `words`: the query words to highlight in the passage.
/// A media preview's state: the blurred placeholder until clicked, then the file.
#[derive(Clone, PartialEq)]
enum Load {
    Idle,
    Loading,
    Shown(String),
    Failed(String),
}

/// `bytes` as a `blob:` URL of type `mime` (the node's CSP allows `blob:` images).
fn object_url(bytes: &[u8], mime: &str) -> Result<String, String> {
    let parts = js_sys::Array::of1(&js_sys::Uint8Array::from(bytes));
    let opts = web_sys::BlobPropertyBag::new();
    opts.set_type(mime);
    let blob = web_sys::Blob::new_with_u8_array_sequence_and_options(&parts, &opts)
        .map_err(|e| format!("{e:?}"))?;
    web_sys::Url::create_object_url_with_blob(&blob).map_err(|e| format!("{e:?}"))
}

/// Authors' names by key, from the indexes (DESIGN §6 "Author names").
/// Whether results show the LLM's titles and descriptions.
#[derive(Clone, Copy)]
pub(crate) struct LlmSummaries(Signal<bool>);

#[derive(Clone, Copy)]
pub(crate) struct Names(Resource<Rc<HashMap<String, String>>>);

impl Names {
    /// `author`'s name, else the start of their key.
    fn label(&self, author: &str) -> String {
        match self.0.read().as_ref().and_then(|n| n.get(author)) {
            Some(name) => name.clone(),
            None => author_key_label(author),
        }
    }
}

/// An unnamed author: the start of their key.
fn author_key_label(author: &str) -> String {
    if author.chars().count() > 12 {
        format!("{}…", author.chars().take(8).collect::<String>())
    } else {
        author.to_owned()
    }
}

/// An image result's or post's preview: its BlurHash, blurred, until the user clicks to
/// fetch the image from their node (nothing is fetched before; NSFW ones too).
// ponytail: blob URLs are never revoked; a page holds few, add revoking on drop if not.
///
/// `url`, when set, is shown instead of fetching `preview.contract` (a `data:` image). An
/// empty `preview.mime` is sniffed from the state.
#[component]
pub(crate) fn MediaPreview(
    preview: Preview,
    title: String,
    #[props(default)] url: Option<String>,
) -> Element {
    let node = use_context::<Rc<Node>>();
    let mut load = use_signal(|| Load::Idle);
    let mut expanded = use_signal(|| false);
    let (w, h) = preview::box_size(preview.width, preview.height);
    let cells = preview::cells(&preview.blurhash);
    let (contract, mime) = (preview.contract.clone(), preview.mime.clone());
    let file = preview.file.clone();
    let fetch = move |_| {
        if matches!(*load.peek(), Load::Loading | Load::Shown(_)) {
            return;
        }
        if let Some(url) = &url {
            load.set(Load::Shown(url.clone()));
            return;
        }
        // A file inside a web container (Pixie): the node serves it at its own URL.
        if let Some(file) = &file {
            load.set(Load::Shown(format!("/v1/contract/web/{contract}/{file}")));
            return;
        }
        load.set(Load::Loading);
        let (node, contract, mime) = (node.clone(), contract.clone(), mime.clone());
        spawn(async move {
            let result = async {
                let id = ContractInstanceId::from_str(&contract).map_err(|e| e.to_string())?;
                let bytes = node.get("image", id).await?;
                if mime.is_empty() {
                    let (bytes, mime) =
                        clover_extract::media::image(&bytes).ok_or("not an image")?;
                    return object_url(&bytes, &mime);
                }
                object_url(&bytes, &mime)
            }
            .await;
            load.set(match result {
                Ok(url) => Load::Shown(url),
                Err(e) => Load::Failed(e),
            });
        });
    };
    let (cols, _) = preview::GRID;
    rsx! {
        div { class: "preview", style: "width: {w}px; height: {h}px;",
            match load() {
                Load::Shown(url) => rsx! {
                    button {
                        class: "preview-open",
                        r#type: "button",
                        title: "View full size",
                        onclick: move |_| expanded.set(true),
                        img { src: "{url}", alt: "{title}", width: "{w}", height: "{h}" }
                    }
                    if expanded() {
                        // Full-size view: a click anywhere or Escape closes it.
                        div {
                            class: "lightbox",
                            role: "dialog",
                            aria_modal: "true",
                            aria_label: "{title}",
                            tabindex: "-1",
                            onmounted: move |e| async move { _ = e.set_focus(true).await; },
                            onclick: move |_| expanded.set(false),
                            onkeydown: move |e| if e.key() == Key::Escape { expanded.set(false) },
                            img { src: "{url}", alt: "{title}" }
                        }
                    }
                },
                state => rsx! {
                    if let Some(cells) = cells {
                        div { class: "blur", style: "grid-template-columns: repeat({cols}, 1fr);", aria_hidden: "true",
                            for (i, c) in cells.into_iter().enumerate() {
                                span { key: "{i}", style: "background: rgb({c[0]}, {c[1]}, {c[2]});" }
                            }
                        }
                    }
                    button {
                        class: "preview-load",
                        r#type: "button",
                        title: "Fetch this image from your Freenet node",
                        onclick: fetch,
                        match state {
                            Load::Loading => "Loading…".to_owned(),
                            Load::Failed(e) => format!("Failed ({e}). Retry"),
                            _ => "Load image".to_owned(),
                        }
                    }
                },
            }
        }
    }
}

#[component]
fn ResultItem(
    hit: MergedHit,
    found_by: Vec<String>,
    words: Vec<String>,
    now: u64,
    query: String,
    idx: Option<String>,
) -> Element {
    let mut reading = use_context::<Signal<Option<ReadRef>>>();
    let mut graph_page = use_context::<Signal<Option<GraphAt>>>();
    let h = &hit.hit;
    let inputs = h.ranked.inputs;
    let kind = inputs.kind.name();
    let names = use_context::<Names>();
    let author_key = h.meta.as_ref().and_then(|m| m.author.clone());
    let author = author_key.as_deref().map(|a| names.label(a));
    let llm_on = use_context::<LlmSummaries>().0();
    let summary = h.meta.as_ref().and_then(|m| m.llm.as_ref());
    let llm_title = summary
        .map(|s| s.title.as_str())
        .or_else(|| h.ranked.display.as_ref()?.llm_title.as_deref())
        .filter(|t| llm_on && !t.trim().is_empty());
    let tags = summary.map(|s| s.tags.clone()).unwrap_or_default();
    let title = if let Some(t) = llm_title {
        t.to_owned()
    } else if !h.title().trim().is_empty() {
        h.title().to_owned()
    } else if let Some(author) = &author {
        format!("{} by {author}", capitalized(kind))
    } else {
        capitalized(kind)
    };
    let when = match (inputs.kind, inputs.ts) {
        (DocKind::Peep, Some(ts)) => Some(link::relative_time(ts, now)),
        _ => None,
    };
    // Once its block is read, about 300 chars of the best passage around its best
    // match (the whole passage on "expand"); before, the teaser from wave 1.
    let mut expanded = use_signal(|| false);
    let (snippet, cut): (Vec<(String, bool)>, bool) = match (&h.passage, &h.ranked.display) {
        _ if llm_on && summary.is_some_and(|s| !s.description.is_empty()) => (
            highlight(&summary.expect("checked").description, &words),
            false,
        ),
        (Some(p), _) => {
            let runs = highlight(p, &words);
            if expanded() {
                (runs, true)
            } else {
                snippet_window(&runs, SNIPPET_CHARS)
            }
        }
        (None, Some(d)) if h.meta.is_none() => (vec![(d.teaser.clone(), false)], false),
        _ => (vec![], false),
    };
    let snippet_id = {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        hit.key.hash(&mut hasher);
        format!("snippet-{:x}", hasher.finish())
    };
    let source = h.meta.as_ref().and_then(|m| m.source.clone());
    let media = h
        .meta
        .as_ref()
        .and_then(|m| m.preview.clone())
        .filter(|p| preview::is_image(&p.mime));
    let aliases = h
        .meta
        .as_ref()
        .map(|m| m.aliases.clone())
        .unwrap_or_default();
    // The contract the result is in: its reader's, else its link's.
    let contract = h
        .meta
        .as_ref()
        .and_then(|m| m.read.as_ref().map(|r| r.contract.clone()))
        .or_else(|| {
            let l = h.link()?.strip_prefix("freenet:")?;
            let id = l.split(['/', '?', '#']).next()?;
            (!id.is_empty()).then(|| id.to_owned())
        });
    let graph = contract.map(|c| (link::graph_hash(&c, idx.as_deref()), c));
    // What a report names: the result's link, else its reader's doc.
    let report_link = h
        .link()
        .filter(|l| clover_index::report::Target::parse(l).is_some())
        .map(str::to_owned)
        .or_else(|| {
            let r = h.meta.as_ref()?.read.as_ref()?;
            Some(format!("freenet:{}/{}", r.contract, r.item))
        });
    let read = h.meta.as_ref().and_then(|m| m.read.clone()).map(|r| {
        let href = link::read_hash(&query, &r, idx.as_deref());
        (r, href)
    });
    rsx! {
        li { class: "result",
            Clover { class: "bullet", stem: false }
            div { class: "result-body",
                ResultTitle { title: title.clone(), link: h.link().map(str::to_owned) }
                if let Some(p) = media {
                    MediaPreview { preview: p, title: title.clone() }
                }
                if !snippet.is_empty() {
                    p { class: "snippet", id: "{snippet_id}",
                        for (i, (text, hit)) in snippet.into_iter().enumerate() {
                            if hit {
                                mark { key: "{i}", "{text}" }
                            } else {
                                span { key: "{i}", "{text}" }
                            }
                        }
                    }
                    if cut {
                        button {
                            class: "link-button expand",
                            r#type: "button",
                            aria_expanded: "{expanded}",
                            aria_controls: "{snippet_id}",
                            onclick: move |_| expanded.toggle(),
                            if expanded() { "Show less" } else { "Show the whole passage" }
                        }
                    }
                }
                div { class: "meta",
                    span { class: "badge kind kind-{kind}", "{kind}" }
                    if h.ranked.inputs.nsfw {
                        span { class: "badge nsfw", title: "Marked not safe for work by its author", "NSFW" }
                    }
                    for tag in tags.iter() {
                        span { key: "tag-{tag}", class: "badge tag", title: "Tag (by an LLM)", "{tag}" }
                    }
                    if let (Some(author), Some(key)) = (&author, &author_key) {
                        span { title: "{key}", "by {author}" }
                    }
                    if let Some(when) = when {
                        span { "· {when}" }
                    }
                    for alias in aliases.iter() {
                        span { key: "{alias}", class: "badge alias", title: "FreeNames name", "{alias}" }
                    }
                    if let Some(source) = source {
                        SourceBadge { source }
                    }
                    for name in found_by.iter() {
                        span { key: "{name}", class: "badge index", title: "Found in this index", "{name}" }
                    }
                    if let Some((r, href)) = read {
                        a {
                            // Ours, not a page change: else the node shell's link interceptor
                            // turns it into a navigation that closes our WebSocket.
                            "data-freenet-no-intercept": "true",
                            class: "read-link",
                            href: "{href}",
                            title: "Fetch this from your node and read it here",
                            onclick: move |e| {
                                e.prevent_default();
                                let nsfw = current_hash().is_some_and(|h| link::hash_nsfw(&h));
                                set_hash(&href, nsfw);
                                reading.set(Some(r.clone()));
                                if let Some(w) = web_sys::window() {
                                    w.scroll_to_with_x_and_y(0.0, 0.0);
                                }
                            },
                            "Read"
                        }
                    }
                    if let Some((href, c)) = graph {
                        a {
                            // Ours, not a page change: else the node shell's link interceptor
                            // turns it into a navigation that closes our WebSocket.
                            "data-freenet-no-intercept": "true",
                            class: "read-link",
                            href: "{href}",
                            title: "What this contract links to and what links to it",
                            onclick: move |e| {
                                e.prevent_default();
                                let nsfw = current_hash().is_some_and(|h| link::hash_nsfw(&h));
                                set_hash(&href, nsfw);
                                reading.set(None);
                                graph_page.set(Some(GraphAt(c.clone())));
                                if let Some(w) = web_sys::window() {
                                    w.scroll_to_with_x_and_y(0.0, 0.0);
                                }
                            },
                            "Graph"
                        }
                    }
                    if let Some(link) = report_link {
                        ReportButton { link }
                    }
                }
            }
        }
    }
}

/// The reader (DESIGN §6 "Reader"): the doc's contract fetched from the node and read
/// with the crawler's extractors, the item and its replies shown in full with the
/// query's words highlighted.
/// Docs drawn per step of a whole contract in the reader.
const SHOWN_STEP: usize = 50;

#[component]
fn Reader(r: ReadRef, query: String, back: String, on_back: EventHandler<MouseEvent>) -> Element {
    let node = use_context::<Rc<Node>>();
    let mut whole = use_signal(|| false);
    // "Show everything" draws this many docs at first (a site can hold thousands).
    let mut limit = use_signal(|| SHOWN_STEP);
    // None while fetching, then the share of the decoding done.
    let mut decoded = use_signal(|| None::<f32>);
    let docs = {
        let r = r.clone();
        use_resource(move || {
            let (node, r) = (node.clone(), r.clone());
            async move {
                decoded.set(None);
                let id = ContractInstanceId::from_str(&r.contract).map_err(|e| e.to_string())?;
                let got = node.get_contract(id).await?;
                let (code_hash, params) = got.code.unwrap_or_default();
                decoded.set(Some(0.0));
                let job = worker::Job {
                    kind: r.kind.clone(),
                    contract: r.contract.clone(),
                    code_hash,
                    params,
                    item: r.item.clone(),
                };
                worker::read(job, got.state, move |p| decoded.set(Some(p))).await
            }
        })
    };
    let terms = tokenize_query(&clover_index::parse_query(&query).text);
    let body = match &*docs.read() {
        None => match decoded() {
            None => {
                rsx! { p { class: "reader-status", role: "status", "Fetching the contract from your node…" } }
            }
            Some(p) => rsx! {
                div { class: "status progress", role: "status", aria_live: "polite",
                    div { class: "progress-body",
                        progress {
                            max: "1000",
                            value: "{(p * 1000.0) as u32}",
                            aria_label: "Decoding the contract",
                        }
                        span { class: "progress-label", "Decoding the contract… {(p * 100.0) as u32} %" }
                    }
                }
            },
        },
        Some(Err(e)) => rsx! {
            p { class: "reader-status error", role: "alert", "Could not read it: {e}" }
            button { class: "link-button", r#type: "button", onclick: move |_| docs.clone().restart(), "Retry" }
        },
        Some(Ok(reading)) => {
            let all = &reading.docs;
            let item = clover_extract::read::thread(all, &r.item);
            let everything = whole() || item.is_empty();
            let shown: Vec<(&clover_extract::Doc, usize)> = if everything {
                all.iter().take(limit()).map(|d| (d, 0)).collect()
            } else {
                item.clone()
            };
            let hidden = if everything {
                all.len().saturating_sub(limit())
            } else {
                0
            };
            let more = all.len() > item.len();
            let toggle = if whole() {
                "Show only this item".to_owned()
            } else {
                format!("Show everything in this contract ({} items)", all.len())
            };
            rsx! {
                if item.is_empty() {
                    p { class: "reader-status",
                        if all.is_empty() { "Nothing readable in this contract." } else { "The contract no longer holds this item; here is everything it holds." }
                    }
                }
                for (i, (d, depth)) in shown.into_iter().enumerate() {
                    ReaderDoc {
                        key: "{i}-{d.item_key}",
                        doc: d.clone(),
                        terms: terms.clone(),
                        depth,
                        // The item opened, when it is a reply inside its thread.
                        focus: !whole() && i > 0 && d.item_key == r.item,
                        kind: r.kind.clone(),
                        query: query.clone(),
                        page: reading
                            .page
                            .clone()
                            .filter(|_| d.item_key == r.item)
                            .map(|h| (r.contract.clone(), h)),
                    }
                }
                if hidden > 0 {
                    button {
                        class: "link-button",
                        r#type: "button",
                        onclick: move |_| limit += SHOWN_STEP,
                        "Show {hidden.min(SHOWN_STEP)} more of {hidden}"
                    }
                }
                if more && !item.is_empty() {
                    button {
                        class: "link-button",
                        r#type: "button",
                        onclick: move |_| whole.toggle(),
                        "{toggle}"
                    }
                }
            }
        }
    };
    rsx! {
        article { class: "reader",
            div { class: "reader-top",
                a { "data-freenet-no-intercept": "true", class: "reader-back", href: "{back}", onclick: move |e| on_back.call(e), "← Back to results" }
                ReportButton { link: format!("freenet:{}/{}", r.contract, r.item) }
            }
            {body}
        }
    }
}

#[component]
fn ReaderDoc(
    doc: clover_extract::Doc,
    terms: Vec<String>,
    /// How deep in its thread (0: the item or the post it answers).
    depth: usize,
    focus: bool,
    /// The reader's contract kind (a repost shares a doc of the same app).
    kind: String,
    query: String,
    /// A website page: its contract and HTML.
    page: Option<(String, String)>,
) -> Element {
    let title = highlight(&doc.title, &terms);
    let names = use_context::<Names>();
    let preview = doc.preview.clone().map(|contract| Preview {
        contract,
        mime: String::new(),
        width: 0,
        height: 0,
        blurhash: String::new(),
        file: None,
    });
    let when = doc
        .ts
        .map(|ts| link::relative_time(ts, js_sys::Date::now() as u64));
    let open = link::resolve(&doc.link).ok();
    let mut reading = use_context::<Signal<Option<ReadRef>>>();
    // The shared doc of a repost (`<contract>/<item>`), opened in the reader.
    let shared = doc
        .repost_of
        .as_deref()
        .and_then(|s| s.split_once('/'))
        .map(|(c, item)| {
            let r = ReadRef {
                contract: c.to_owned(),
                kind: kind.clone(),
                item: item.to_owned(),
            };
            let idx = current_hash().and_then(|h| link::hash_param(&h, "idx").map(str::to_owned));
            (link::read_hash(&query, &r, idx.as_deref()), r)
        });
    // Everything it shows; its preview is the first of them (else on its own).
    let attachments: Vec<String> = if doc.attachments.is_empty() {
        vec![]
    } else {
        doc.attachments
            .iter()
            .map(|a| {
                if a.contains(':') {
                    a.clone()
                } else {
                    format!("freenet:{a}")
                }
            })
            .collect()
    };
    let class = match (depth, focus) {
        (0, _) => "reader-doc".to_owned(),
        (d, f) => format!(
            "reader-doc reply depth-{}{}",
            d.min(6),
            if f { " focus" } else { "" }
        ),
    };
    rsx! {
        section { class: "{class}",
            if !doc.title.trim().is_empty() {
                h2 {
                    for (i, (t, hit)) in title.into_iter().enumerate() {
                        if hit { mark { key: "{i}", "{t}" } } else { span { key: "{i}", "{t}" } }
                    }
                }
            }
            div { class: "meta",
                if doc.nsfw {
                    span { class: "badge nsfw", "NSFW" }
                }
                if let Some(a) = &doc.author {
                    span { title: "{a}", "by {names.label(a)}" }
                }
                if let Some(w) = when {
                    span { "· {w}" }
                }
                if let Some(t) = open {
                    a { href: "{t.href()}", target: "_blank", rel: "noopener", "Open in its app" }
                }
            }
            if let Some((href, r)) = shared {
                p { class: "reader-repost",
                    "Reposted: "
                    a {
                        // Ours, not a page change: else the node shell's link interceptor
                        // turns it into a navigation that closes our WebSocket.
                        "data-freenet-no-intercept": "true",
                        href: "{href}",
                        onclick: move |e| {
                            e.prevent_default();
                            let nsfw = current_hash().is_some_and(|h| link::hash_nsfw(&h));
                            set_hash(&href, nsfw);
                            reading.set(Some(r.clone()));
                        },
                        "read the shared post"
                    }
                }
            }
            if attachments.is_empty() {
                if let Some(p) = preview {
                    MediaPreview { preview: p, title: doc.title.clone() }
                }
            } else {
                div { class: "reader-attachments",
                    for (i, a) in attachments.into_iter().enumerate() {
                        div { key: "{i}", {rich::image(a, doc.title.clone())} }
                    }
                }
            }
            if let Some((contract, html)) = page {
                rich::PageView { contract, path: doc.item_key.clone(), html, terms: terms.clone(), title: doc.title.clone() }
            } else {
                rich::Markdown { text: doc.text.clone(), terms: terms.clone() }
            }
        }
    }
}

/// A result's title, linked to where it opens (on the local node for Freenet
/// links), with the link under it; an unopenable link is shown as an error.
#[component]
fn ResultTitle(title: String, link: Option<String>) -> Element {
    match link {
        Some(l) => match link::resolve(&l) {
            Ok(t) => rsx! {
                h2 {
                    a {
                        href: "{t.href()}",
                        target: "_blank",
                        rel: if matches!(t, Target::External(_)) { "noopener noreferrer" } else { "noopener" },
                        "{title}"
                    }
                }
                div { class: "url", "{l}" }
            },
            Err(e) => rsx! {
                h2 { "{title}" }
                div { class: "bad-link", "Can't open this result: {e}" }
            },
        },
        None => rsx! {
            h2 { "{title}" }
        },
    }
}

/// The source repository badge: a link for a repository URL, else the raw text.
#[component]
fn SourceBadge(source: String) -> Element {
    match link::source(&source) {
        Some((href, label)) => rsx! {
            a {
                class: "badge source",
                href,
                target: "_blank",
                rel: "noopener noreferrer",
                title: "Source repository",
                "source: {label}"
            }
        },
        None => rsx! {
            span { class: "badge alias", title: "Source (not a repository URL)", "source: {source}" }
        },
    }
}

/// The top sites page (`#top`): every index's list, under the index's name when
/// there are several (each ranks by its own link graph, so they are not merged).
/// `lists` is `None` while they are fetched.
#[component]
fn TopSitesPage(
    lists: Option<Vec<TopList>>,
    bar: Bar,
    names: Vec<String>,
    retry: EventHandler<MouseEvent>,
) -> Element {
    let several = names.len() > 1;
    let all_failed = lists
        .as_ref()
        .is_some_and(|l| !l.is_empty() && l.iter().all(|l| l.result.is_err()));
    rsx! {
        section { class: "top-sites", aria_labelledby: "top-title",
            h1 { id: "top-title", "Top sites" }
            p { class: "hint",
                "Websites on Freenet that the most other sites link to, directly or through linked sites."
            }
            match lists {
                None => rsx! {
                    Progress { bar, names, loading: Some("Loading the top sites") }
                },
                Some(lists) if all_failed => rsx! {
                    div { class: "error", role: "alert",
                        h2 { "Couldn't load the top sites" }
                        for l in lists.iter() {
                            if let Err(e) = &l.result {
                                p { key: "{l.publisher.vk_base58()}",
                                    if several {
                                        strong { "{l.publisher.name()}: " }
                                    }
                                    "{e}"
                                }
                            }
                        }
                        button { class: "button", onclick: move |e| retry.call(e), "Try again" }
                    }
                },
                Some(lists) => rsx! {
                    for l in lists.into_iter() {
                        div { key: "{l.publisher.vk_base58()}", class: "top-list",
                            if several {
                                h2 { class: "top-index", "{l.publisher.name()}" }
                            }
                            match l.result {
                                Err(e) => rsx! {
                                    div { class: "notice index-error", role: "alert",
                                        strong { "Couldn't load this index's top sites. " }
                                        "{e}"
                                    }
                                },
                                Ok(None) => rsx! {
                                    p { class: "empty", "This index was built before top sites existed." }
                                },
                                Ok(Some(t)) if t.sites.is_empty() => rsx! {
                                    p { class: "empty", "This index has no top sites." }
                                },
                                Ok(Some(t)) => rsx! {
                                    ol { class: "results",
                                        for (i, site) in t.sites.into_iter().enumerate() {
                                            TopSiteItem { key: "{site.id}", rank: i + 1, site }
                                        }
                                    }
                                },
                            }
                        }
                    }
                },
            }
        }
    }
}

/// One website of a top sites list, at `rank` (1-based).
#[component]
fn TopSiteItem(rank: usize, site: TopSite) -> Element {
    let title = if !site.title.trim().is_empty() {
        site.title.clone()
    } else {
        site.aliases
            .first()
            .cloned()
            .unwrap_or_else(|| "Website".to_owned())
    };
    let pages = match site.pages {
        1 => "1 page".to_owned(),
        n => format!("{n} pages"),
    };
    rsx! {
        li { class: "result top-site",
            span { class: "rank", "{rank}" }
            div { class: "result-body",
                ResultTitle { title, link: Some(site.link.clone()) }
                if !site.description.trim().is_empty() {
                    p { class: "snippet description", "{site.description}" }
                }
                div { class: "meta",
                    span { "{pages}" }
                    for alias in site.aliases.iter() {
                        span { key: "{alias}", class: "badge alias", title: "FreeNames name", "{alias}" }
                    }
                    if let Some(source) = site.source.clone() {
                        SourceBadge { source }
                    }
                }
            }
        }
    }
}

/// The index settings panel: the trust list, each index's status, and a form
/// to add a publisher. Every change goes to `on_change` (which keeps it in
/// the URL hash).
#[component]
fn Settings(
    nsfw: bool,
    on_nsfw: EventHandler<bool>,
    trust: TrustList,
    status: HashMap<[u8; 32], IndexStatus>,
    problems: Vec<String>,
    on_change: EventHandler<TrustList>,
    on_close: EventHandler<MouseEvent>,
    side: bool,
    on_side: EventHandler<bool>,
    llm: bool,
    on_llm: EventHandler<bool>,
    /// None when the UI was built without a relay.
    reports: Option<bool>,
    on_reports: EventHandler<bool>,
    note: Option<String>,
    on_export: EventHandler<MouseEvent>,
    on_import: EventHandler<String>,
) -> Element {
    let mut new_vk = use_signal(String::new);
    let mut new_label = use_signal(String::new);
    let mut error = use_signal(|| None::<String>);
    let add_trust = trust.clone();
    let add = move |e: FormEvent| {
        e.prevent_default();
        let mut t = add_trust.clone();
        let added = t.add(&new_vk.peek(), &new_label.peek());
        match added {
            Ok(()) => {
                error.set(None);
                new_vk.set(String::new());
                new_label.set(String::new());
                on_change.call(t);
            }
            Err(e) => error.set(Some(e)),
        }
    };
    rsx! {
        section { id: "settings", class: "settings", aria_labelledby: "settings-title",
            div { class: "settings-head",
                h2 { id: "settings-title", "Indexes searched" }
                button { class: "link-button", r#type: "button", onclick: move |e| on_close.call(e), "Close" }
            }
            label { class: "nsfw-setting",
                input {
                    r#type: "checkbox",
                    role: "switch",
                    checked: nsfw,
                    onchange: move |e: FormEvent| on_nsfw.call(e.checked()),
                }
                " Show NSFW results (posts their authors marked not safe for work)"
            }
            // Only offered where the window is wide enough for both (CSS).
            label { class: "side-setting",
                input {
                    r#type: "checkbox",
                    role: "switch",
                    checked: side,
                    onchange: move |e: FormEvent| on_side.call(e.checked()),
                }
                " Reader side by side with the results"
            }
            label { class: "llm-setting",
                input {
                    r#type: "checkbox",
                    role: "switch",
                    checked: llm,
                    onchange: move |e: FormEvent| on_llm.call(e.checked()),
                }
                " Show titles and descriptions written by an LLM"
            }
            if let Some(on) = reports {
                label { class: "reports-setting",
                    input {
                        r#type: "checkbox",
                        role: "switch",
                        checked: on,
                        onchange: move |e: FormEvent| on_reports.call(e.checked()),
                    }
                    " Send error reports (crashes and their messages, never your searches) to the clover-search developers"
                }
            }
            ReportIdentity {}
            div { class: "settings-io",
                span { class: "hint", "Settings are saved on your Freenet node. " }
                button { class: "link-button", r#type: "button", onclick: move |e| on_export.call(e), "Export" }
                " · "
                label { class: "link-button", r#for: "settings-import", "Import" }
                input {
                    id: "settings-import",
                    class: "visually-hidden",
                    r#type: "file",
                    accept: ".json,application/json",
                    onchange: move |e: FormEvent| async move {
                        if let Some(f) = e.files().into_iter().next() {
                            match f.read_string().await {
                                Ok(text) => on_import.call(text),
                                Err(err) => on_import.call(format!("unreadable file: {err}")),
                            }
                        }
                    },
                }
            }
            if let Some(n) = note {
                p { class: "hint", role: "status", "{n}" }
            }
            p { class: "hint",
                "Anyone can run a clover-search crawler and publish an index under their own key. "
                "Results from every index here are merged. The list is saved on your node and kept in the page address."
            }
            Problems { problems }
            ul { class: "index-list",
                for p in trust.all() {
                    IndexRow {
                        key: "{p.vk_base58()}",
                        builtin: trust.is_builtin(&p.vk),
                        status: status.get(&p.vk).cloned(),
                        on_remove: {
                            let trust = trust.clone();
                            let vk = p.vk;
                            move |_| {
                                let mut t = trust.clone();
                                t.remove(&vk);
                                on_change.call(t);
                            }
                        },
                        publisher: p,
                    }
                }
            }
            form { class: "add-index", onsubmit: add,
                label { r#for: "new-vk", class: "visually-hidden", "Publisher key" }
                input {
                    id: "new-vk",
                    class: "vk",
                    autocomplete: "off",
                    spellcheck: false,
                    placeholder: "Publisher key (base58)",
                    aria_invalid: if error.read().is_some() { "true" } else { "false" },
                    aria_describedby: "add-error",
                    value: "{new_vk}",
                    oninput: move |e| new_vk.set(e.value()),
                }
                label { r#for: "new-label", class: "visually-hidden", "Label (optional)" }
                input {
                    id: "new-label",
                    autocomplete: "off",
                    placeholder: "Label (optional)",
                    value: "{new_label}",
                    oninput: move |e| new_label.set(e.value()),
                }
                button { class: "button", r#type: "submit", "Add" }
            }
            p { id: "add-error", class: "field-error", role: "alert",
                if let Some(e) = error() { "Can't add this index: {e}." }
            }
        }
    }
}

#[component]
fn IndexRow(
    publisher: Publisher,
    builtin: bool,
    status: Option<IndexStatus>,
    on_remove: EventHandler<MouseEvent>,
) -> Element {
    let name = publisher.name();
    let vk = publisher.vk_base58();
    rsx! {
        li { class: "index-row",
            div { class: "index-name",
                strong { "{name}" }
                if builtin {
                    span { class: "badge index", "built in" }
                } else {
                    button {
                        class: "link-button",
                        r#type: "button",
                        aria_label: "Remove index {name}",
                        onclick: move |e| on_remove.call(e),
                        "Remove"
                    }
                }
            }
            code { class: "index-vk", "{vk}" }
            div { class: "index-status",
                match status {
                    None => rsx! { "Not searched yet." },
                    Some(s) => rsx! {
                        if let Some(m) = &s.manifest {
                            span { {manifest_line(m)} }
                        }
                        if let Some(e) = &s.error {
                            span { class: "field-error", " Last search failed: {e}" }
                        }
                    },
                }
            }
        }
    }
}

/// Trust-list entries in the URL hash that were skipped.
#[component]
fn Problems(problems: Vec<String>) -> Element {
    rsx! {
        for p in problems.iter() {
            div { key: "{p}", class: "notice index-error", role: "alert", "{p}" }
        }
    }
}

/// A small gear (the index settings toggle).
#[component]
fn Gear() -> Element {
    rsx! {
        svg {
            class: "gear",
            view_box: "0 0 24 24",
            fill: "none",
            stroke: "currentColor",
            stroke_width: "2",
            stroke_linecap: "round",
            "aria-hidden": "true",
            "focusable": "false",
            circle { cx: "12", cy: "12", r: "3" }
            circle { cx: "12", cy: "12", r: "7" }
            path { d: "M12 2v3M12 19v3M2 12h3M19 12h3M4.9 4.9l2.1 2.1M17 17l2.1 2.1M4.9 19.1L7 17M17 7l2.1-2.1" }
        }
    }
}

fn manifest_line(m: &Manifest) -> String {
    let built = js_sys::Date::new(&JsValue::from_f64(m.built_at as f64))
        .to_locale_string("default", &JsValue::UNDEFINED);
    format!(
        "Index generation {} · built {built} · {} documents",
        m.generation, m.n_docs
    )
}

/// `manifest`: the built-in index's; `others`: how many more are searched.
#[component]
fn Footer(
    manifest: Option<Manifest>,
    others: usize,
    help_href: String,
    on_help: EventHandler<MouseEvent>,
    top_href: String,
    on_top: EventHandler<MouseEvent>,
) -> Element {
    let vk = bs58::encode(PUBLISHER_VK).into_string();
    rsx! {
        footer {
            match manifest {
                Some(m) => rsx! { p { {manifest_line(&m)} } },
                None => rsx! { p { "The index manifest is fetched with your first search." } },
            }
            p { "Shards signed by " code { "{vk}" } }
            p {
                a { "data-freenet-no-intercept": "true", href: "{help_href}", onclick: move |e| on_help.call(e), "Search tips" }
                " · "
                a { "data-freenet-no-intercept": "true", href: "{top_href}", onclick: move |e| on_top.call(e), "Top sites" }
                " · "
                // a page of this site: the node's shell opens it (DESIGN §6 "Search SDK")
                a { href: "sdk.html", "Embed search on your site" }
                " · "
                a {
                    href: "https://github.com/free-network/clover-search",
                    target: "_blank",
                    rel: "noopener noreferrer",
                    "Source on GitHub"
                }
                if crate::report_dialog::available() {
                    " · "
                    ReportButton { link: String::new(), label: "Report content" }
                }
            }
            p {
                "Bug reports: "
                a {
                    href: "https://github.com/free-network/clover-search/issues",
                    target: "_blank",
                    rel: "noopener noreferrer",
                    "GitHub issues"
                }
                " or Freemail to "
                code { "656oPP4XWZiuGKr3QLCcWn61pJWeVDtVXjK27X446437" }
            }
            if others > 0 {
                p { {format!("Also searching {others} other index{}.", if others == 1 { "" } else { "es" })} }
            }
        }
    }
}

/// The active `type:` filters of the submitted query, as removable chips.
#[component]
fn TypeChips(query: String, on_change: EventHandler<String>) -> Element {
    let parsed = parse_query(&query);
    if !parsed.has_types() {
        return rsx! {};
    }
    let chips: Vec<(bool, String)> = parsed
        .include
        .iter()
        .map(|t| (false, t.clone()))
        .chain(parsed.exclude.iter().map(|t| (true, t.clone())))
        .collect();
    rsx! {
        ul { class: "chips", aria_label: "Type filters",
            for (negated, ty) in chips {
                {
                    let label = if negated { format!("not {ty}") } else { format!("type: {ty}") };
                    let q = query.clone();
                    rsx! {
                        li { key: "{negated}{ty}", class: if negated { "chip chip-not" } else { "chip" },
                            span { "{label}" }
                            button {
                                r#type: "button",
                                class: "chip-remove",
                                aria_label: "Remove filter {label}",
                                title: "Remove filter",
                                onclick: move |_| on_change.call(remove_type(&q, &ty, negated)),
                                "×"
                            }
                        }
                    }
                }
            }
        }
    }
}

/// An example query on the tips page: a link that runs it.
#[component]
fn Example(q: &'static str, idx: Option<String>, run_query: EventHandler<String>) -> Element {
    let href = link::state_hash(q, 1, false, idx.as_deref());
    rsx! {
        a {
            // Ours, not a page change: else the node shell's link interceptor
            // turns it into a navigation that closes our WebSocket.
            "data-freenet-no-intercept": "true",
            class: "example",
            href,
            onclick: move |e: MouseEvent| {
                e.prevent_default();
                run_query.call(q.to_owned());
            },
            code { "{q}" }
        }
    }
}

/// The search tips page (`#help`; the same text is `docs/search.md`). The
/// types come from the built-in index's manifest once it is loaded.
#[component]
fn Help(
    manifest: Option<Manifest>,
    idx: Option<String>,
    run_query: EventHandler<String>,
    on_top: EventHandler<MouseEvent>,
) -> Element {
    let ex_idx = idx.clone();
    let ex = move |q: &'static str| rsx! { Example { q, idx: ex_idx.clone(), run_query } };
    let kinds: Vec<&str> = DocKind::ALL.iter().map(|k| k.name()).collect();
    let apps: Vec<String> = match &manifest {
        Some(m) => known_types(m)
            .into_iter()
            .filter(|t| !kinds.contains(&t.as_str()))
            .collect(),
        None => BUILTIN_APPS.iter().map(|a| a.to_string()).collect(),
    };
    let kind_text = [
        (
            "page",
            "web pages, Delta pages, asocial works and playlists",
        ),
        ("peep", "Freebird peeps, asocial comments"),
        ("profile", "Freebird and asocial profiles"),
        ("room", "River rooms"),
        ("app", "records of an app's own contracts"),
    ];
    rsx! {
        article { class: "help", aria_labelledby: "help-title",
            h1 { id: "help-title", "Search tips" }
            p { class: "hint",
                "Click an example to run it. "
                "The same text is in the repository as "
                a {
                    href: "https://github.com/free-network/clover-search/blob/trunk/docs/search.md",
                    target: "_blank",
                    rel: "noopener noreferrer",
                    "docs/search.md"
                }
                "."
            }

            h2 { "Words" }
            ul {
                li { "Type words: " {ex("freenet search")} ". Results have all or some of them, and every doc with one of them is found: nothing is cut off, however common the word." }
                li {
                    "They are ranked by BM25 (rare words count more, a short doc more than a long one with the same matches), "
                    "times the doc's PageRank (contracts many others link to rank higher), and for peeps their freshness (a peep's score halves every 30 days)."
                }
                li { "Words are stemmed: " {ex("running")} " also finds “run” and “runs”. Case doesn't matter. A title match counts twice." }
                li { "Other scripts are matched as written; Chinese, Japanese and Korean one character at a time." }
            }

            h2 { "Unfinished words" }
            ul {
                li { "The last word is also matched as the start of a longer word: " {ex("freen")} " finds “freenet” and the other 8 most common words starting with “freen”, at half weight. This starts at 3 letters; a shorter last word is matched as typed (suggestions still show from 2)." }
                li { "When more words start with it, “Show all words starting with …” under the results searches every one of them (slower: it reads more of the index). A rarer word is still found by typing it in full." }
                li { "A space at the end finishes the word: “freen ” looks for “freen” only. Choosing a suggestion adds the space." }
            }

            h2 { "Suggestions" }
            ul {
                li { "After a short pause, the ten most common completions of the last word show under the box (the search uses the eight most common). They are stems, e.g. “librari”." }
                li { kbd { "↓" } " / " kbd { "↑" } " move, " kbd { "Enter" } " chooses (with nothing highlighted it searches what you typed), " kbd { "Esc" } " closes." }
            }

            h2 { "Filter by type" }
            ul {
                li { {ex("type:peep freenet")} " keeps peeps that match “freenet”; " {ex("-type:website freenet")} " leaves websites out." }
                li { "Several " code { "type:" } " are OR-ed: " {ex("type:peep type:room freenet")} ". A " code { "-type:" } " always wins: " {ex("type:asocial -type:peep")} "." }
                li { code { "type:" } " alone lists every doc of that type, best first: " {ex("type:asocial")} ", " {ex("type:room")} "." }
                li { "After " code { "type:" } " the suggestions list the types. Active filters show as chips under the box; × removes one." }
                li { "Images, videos, audio and PDFs have type " code { "image" } ", " code { "video" } ", " code { "audio" } ", " code { "pdf" } " (posts with an image too): " {ex("type:image cat")} ". Images show blurred; click one to fetch it from your node." }
                li { "Posts their authors mark not safe for work have type " code { "nsfw" } " and are hidden unless “Show NSFW results” is on in the settings (⚙), or you ask for " {ex("type:nsfw")} "." }
                li { "The filter applies to every doc the words find, however many pages match. An unknown type shows a notice with the valid ones." }
            }
            h3 { "What a doc is" }
            dl { class: "types",
                for (k, text) in kind_text {
                    div { key: "{k}",
                        dt { code { "{k}" } }
                        dd { "{text}" }
                    }
                }
            }
            h3 { "Where it comes from" }
            p { class: "type-list",
                for a in apps.iter() {
                    {
                        let q = format!("type:{a}");
                        let href = link::state_hash(&q, 1, false, idx.as_deref());
                        rsx! {
                            a {
                                // Ours, not a page change: else the node shell's link interceptor
                                // turns it into a navigation that closes our WebSocket.
                                "data-freenet-no-intercept": "true",
                                key: "{a}",
                                class: "example",
                                href,
                                onclick: move |e: MouseEvent| {
                                    e.prevent_default();
                                    run_query.call(q.clone());
                                },
                                code { "{a}" }
                            }
                            " "
                        }
                    }
                }
            }
            p { class: "hint",
                if manifest.is_some() {
                    "The apps of the built-in index. "
                } else {
                    "The built-in apps; the index's own list shows here after your first search. "
                }
                "An app's own contracts are named after the app: lowercase letters and digits, anything else becomes “-” (“My App” → my-app)."
            }

            h2 { "Pages" }
            ul {
                li { "Results come 20 to a page; the count above them says how many there are in all." }
                li { "Under the results: Prev, the page numbers (“…” for pages left out) and Next. The page is in the address (" code { "&p=2" } "), so a link to a page works. A new search starts on page 1." }
                li { "Turning a page fetches only that page's passages, plus more of your words' postings when its order needs them. The next page is fetched in the background while you read." }
            }

            h2 { "Several indexes" }
            ul {
                li { "Anyone can publish an index under their own key. Add one with the gear next to the search box: its key and an optional label." }
                li { "The list is kept in the page address (" code { "idx=" } "): bookmark or share the link to keep it." }
                li { "Every index is searched at once. Scores are scaled to each index's best, a doc found by several indexes is one result, and each result names the indexes that found it. Pages and the count are of this merged list; to merge, every result's link is fetched, so many results over several indexes take longer." }
                li { "An index that fails shows a notice; the others' results still show. Each index filters types with its own app list." }
            }

            h2 { "Top sites" }
            ul {
                li {
                    a {
                        // Ours, not a page change: else the node shell's link interceptor
                        // turns it into a navigation that closes our WebSocket.
                        "data-freenet-no-intercept": "true",
                        href: link::top_hash(idx.as_deref()),
                        onclick: move |e| on_top.call(e),
                        "Top sites"
                    }
                    " (next to Search tips, and in the footer) lists the 100 websites on Freenet that the most other sites link to, directly or through linked sites (their PageRank), best first."
                }
                li { "Each shows its title (opening on your own node), FreeNames names, the start of its main page, how many of its pages are indexed, and its source repository when known." }
                li { "With several indexes, each index's list is shown under its name. An index built before the list existed says so." }
            }

            h2 { "What is indexed" }
            ul {
                li { "Websites and web apps on Freenet, Freebird peeps and profiles, River rooms, Delta pages, asocial works, comments and profiles, and records of other apps' contracts." }
                li { "River: room names and descriptions only, never messages." }
                li { "Never private or encrypted content: nothing is decrypted." }
                li {
                    "Opt out with " code { "<meta name=\"robots\" content=\"noindex\">" } ", a root robots.txt with "
                    code { "Disallow: /" } ", or " code { "#noindex" } " in a Freebird bio."
                }
            }

            h2 { "Results" }
            ul {
                li { "Badges show the kind, the source repository when known, and FreeNames names pointing at the contract." }
                li { "Links open on your own Freenet node, Freenet share links (" code { "freenet.org/open#…" } ") too." }
                li { "The snippet is about 300 characters around the best match in the passage of the doc that matches your words best, with the words highlighted; “Show the whole passage” shows all of it. Until the passage arrives a result shows its title, link and the start of its text." }
                li { "“Order approximate”: the first rows show as soon as the first postings of your words arrive. While more are read the notice stays, and the order of the page may still change; then it is exact." }
                li { "“Up to N results”: the count is the number of documents in your words' lists until all of them have been read (some documents have several of your words, and filters leave some out)." }
            }

            h2 { "More" }
            ul {
                li {
                    a { href: "https://github.com/free-network/clover-search", target: "_blank", rel: "noopener noreferrer", "Source on GitHub" }
                }
                li {
                    a { href: "https://github.com/free-network/clover-search/blob/trunk/DESIGN.md", target: "_blank", rel: "noopener noreferrer", "DESIGN.md" }
                    ": ranking, index format and crawler."
                }
            }
        }
    }
}

fn capitalized(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default()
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

/// Save `text` as file `name` (the shell's sandbox allows downloads).
fn download(name: &str, text: &str) -> Result<(), String> {
    let url = object_url(text.as_bytes(), "application/json")?;
    let doc = web_sys::window()
        .and_then(|w| w.document())
        .ok_or("no document")?;
    let a: web_sys::HtmlElement = doc
        .create_element("a")
        .map_err(|e| format!("{e:?}"))?
        .unchecked_into();
    let _ = a.set_attribute("href", &url);
    let _ = a.set_attribute("download", name);
    a.click();
    let _ = web_sys::Url::revoke_object_url(&url);
    Ok(())
}

fn current_hash() -> Option<String> {
    web_sys::window()?.location().hash().ok()
}

/// Put `hash` in our own URL and, inside the node's shell, in the address bar
/// (the shell's `{__freenet_shell__, type: "hash"}` message).
fn set_hash(hash: &str, nsfw: bool) {
    let hash = &link::with_nsfw(hash, nsfw);
    let Some(window) = web_sys::window() else {
        return;
    };
    let _ = window.location().set_hash(hash);
    to_shell("hash", "hash", hash);
}

/// Tell the node's shell (our parent frame, if any) `{__freenet_shell__, type, field}`.
pub(crate) fn to_shell(kind: &str, field: &str, value: &str) {
    let Some(window) = web_sys::window() else {
        return;
    };
    if let Some(parent) = window.parent().ok().flatten()
        && !js_sys::Object::is(&parent, &window)
    {
        let msg = js_sys::Object::new();
        let _ = js_sys::Reflect::set(&msg, &"__freenet_shell__".into(), &JsValue::TRUE);
        let _ = js_sys::Reflect::set(&msg, &"type".into(), &kind.into());
        let _ = js_sys::Reflect::set(&msg, &field.into(), &value.into());
        // A sandboxed frame cannot know its parent's origin; the shell
        // checks the sender instead (as River does).
        let _ = parent.post_message(&msg, "*");
    }
}

/// Call `on_hash` with every new hash: our own `hashchange`, and the shell's
/// `{__freenet_shell__, type: "hash", hash}` messages from the parent frame.
fn listen_for_hash(on_hash: impl FnMut(String) + 'static) {
    let Some(window) = web_sys::window() else {
        return;
    };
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
    let shell =
        Closure::<dyn FnMut(web_sys::MessageEvent)>::new(move |e: web_sys::MessageEvent| {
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
            if let (true, true, Some(h)) =
                (is_shell, is_hash, get("hash").and_then(|v| v.as_string()))
            {
                on_hash.borrow_mut()(h);
            }
        });
    let _ = window.add_event_listener_with_callback("message", shell.as_ref().unchecked_ref());
    shell.forget();
}
