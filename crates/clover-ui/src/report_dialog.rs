//! Content reports in the page (DESIGN §14): the "Report" dialog, the anonymous key and
//! the Viso sign-in kept by the settings delegate, and delivery: sealed to the admin
//! and pushed into the reports inbox through our node. Offered only when the UI was
//! built with `CLOVER_REPORTS_ADDRESS`.

use std::cell::Cell;
use std::rc::Rc;

use clover_index::report::{Kind, MAX_NOTE};
use clover_settings::{Request, Response};
use dioxus::prelude::*;
use ed25519_dalek::SigningKey;
use freenet_stdlib::prelude::ContractKey;
use sealed_inbox::Address;

use crate::content_report::{self as cr, Pending, ReportSigner, Viso};
use crate::node::Node;
use crate::settings;

/// The sealed-inbox namespace the admin opens reports in.
const NAMESPACE: &str = "clover-search";

thread_local! {
    /// The inbox the pointer named, resolved once per page load.
    static INBOX: Cell<Option<ContractKey>> = const { Cell::new(None) };
}

/// Shared through the context.
#[derive(Clone, Copy)]
pub struct Reports {
    /// The dialog, open with this link (empty: the user types one).
    pub open: Signal<Option<String>>,
    pub viso: Signal<Option<Viso>>,
    /// Why the last Viso sign-in failed, shown in the dialog.
    pub sign_in_error: Signal<Option<String>>,
}

/// Built with a reports inbox: the UI offers reporting.
pub fn available() -> bool {
    crate::config::REPORTS_ADDRESS.is_some()
}

/// Provide [`Reports`] and load the signed-in persona; finish a sign-in Viso sent us
/// back from.
pub fn use_reports(node: Rc<Node>) -> Reports {
    let reports = use_context_provider(|| Reports {
        open: Signal::new(None),
        viso: Signal::new(None),
        sign_in_error: Signal::new(None),
    });
    use_hook(move || {
        if available() {
            spawn(start(node, reports));
        }
    });
    reports
}

async fn start(node: Rc<Node>, mut r: Reports) {
    if let Ok(Some(v)) = get(&node, settings::VISO).await
        && let Ok(v) = serde_json::from_str(&v)
    {
        r.viso.set(Some(v));
    }
    let Some(q) = page_url().map(|u| u.search_params()) else {
        return;
    };
    let answer = q.get("viso");
    if answer.is_none() {
        return;
    }
    clean_url();
    let pending: Option<Pending> = get(&node, settings::VISO_PENDING)
        .await
        .ok()
        .flatten()
        .and_then(|p| serde_json::from_str(&p).ok());
    let _ = set(&node, settings::VISO_PENDING, None).await;
    let result = match (answer.as_deref(), &pending) {
        (_, None) => Err("No Viso sign-in was started here.".to_owned()),
        (Some("ok"), Some(p)) => match cr::finish_sign_in(p, |k| q.get(k), now_ms()) {
            Ok(v) => match set(
                &node,
                settings::VISO,
                Some(serde_json::to_string(&v).expect("JSON")),
            )
            .await
            {
                Ok(()) => {
                    r.viso.set(Some(v));
                    Ok(())
                }
                Err(e) => Err(format!("The sign-in could not be saved on your node: {e}")),
            },
            Err(e) => Err(e),
        },
        _ => Err("The sign-in was cancelled in Viso.".to_owned()),
    };
    r.sign_in_error.set(result.err());
    // Back to the report the user left for Viso (and the outcome shown there).
    r.open
        .set(Some(pending.map(|p| p.link).unwrap_or_default()));
}

/// Start "Sign in with Viso": a fresh app key, kept on the node, then Viso's page.
async fn sign_in(node: Rc<Node>, link: String) -> Result<(), String> {
    let url = page_url().ok_or("cannot read the page's address")?;
    let app = SigningKey::from_bytes(&random()?);
    let challenge = cr::challenge(&app, &random()?);
    // The node's origin: the sandbox gives the page an opaque one of its own.
    let (origin, base) = (url.origin(), format!("{}{}", url.origin(), url.pathname()));
    let pending = Pending {
        challenge: challenge.clone(),
        app_secret: app.to_bytes(),
        base: base.clone(),
        link,
    };
    set(
        &node,
        settings::VISO_PENDING,
        Some(serde_json::to_string(&pending).expect("JSON")),
    )
    .await
    .map_err(|e| format!("could not save the sign-in on your node: {e}"))?;
    let target = cr::sign_in_url(&origin, &challenge, &base);
    let window = web_sys::window().ok_or("no window")?;
    let framed = window
        .parent()
        .ok()
        .flatten()
        .is_some_and(|p| !js_sys::Object::is(&p, &window));
    if framed {
        // Inside the node's shell, the shell navigates the whole tab.
        crate::app::to_shell("navigate", "href", &target);
    } else {
        window
            .location()
            .set_href(&target)
            .map_err(|_| "could not open Viso")?;
    }
    Ok(())
}

/// Forget the Viso persona.
pub fn sign_out(node: Rc<Node>, mut r: Reports) {
    r.viso.set(None);
    spawn(async move {
        if let Err(e) = set(&node, settings::VISO, None).await {
            web_sys::console::warn_1(&format!("sign-out: {e}").into());
        }
    });
}

/// Build, sign, seal and push one report.
async fn send(
    node: &Node,
    kind: Kind,
    link: &str,
    note: &str,
    viso: Option<Viso>,
) -> Result<(), String> {
    let body = cr::body(kind, link, note, now_ms() / 1000)?;
    let report = match &viso {
        Some(v) => cr::sign(body, ReportSigner::Viso(v)),
        None => cr::sign(body, ReportSigner::Anonymous(&anonymous_key(node).await?)),
    };
    let text = crate::config::REPORTS_ADDRESS.ok_or("this build has no reports inbox")?;
    let address =
        Address::parse(NAMESPACE, text).map_err(|e| format!("CLOVER_REPORTS_ADDRESS: {e}"))?;
    let inbox = match INBOX.get() {
        Some(k) => k,
        None => {
            let pointer = node
                .get_state(address.pointer_id())
                .await
                .map_err(|e| format!("could not find the reports inbox: {e}"))?;
            let k = address.inbox_key(&pointer)?;
            INBOX.set(Some(k));
            k
        }
    };
    // A node refuses an UPDATE of a contract it doesn't hold yet (and starts fetching
    // it): GET it first, then retry while it arrives. Retrying is safe: the inbox keeps
    // reports by content hash, so a second push of the same report changes nothing.
    let _ = node.get_state(*inbox.id()).await;
    let delta = address.push(&report.encode())?;
    let mut tries = 0;
    loop {
        match node.update(inbox, delta.clone()).await {
            Err(e) if tries < UPDATE_RETRIES && e.contains("missing contract") => {
                tries += 1;
                crate::node::sleep(3_000).await;
            }
            done => return done,
        }
    }
}

/// UPDATE retries while our node fetches the inbox (about 5 s on a healthy network).
const UPDATE_RETRIES: u32 = 5;

/// The anonymous key, made and saved on first use.
async fn anonymous_key(node: &Node) -> Result<[u8; 32], String> {
    if let Some(k) = stored_key(node).await? {
        return Ok(k);
    }
    let k = random()?;
    set(node, settings::REPORT_KEY, Some(cr::hex(&k)))
        .await
        .map_err(|e| format!("could not save your reporting key on your node: {e}"))?;
    Ok(k)
}

async fn stored_key(node: &Node) -> Result<Option<[u8; 32]>, String> {
    Ok(get(node, settings::REPORT_KEY)
        .await?
        .and_then(|h| cr::unhex(&h)?.try_into().ok()))
}

async fn get(node: &Node, key: &str) -> Result<Option<String>, String> {
    match node.setting(Request::Get { key: key.into() }).await? {
        Response::Value { value, .. } => Ok(value),
        r => Err(format!("unexpected answer {r:?}")),
    }
}

async fn set(node: &Node, key: &str, value: Option<String>) -> Result<(), String> {
    node.setting(Request::Set {
        key: key.into(),
        value,
    })
    .await
    .map(drop)
}

fn random<const N: usize>() -> Result<[u8; N], String> {
    let mut b = [0; N];
    getrandom::fill(&mut b).map_err(|e| format!("no randomness: {e}"))?;
    Ok(b)
}

fn now_ms() -> u64 {
    js_sys::Date::now() as u64
}

fn page_url() -> Option<web_sys::Url> {
    web_sys::Url::new(&web_sys::window()?.location().href().ok()?).ok()
}

/// Drop Viso's answer from our address (the rest stays, e.g. the shell's `__sandbox`).
fn clean_url() {
    let (Some(url), Some(window)) = (page_url(), web_sys::window()) else {
        return;
    };
    for k in ["viso", "pk", "sig", "challenge", "ts"] {
        url.search_params().delete(k);
    }
    if let Ok(h) = window.history() {
        let _ = h.replace_state_with_url(&wasm_bindgen::JsValue::NULL, "", Some(&url.href()));
    }
}

/// A small "Report" action that opens the dialog with `link`.
#[component]
pub fn ReportButton(link: String, #[props(default = "Report")] label: &'static str) -> Element {
    let Some(mut r) = try_use_context::<Reports>() else {
        return rsx! {};
    };
    if !available() {
        return rsx! {};
    }
    rsx! {
        button {
            class: "link-button report-link",
            r#type: "button",
            title: "Report this to the index's moderators",
            "aria-haspopup": "dialog",
            onclick: move |_| r.open.set(Some(link.clone())),
            "{label}"
        }
    }
}

#[derive(Clone, PartialEq)]
enum Sending {
    Idle,
    Busy,
    Sent,
    Failed(String),
}

/// The report dialog, while [`Reports::open`] holds a link.
#[component]
pub fn ReportDialog() -> Element {
    let r = use_context::<Reports>();
    let Some(initial) = r.open.cloned() else {
        return rsx! {};
    };
    rsx! { Dialog { key: "{initial}", initial } }
}

#[component]
fn Dialog(initial: String) -> Element {
    let node = use_context::<Rc<Node>>();
    let mut r = use_context::<Reports>();
    let mut link = use_signal(|| initial.clone());
    let mut kind = use_signal(|| None::<Kind>);
    let mut note = use_signal(String::new);
    let mut sending = use_signal(|| Sending::Idle);
    let focus_link = initial.is_empty();
    let mut close = move || {
        r.open.set(None);
        r.sign_in_error.set(None);
    };
    // The anonymous key's fingerprint, once known (it is made on the first report).
    let key_node = node.clone();
    let mut fingerprint = use_resource(move || {
        let node = key_node.clone();
        async move {
            stored_key(&node)
                .await
                .ok()
                .flatten()
                .map(|k| cr::fingerprint(&k))
        }
    });
    let send_node = node.clone();
    let submit = move |e: FormEvent| {
        e.prevent_default();
        if matches!(*sending.peek(), Sending::Busy | Sending::Sent) {
            return;
        }
        let Some(k) = *kind.peek() else {
            sending.set(Sending::Failed("Choose what is wrong with it.".into()));
            return;
        };
        sending.set(Sending::Busy);
        let (node, link, note, viso) = (
            send_node.clone(),
            link.peek().clone(),
            note.peek().clone(),
            r.viso.peek().clone(),
        );
        spawn(async move {
            sending.set(match send(&node, k, &link, &note, viso).await {
                Ok(()) => {
                    // The first report made the key.
                    fingerprint.restart();
                    Sending::Sent
                }
                Err(e) => Sending::Failed(e),
            });
        });
    };
    let sign_in_node = node.clone();
    let busy = sending() == Sending::Busy;
    let sent = sending() == Sending::Sent;
    let note_len = note.read().chars().count();
    rsx! {
        div { class: "report-backdrop", onclick: move |_| close() }
        div {
            class: "settings report-dialog",
            role: "dialog",
            // Focusable, so Esc reaches it after a click on its background.
            tabindex: "-1",
            aria_modal: "true",
            aria_labelledby: "report-title",
            onkeydown: move |e: KeyboardEvent| {
                if e.key() == Key::Escape {
                    close();
                }
            },
            div { class: "settings-head",
                h2 { id: "report-title", "Report content" }
                button { class: "link-button", r#type: "button", onclick: move |_| close(), "Close" }
            }
            form { onsubmit: submit,
                label { class: "report-label", r#for: "report-link", "Link" }
                input {
                    id: "report-link",
                    class: "report-field mono",
                    autocomplete: "off",
                    spellcheck: false,
                    placeholder: "freenet:… or a contract id",
                    readonly: sent,
                    value: "{link}",
                    oninput: move |e| link.set(e.value()),
                    onmounted: move |e| async move {
                        if focus_link {
                            let _ = e.set_focus(true).await;
                        }
                    },
                }
                p { class: "hint", "A post, a page, a media file or a whole contract (its id)." }
                fieldset { class: "report-kind", disabled: sent,
                    legend { class: "report-label", "What is wrong with it?" }
                    label {
                        input {
                            r#type: "radio",
                            name: "report-kind",
                            checked: kind() == Some(Kind::Nsfw),
                            onchange: move |_| kind.set(Some(Kind::Nsfw)),
                            onmounted: move |e| async move {
                                if !link.peek().is_empty() {
                                    let _ = e.set_focus(true).await;
                                }
                            },
                        }
                        " Should be flagged NSFW"
                    }
                    label {
                        input {
                            r#type: "radio",
                            name: "report-kind",
                            aria_describedby: "csam-help",
                            checked: kind() == Some(Kind::Csam),
                            onchange: move |_| kind.set(Some(Kind::Csam)),
                        }
                        " Child sexual abuse material (CSAM)"
                    }
                    p { id: "csam-help", class: "hint report-csam",
                        "Don't open or share the material. Reports are reviewed; we don't load reported media."
                    }
                }
                label { class: "report-label", r#for: "report-note", "Note (optional)" }
                textarea {
                    id: "report-note",
                    class: "report-field",
                    rows: "3",
                    maxlength: "{MAX_NOTE}",
                    readonly: sent,
                    value: "{note}",
                    oninput: move |e| note.set(e.value()),
                }
                if note_len > MAX_NOTE * 9 / 10 {
                    p { class: "hint", "{note_len} / {MAX_NOTE}" }
                }
                div { class: "report-who",
                    match r.viso.cloned() {
                        Some(v) => rsx! {
                            p { "Report as Viso persona " code { "{v.short()}…" } }
                        },
                        None => rsx! {
                            p {
                                "Anonymous report"
                                if let Some(Some(f)) = fingerprint.cloned() {
                                    " (key " code { "{f}" } ")"
                                }
                                ". "
                                button {
                                    class: "link-button",
                                    r#type: "button",
                                    disabled: busy,
                                    onclick: move |_| {
                                        let (node, link) = (sign_in_node.clone(), link.peek().clone());
                                        spawn(async move {
                                            if let Err(e) = sign_in(node, link).await {
                                                r.sign_in_error.set(Some(e));
                                            }
                                        });
                                    },
                                    "Sign in with Viso"
                                }
                            }
                            p { class: "hint", "Reports from a verified Viso persona are reviewed first." }
                        },
                    }
                    if let Some(e) = r.sign_in_error.cloned() {
                        p { class: "field-error", role: "alert", "Viso sign-in: {e}" }
                    }
                }
                match sending() {
                    Sending::Failed(e) => rsx! { p { class: "field-error", role: "alert", "Not sent: {e}" } },
                    Sending::Sent => rsx! {
                        p { class: "report-sent", role: "status", "Thank you, your report was sent. It is reviewed before anything changes." }
                    },
                    _ => rsx! {},
                }
                div { class: "report-actions",
                    if sent {
                        button { class: "button", r#type: "button", onclick: move |_| close(), "Done" }
                    } else {
                        button {
                            class: "button",
                            r#type: "submit",
                            disabled: busy,
                            aria_busy: "{busy}",
                            if busy { "Sending…" } else { "Send report" }
                        }
                    }
                }
            }
        }
    }
}

/// The settings' line about the Viso persona reports are sent as.
#[component]
pub fn ReportIdentity() -> Element {
    let node = use_context::<Rc<Node>>();
    let r = use_context::<Reports>();
    let Some(v) = r.viso.cloned() else {
        return rsx! {};
    };
    rsx! {
        p { class: "report-identity",
            "Content reports are sent as Viso persona "
            code { "{v.short()}…" }
            ". "
            button {
                class: "link-button",
                r#type: "button",
                onclick: move |_| sign_out(node.clone(), r),
                "Sign out"
            }
        }
    }
}
