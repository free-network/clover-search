//! The reader's decoding off the main thread (user request 2026-12-02): a module Web
//! Worker runs this same wasm, whose `main` serves reader jobs there instead of
//! launching the UI. Big web archives take seconds to decode; the page stays
//! responsive and shows the worker's progress.
//!
//! The worker imports the UI's wasm-bindgen module by its absolute URL (the node sends
//! `Access-Control-Allow-Origin: *`) and passes the wasm's absolute URL: the module's own
//! start-up fetch uses a node-relative path, which does not resolve in a blob worker
//! (it fails, harmlessly, before ours).

use std::cell::RefCell;
use std::rc::Rc;

use clover_extract::read::Reading;
use futures::channel::oneshot;
use serde::{Deserialize, Serialize};
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;

/// What to read.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    pub kind: String,
    pub contract: String,
    pub code_hash: String,
    pub params: Vec<u8>,
    pub item: String,
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Progress(f32),
    Done(Result<Reading, String>),
}

/// Whether this wasm runs in a worker.
pub fn is_worker() -> bool {
    js_sys::global().is_instance_of::<web_sys::DedicatedWorkerGlobalScope>()
}

fn run(job: &Job, state: &[u8], progress: &mut dyn FnMut(f32)) -> Result<Reading, String> {
    clover_extract::read::read_item(
        &job.kind,
        &job.contract,
        &job.code_hash,
        state,
        &job.params,
        &job.item,
        progress,
    )
    .map_err(|e| format!("{e:#}"))
}

/// In the worker: answer every job message (`[job JSON, state bytes]`).
pub fn serve() {
    let scope: web_sys::DedicatedWorkerGlobalScope = js_sys::global().unchecked_into();
    let post = {
        let scope = scope.clone();
        move |r: &Reply| {
            let json = serde_json::to_string(r).expect("a reply serializes");
            let _ = scope.post_message(&JsValue::from_str(&json));
        }
    };
    let on = Closure::<dyn FnMut(web_sys::MessageEvent)>::new(move |e: web_sys::MessageEvent| {
        let msg: js_sys::Array = e.data().unchecked_into();
        let result = serde_json::from_str::<Job>(&msg.get(0).as_string().unwrap_or_default())
            .map_err(|e| format!("bad reader job: {e}"))
            .and_then(|job| {
                let state = js_sys::Uint8Array::new(&msg.get(1)).to_vec();
                run(&job, &state, &mut |p| post(&Reply::Progress(p)))
            });
        post(&Reply::Done(result));
    });
    scope.set_onmessage(Some(on.as_ref().unchecked_ref()));
    on.forget();
}

/// The UI's wasm-bindgen module and wasm, as absolute URLs.
fn bundle_urls() -> Result<(String, String), String> {
    let window = web_sys::window().ok_or("no window")?;
    let href = window.location().href().map_err(|_| "no page URL")?;
    let script = window
        .document()
        .and_then(|d| {
            d.query_selector("script[type=module][src*='/assets/']")
                .ok()
                .flatten()
        })
        .and_then(|s| s.get_attribute("src"))
        .ok_or("the UI's module script is not on the page")?;
    let glue = web_sys::Url::new_with_base(&script, &href)
        .map_err(|_| "bad module URL")?
        .href();
    let wasm = window
        .performance()
        .ok_or("no performance API")?
        .get_entries_by_type("resource")
        .iter()
        .filter_map(|e| e.dyn_into::<web_sys::PerformanceEntry>().ok())
        .map(|e| e.name())
        .find(|n| n.ends_with(".wasm") && n.contains("/assets/"))
        .ok_or("the UI's wasm is not among the page's resources")?;
    Ok((glue, wasm))
}

fn start_worker() -> Result<web_sys::Worker, String> {
    let (glue, wasm) = bundle_urls()?;
    let quote = |s: &str| serde_json::to_string(s).expect("a string serializes");
    // Messages that arrive before the wasm is up are kept and replayed.
    let script = format!(
        "const q = []; self.onmessage = e => q.push(e);\n\
         const m = await import({});\n\
         await m.default({{ module_or_path: {} }});\n\
         for (const e of q) self.onmessage(e);",
        quote(&glue),
        quote(&wasm)
    );
    // A `data:` URL: the UI's sandbox (an opaque origin) refuses `blob:` worker scripts.
    let url = format!(
        "data:text/javascript;charset=utf-8,{}",
        js_sys::encode_uri_component(&script)
    );
    let wo = web_sys::WorkerOptions::new();
    wo.set_type(web_sys::WorkerType::Module);
    web_sys::Worker::new_with_options(&url, &wo).map_err(|e| format!("{e:?}"))
}

/// Read `job` from `state` in a worker, telling `progress` the share done. Where no
/// worker can be started or load, it runs here (logged): a frozen page beats no reader.
pub async fn read(
    job: Job,
    state: Vec<u8>,
    mut progress: impl FnMut(f32) + 'static,
) -> Result<Reading, String> {
    let worker = match start_worker() {
        Ok(w) => w,
        Err(e) => {
            web_sys::console::warn_1(
                &format!("reader worker unavailable ({e}); decoding here").into(),
            );
            return run(&job, &state, &mut progress);
        }
    };
    let (tx, rx) = oneshot::channel::<Result<Reading, String>>();
    let tx = Rc::new(RefCell::new(Some(tx)));
    let on_message = {
        let tx = tx.clone();
        Closure::<dyn FnMut(web_sys::MessageEvent)>::new(move |e: web_sys::MessageEvent| {
            match serde_json::from_str::<Reply>(&e.data().as_string().unwrap_or_default()) {
                Ok(Reply::Progress(p)) => progress(p),
                Ok(Reply::Done(r)) => {
                    if let Some(tx) = tx.borrow_mut().take() {
                        let _ = tx.send(r);
                    }
                }
                Err(e) => {
                    if let Some(tx) = tx.borrow_mut().take() {
                        let _ = tx.send(Err(format!("bad answer from the reader worker: {e}")));
                    }
                }
            }
        })
    };
    // A worker that cannot load reports a plain `Event` (no message).
    let on_error = {
        let tx = tx.clone();
        Closure::<dyn FnMut(web_sys::Event)>::new(move |_: web_sys::Event| {
            if let Some(tx) = tx.borrow_mut().take() {
                let _ = tx.send(Err(WORKER_FAILED.into()));
            }
        })
    };
    worker.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
    worker.set_onerror(Some(on_error.as_ref().unchecked_ref()));

    let bytes = js_sys::Uint8Array::from(&state[..]);
    let msg = js_sys::Array::of2(
        &JsValue::from_str(&serde_json::to_string(&job).expect("a job serializes")),
        &bytes,
    );
    let sent = worker
        .post_message_with_transfer(&msg, &js_sys::Array::of1(&bytes.buffer()))
        .map_err(|e| format!("could not hand the contract to the reader worker: {e:?}"));
    let result = match sent {
        Ok(()) => rx
            .await
            .unwrap_or_else(|_| Err("the reader worker went away".into())),
        Err(e) => Err(e),
    };
    worker.terminate();
    drop((on_message, on_error));
    match result {
        Err(e) if e == WORKER_FAILED => {
            web_sys::console::warn_1(&format!("{e}; decoding here").into());
            run(&job, &state, &mut |_| {})
        }
        r => r,
    }
}

const WORKER_FAILED: &str = "the reader worker could not start";
