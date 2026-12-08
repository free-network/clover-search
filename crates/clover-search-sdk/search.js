// clover-search for any Freenet site (DESIGN §6 "Search SDK").
//
// Served from the clover-search UI's contract. Embed it from another Freenet
// site by path (the visitor's own node serves both):
//
//   <script type="module" src="/v1/contract/web/<clover-search UI id>/search.js"></script>
//   <clover-search></clover-search>
//
// or use the API:
//
//   import { search, complete } from "/v1/contract/web/<id>/search.js";
//   const { hits, total } = await search("river chat");
//
// Pin it with an `integrity` attribute if you embed it in something you sign:
// the file changes when clover-search is redeployed.
//
// Element attributes: `query` (initial search), `placeholder`, `limit` (rows
// shown), `types` (space-separated: only docs of one of these types), `target` (where results open, default `_blank`: a new tab escapes the
// page's sandbox and the node opens the result in its own shell). Events:
// `clover-search-results` (detail: the result), `clover-search-error` (detail:
// the message), `clover-search-select` (detail: `{ hit }`, cancelable: a click on
// a result; `preventDefault()` keeps the link from opening).
//
// Clicks: set `element.onSearchSelect = (hit, event) => { … }` to decide what a
// click on a result does; the link then doesn't open (return `true` to open it
// anyway). Docs and a live demo: sdk.html next to this file. Styling: CSS custom properties `--clover-search-accent`,
// `--clover-search-fg`, `--clover-search-muted`, `--clover-search-bg`,
// `--clover-search-border`, `--clover-search-font`, and parts `form`, `input`,
// `button`, `status`, `results`, `result`, `title`, `meta`, `snippet`, `more`.

const BASE = new URL(".", import.meta.url);
let loaded;

/** Loads the wasm module once (it searches through the visitor's node). */
export function load() {
  loaded ??= import(new URL("sdk/clover_search_sdk.js", BASE).href).then(async (m) => {
    await m.default({ module_or_path: new URL("sdk/clover_search_sdk_bg.wasm", BASE) });
    return m;
  });
  return loaded;
}

/**
 * Searches Freenet. Resolves to `{ query, page, pages, total, totalExact,
 * approximate, words, hits }`; each hit is `{ title, link, href, external,
 * kind, ts, author, snippet: [{ text, match }], contract, contractKind }`.
 * `contract` is the contract the doc lives in (a social post's feed). `link` is the
 * doc's own (`freenet:…` or a web URL); `href` is where it opens.
 */
export async function search(query, { page = 1 } = {}) {
  const m = await load();
  return m.search(String(query), page);
}

/** Completions of the query's last word, most frequent first. */
export async function complete(query) {
  const m = await load();
  return m.complete(String(query));
}

/** The clover-search UI with `query`, for "more results". */
export function searchPage(query) {
  return new URL(`#q=${encodeURIComponent(query)}`, BASE).href;
}

const STYLE = `
:host { display: block; font-family: var(--clover-search-font, system-ui, sans-serif);
  color: var(--clover-search-fg, inherit); }
form { display: flex; gap: 6px; }
input { flex: 1; min-width: 0; font: inherit; padding: 6px 10px; border-radius: 6px;
  border: 1px solid var(--clover-search-border, #ccc); background: var(--clover-search-bg, #fff);
  color: inherit; }
button { font: inherit; padding: 6px 14px; border-radius: 6px; cursor: pointer; border: 0;
  background: var(--clover-search-accent, #c8323e); color: #fff; }
.status { color: var(--clover-search-muted, #666); font-size: .9em; margin: 8px 0 0; }
ol { list-style: none; margin: 8px 0 0; padding: 0; }
li { padding: 8px 0; border-bottom: 1px solid var(--clover-search-border, #e5e5e5); }
a.title { color: var(--clover-search-accent, #c8323e); font-weight: 600; text-decoration: none; }
a.title:hover { text-decoration: underline; }
.meta { color: var(--clover-search-muted, #666); font-size: .85em; }
.snippet { margin: 4px 0 0; font-size: .95em; overflow-wrap: anywhere; }
mark { background: color-mix(in srgb, var(--clover-search-accent, #c8323e) 20%, transparent); color: inherit; }
a.more { display: inline-block; margin-top: 8px; color: var(--clover-search-accent, #c8323e); }
`;

function el(tag, attrs = {}, text) {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) e.setAttribute(k, v);
  if (text !== undefined) e.textContent = text;
  return e;
}

class CloverSearch extends HTMLElement {
  static observedAttributes = ["query"];

  connectedCallback() {
    if (this.shadowRoot) return;
    const root = this.attachShadow({ mode: "open" });
    root.append(el("style", {}, STYLE));
    this.form = el("form", { part: "form", role: "search" });
    this.input = el("input", {
      part: "input",
      type: "search",
      placeholder: this.getAttribute("placeholder") ?? "Search Freenet",
      "aria-label": "Search Freenet",
    });
    const button = el("button", { part: "button", type: "submit" }, "Search");
    this.form.append(this.input, button);
    this.status = el("p", { part: "status", class: "status", role: "status" });
    this.list = el("ol", { part: "results" });
    this.more = el("a", { part: "more", class: "more", hidden: "" }, "More results on clover-search");
    root.append(this.form, this.status, this.list, this.more);
    this.form.addEventListener("submit", (e) => {
      e.preventDefault();
      this.run(this.input.value);
    });
    const q = this.getAttribute("query");
    if (q) {
      this.input.value = q;
      this.run(q);
    }
  }

  attributeChangedCallback(name, old, value) {
    if (name === "query" && this.input && value && value !== old) {
      this.input.value = value;
      this.run(value);
    }
  }

  async run(query) {
    query = query.trim();
    if (!query) return;
    const run = (this.runs = (this.runs ?? 0) + 1);
    this.status.textContent = "Searching Freenet…";
    this.list.replaceChildren();
    this.more.hidden = true;
    try {
      // `types`: only docs of these types (the query's `type:` filters, OR-ed)
      const types = (this.getAttribute("types") ?? "").split(/\s+/).filter(Boolean);
      const result = await search([query, ...types.map((t) => `type:${t}`)].join(" "));
      if (run !== this.runs) return; // a newer search started
      this.render(result);
      this.dispatchEvent(new CustomEvent("clover-search-results", { detail: result, bubbles: true }));
    } catch (e) {
      if (run !== this.runs) return;
      const message = e instanceof Error ? e.message : String(e);
      this.status.textContent = message;
      this.dispatchEvent(new CustomEvent("clover-search-error", { detail: message, bubbles: true }));
    }
  }

  /** A click on a result: the event, then `onSearchSelect`, may take it over. */
  select(hit, event) {
    const selected = new CustomEvent("clover-search-select", { detail: { hit }, bubbles: true, cancelable: true });
    if (!this.dispatchEvent(selected)) {
      event.preventDefault();
      return;
    }
    if (typeof this.onSearchSelect === "function") {
      let open = false;
      try {
        open = this.onSearchSelect(hit, event) === true;
      } finally {
        if (!open) event.preventDefault();
      }
    }
  }

  render(result) {
    const limit = Number(this.getAttribute("limit")) || 10;
    const target = this.getAttribute("target") ?? "_blank";
    const n = result.totalExact ? result.total : `about ${result.total}`;
    this.status.textContent = result.total ? `${n} results` : "No results";
    for (const hit of result.hits.slice(0, limit)) {
      const li = el("li", { part: "result" });
      const title = el("a", { part: "title", class: "title", target, rel: "noopener noreferrer" }, hit.title);
      if (hit.href) title.href = hit.href;
      title.addEventListener("click", (event) => this.select(hit, event));
      const when = hit.ts ? new Date(hit.ts).toLocaleDateString() : null;
      const meta = el("div", { part: "meta", class: "meta" },
        [hit.kind, hit.author, when, hit.external ? "web" : null].filter(Boolean).join(" · "));
      const snippet = el("p", { part: "snippet", class: "snippet" });
      for (const run of hit.snippet) snippet.append(run.match ? el("mark", {}, run.text) : document.createTextNode(run.text));
      li.append(title, meta, snippet);
      this.list.append(li);
    }
    if (result.total > Math.min(limit, result.hits.length)) {
      this.more.href = searchPage(result.query);
      this.more.target = target;
      this.more.hidden = false;
    }
  }
}

if (!customElements.get("clover-search")) customElements.define("clover-search", CloverSearch);
