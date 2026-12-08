# clover-search — design

A full-text search engine for Freenet. A crawler running next to our own node
discovers contracts by following links, pulls content out of each one with an
extractor for its type, and builds an inverted index. The index is published
**into Freenet** as content-addressed chunk contracts listed by one signed
manifest (a snapshot). A search UI, itself a Freenet web app, answers queries
in the user's browser by fetching only the chunks its query needs.

## 1. Constraints from the platform

Taken from `freenet-core`, River and Freebird source; these decide the shape.

| Fact | Source | Consequence |
|---|---|---|
| Contract id = hash(wasm, params); there is no list of all contracts | `docs/design/demand-driven-hosting.md` | Discovery happens only by following links, starting from seeds |
| `GET { return_contract_code: true }` returns the wasm | `river/cli/src/api.rs` | The code hash identifies the contract type, which picks the extractor |
| Every website uses the same state layout `[u64 len][CBOR meta][u64 len][tar.xz]` (`fdev website`, River's and freenet-shared's web containers) | `crates/website-contract/README.md` | Websites are detected by state layout, without knowing their code hash |
| State cap is 50 MiB, but writes start failing well before that; ~1 MB is the practical ceiling | `MAX_STATE_SIZE`, Freebird `kb/specs/architecture.md` | Index chunks aim at 64–256 KB, at most 512 KB |
| Contracts do no I/O and cannot read other contracts; nothing in the network runs queries | Freebird architecture spec | Queries are answered by the client |
| Web apps run in a sandboxed iframe that can only reach the local node's WS API | `server/path_handlers.rs` | An external search server is unreachable from a web app, and would see every query anyway |
| Hosting follows demand; anything nobody reads gets dropped ("an unwatched contract rots") | hosting doc, Freebird | Popular chunks replicate on their own; the publisher's seeder stays subscribed to every live chunk (§5) |
| A client gets 500 subscriptions per connection, and client operations are rate-limited | `contract/executor.rs`, `client_events/user_op_rate_limit.rs` | The crawler re-crawls on a schedule instead of subscribing to everything; the seeder spreads its subscriptions over several connections |
| Addresses move whenever an app's wasm changes | River `FREENET.md`, Freebird `address-derivation.md` | Code hashes come from pointer records or vendored wasm, never hard-coded |

### Why build locally and publish into Freenet

* **Indexing needs a local download either way.** Text and links can only be
  extracted from fetched content, so the crawler pulls everything it indexes.
* **An external query server** can't be reached from a Freenet web app and
  learns what every user searches for. Rejected.
* **Every client crawling for itself** means every user downloads the whole
  network. Rejected.
* **A static sharded index in Freenet** means a query costs a handful of GETs.
  The network does the replication for us, and the index is signed (its
  manifest, which lists every chunk by hash), so readers can verify it came
  from us. **Chosen.**

### Prior art: Atlas

[freenet/atlas](https://github.com/freenet/atlas) (live at
`771DvtPMwt2PumPyrFvsz7fpvU1gogcmb5qtS1yYEEH9`) is a curated discovery layer:
a single index contract holding signed entries, one per resource, each
described by an LLM, plus public River rooms. clover-search differs in two
ways: it is an automatic full-text crawler (every page, every peep), and its
index is sharded so it can grow past one contract. Atlas is used here as a
**seed source**. Publishing our resource summaries as Atlas descriptors is a
possible later step.

## 2. Components

```
seeds ──► crawler ──► crawl data (frontier, raw blobs) ──reprocess──┐
            │ WS API of our own node                                  ▼
            ▼                              processed data (docs, edges, tantivy)
      extractors (by type)                                            │
                                                               index builder
                                                   │
                          content-addressed chunks + manifest (signed)
                                                   │
         publisher (PUT) + seeder (subscribe) ──► Freenet (chunk-contract,
                                                   ▲       signed-shard-contract)
           search UI (Dioxus web app) ── GET chunks ┘
```

Workspace crates (Rust; River and Freebird provide Rust types):

| Crate | Role |
|---|---|
| `clover-index` | Index format, tokenizer, query and ranking. Used by the builder, the CLI and the UI (compiled to wasm), so all three rank identically |
| `clover-crawl` | Frontier, fetcher, extractors, SQLite stores (crawl and processed), tantivy (doc text, BM25) |
| `clover-search` (bin, in `crates/clover`) | `crawl`, `reprocess`, `migrate-layout`, `build`, `publish`, `seed`, `query` (local), `seeds`, `sources`, `blobs`; run as services by the NixOS module in `nix/module.nix` (§5 "Operations") |
| `clover-ui` | Dioxus search UI, deployed with `deploy-tool` from `~/freenet-shared` (`type = "dioxus"`) |
| `clover-engine` | The browser's query path (engine, shard verification, trust list, multi-index merge, links), shared by `clover-ui` and the SDK |
| `clover-search-sdk` | Embeddable search for other Freenet sites (§6 "Search SDK"): a small wasm module and `search.js`, deployed inside the UI's web container |
| `signed-shard-contract`, `chunk-contract` | Live in `~/freenet-shared`; reusable by other publishers |

## 3. Crawler

**Store.** Two SQLite databases (`rusqlite`), each with its own schema
migrations (`rusqlite_migration`); see "Crawled vs processed data" below for
what goes where. Next to the crawl database is a content-addressed blob store,
`data/crawl/blobs/<first 2 hex>/<blake3 hex>.zst`, holding zstd-compressed raw
bytes. Each contract points at its latest state blob and its code blob. This applies to
**every** fetched contract, whatever its kind, including unknown, noindex and
encrypted ones (those are stored but never decoded). The bytes are stored
before extraction, so a failed extraction still leaves them on disk. A
wasm shared by many contracts is stored once. A state blob is deleted when it
is replaced and no other contract references it.

`crawl.sqlite`:
* `contracts(id, code_hash, fetched_at, next_fetch, depth, found_via, status,
  seed, failures, state_blob, code_blob, params)` — the frontier, schedule and
  back-off; `params` are the instance parameters from the GET that returned the code
* `doc_ids(doc_id, contract_id, item_key)` — the doc id registry (see below)
* `blocklist(contract_id | author, reason)`
* `pointer_floors(pointer_id, version, code_hash)` — anti-rollback floor of each
  resolved pointer record
* `code_search(contract_id, searched_at, result_json)` — see "Code links and sources"
* `migrated_freebird_authors`, `migrated_river_rooms`, `migrated_freenames_zones`
  — filled only by `migrate-layout` (see below)

`processed.sqlite`:
* `processed(contract_id, kind, state_hash, title, classify_version,
  extractor_version)` — the classification, the state hash the contract's
  processed data comes from, and the processor versions that made it (see
  "Processor versions" below)
* `docs(doc_id, contract_id, item_key, kind, hash)` — change detection; the text itself lives in tantivy (§5)
* `edges(src_contract, dst_contract)` — the link graph, used for PageRank
* `aliases`, `code_links`, `app_code` — see the extractors and "Apps without source"
* `freebird_authors(contract_id, author)` — the author of each Freebird feed and
  inbox, learnt from directories, inboxes, feeds and the params
* `river_rooms(room_id, owner_vk)` — River room owners (seeds, invites, Atlas, params)
* `freenames_zones(zone_id, persona)` — the owner persona of each zone
* `sources(contract_id, repo_url, method, confidence)` — see "Code links and sources"

**Rebuilding the local index.** A tantivy schema change (e.g. the `source`
field) makes the old index unreadable; `TextIndex::open` fails and says so.
Rebuild with `clover-search reprocess --force`, offline.

**LLM judgments.** The crawl sends every indexed doc to an LLM (`llm.rs`: swiftide's
structured prompt against an OpenAI-compatible endpoint, by default DeepSeek's
`deepseek-flash`; `DEEPSEEK_API_KEY` in `.env`, optionally `LLM_BASE_URL`,
`LLM_MODEL`). The model is shown the doc's kind, link, title and its first 6000
chars of text (after processing, so a website's rendered text too) and answers a
`Judgment`: an English title (≤ 120 chars), description (≤ 300 chars) and up to 10
topic tags (≤ 32 chars; longer ones and form words like "stub" or "mirror" are dropped,
hyphens become spaces), and the relevancy criteria of §4, plus `nsfw`. The system prompt
sets one labeling standard: title, description and tags are about the subject only (the
subject's name as searched; one or two sentences saying what it is; 3-8 tags, most
specific first, common broad field names), while form and source (copy, template,
redirect, stub) go only into the criteria. A doc with fewer than 40 letters and digits
besides its title (an empty page, a redirect) is not sent: it gets a fixed answer
(unreadable, no substance, incomplete, template). The model runs as a
swiftide agent (at most 8 turns) and answers through a `stop` tool whose arguments are
the `Judgment` schema. Its tools read only the doc's own contract, so a judgment depends
on nothing else (user decision 2026-12-06): `list_pages` / `read_page` (the contract's
other indexed docs, 4000 chars each) and, for websites, `list_files` / `read_file` (the
web container's files, their first 4000 bytes). The answer is crawl
data: `crawl.sqlite` table `llm`, keyed by the doc's content hash (identical docs share
one), with the `LLM_VERSION` it was made by. Processing merges it into the doc's text
index entry (stored `llm`, searchable `tags`), and an answer arriving during the crawl
rewrites the docs with that hash in place. Judging runs beside fetching
(`--llm-concurrency`, default 16; `--max-judgments`; `--no-llm`): unjudged docs first,
then docs judged by an older `LLM_VERSION` whose contract was fetched again since they
were judged (until then the old answer serves: version 2 answers are read with their
`original` as both `copy` and `template`); a
`--once` run waits for unjudged docs only. Docs of blocked contracts and authors are
not sent, nor `#noindex` ones (never indexed). A failed request backs off per doc like
a failed fetch (`backoff(failures)`), keeping any older answer; 10 failures in a row
pause judging for 15 minutes. Within each of those groups, every contract's first 3 docs go
first, so a huge site (a 20,000-page Wikipedia mirror) can't take the whole budget,
then higher contract PageRank (over the processed link graph, recomputed hourly). Spending
is capped (`--llm-usd-per-hour`, default 0.50, 0: off): each response's token usage is
priced by the model's list prices (cache hits, misses, output; double in DeepSeek's peak
hours) into `crawl.sqlite` table `llm_spend`, and judging waits while the last hour's
total is at the limit. Judgments in flight are counted when they end, so it can overshoot
by up to `--llm-concurrency` judgments. A model without known prices needs the limit off.

**Pointers.** At the start of every run the crawler GETs River's
`river.room-contract` pointer, Atlas's `atlas.index-contract` pointer and
Delta's `delta.site-contract` pointer (their states are stored like any other
contract's, kinds `river-pointer`, `atlas-pointer` and `delta-pointer`). If
one does not verify, the run stops: without the current code hashes, rooms,
the Atlas index and Delta sites can't be classified. River's pointer is
checked against the floor compiled into `river.rs`; Atlas's and Delta's
against the floor persisted from the last resolution. Exception: a Delta
pointer that has never been found (no stored state) falls back, with a
warning, to the site code hash pinned in `delta.rs`. Delta signs its pointer
records but publishes them by hand, and on 2026-11-30 the node could not find
it; Delta's `FREENET.md` allows a baked-in hash only for a never-published
pointer.

**Crawled vs processed data.** These are kept apart, so processed data can
be thrown away and rebuilt without re-crawling (user decision, 2026-11-30):
* `data/crawl/` holds the **original** data and is never derived:
  * `crawl.sqlite`: the frontier and schedule, fetch status and back-off,
    state and code hashes, contract params, seeds, pointer floors, and raw
    GitHub code-search responses
  * `blobs/`: raw state and wasm
* `data/processed/` holds everything **derived** by classification and
  extraction:
  * `processed.sqlite`: docs, edges, aliases, code links, the app map,
    sources, Freebird authors, River rooms and FreeNames labels
  * `index/`: tantivy
* `clover-search reprocess` rebuilds `data/processed/` from `data/crawl/`
  with no network access. Websites go first, so the app map exists before
  app-owned contracts are classified. Deleting `data/processed/` and running
  `reprocess` must give the same result as the original crawl.
* Build outputs (`data/build/`, `build.sqlite`) are derived from processed
  data and are disposable too.

How it is implemented:
* **One processing path.** The crawl loop and `reprocess` both call
  `Crawler::process(id, code_hash, state, params)`: classify, extract,
  enqueue what the contract leads to, index, write the processed data. The
  crawl keeps extracting while it crawls (that is how it discovers contracts).
* **Write order per fetch:** blobs and params, then the crawl database's fetch
  record (status, schedule, newly discovered contracts), then tantivy, then
  the processed database. A crash in between leaves the processed data of
  that contract stale. The crawler skips an unchanged state only when the
  processed database says it was processed at that state hash, so the next
  fetch repairs it; so does `reprocess`.
* **Doc ids** have to stay stable for the published index (§5), and
  across `rm -rf data/processed && reprocess`. They are allocated in a
  registry in `crawl.sqlite`, `doc_ids(doc_id, contract_id, item_key)`, once
  per item key and never reused, and processing (crawl or reprocess) looks
  them up there. A doc that disappears and comes back keeps its id.
* **Reprocess order:** the River, Atlas and Delta pointers (from their stored
  state; a Delta pointer never stored falls back to the pinned hash), then the
  `seeds.toml` River owners; then websites; the FreeNames registry; zones;
  Freebird directories and inboxes; feeds; Atlas indexes; app-owned, unknown,
  Delta site and asocial contracts; River rooms last (an owner without stored params comes
  from invites anywhere). Each step goes by contract id. The `known` sources
  come from `seeds.toml` first; the `code-search` sources are derived from the
  cache at the end. Contracts whose extractor fails are logged and counted,
  as in the crawl. On a non-empty processed dir, `reprocess` re-does only the
  outdated contracts (see "Processor versions" below); `--force` deletes the
  dir and rebuilds everything. It writes to the crawl database only what
  processing always writes there: contracts it leads to are added to the
  frontier, the Atlas and Delta pointer floors and the Atlas index seed.
* **Rediscovery.** Reprocessing (`reprocess` with or without `--force`, and
  the processor-version pass at crawl start) puts every contract id found in
  the content it processes back into the frontier, links and candidate
  literals alike, to catch anything lost to early drops: a `dropped`
  candidate found again, even only as a candidate, becomes a `candidate` due
  now (lowest priority); if the node still can't find it, it goes back to its
  monthly retry. The crawl keeps its rule (only a real link revives a dropped
  candidate), so literals it keeps seeing don't churn. `reprocess` also scans
  every stored code blob for ids (the crawl scans code only the first time it
  sees it), enqueued without edges under the first contract (by id) with that
  code, and reports the distinct ids seen, the ids newly added and the
  dropped candidates revived.
* **Parallel reprocessing.** The steps above are barriers. Within a step, rayon
  threads read and decompress the blobs, classify, and run the part of
  extraction that needs nothing from the store (`extract_pure`: every kind but
  the pointers, zones, and feeds and rooms without stored params). One thread
  applies the results in the step's order (by contract id) through the same
  `Crawler::process_as`, so doc ids, edges and the processed data are those of
  a sequential run (a test runs both and compares). The app map a step
  classifies with is read before the step; it only changes with websites, an
  earlier step. Every 512 contracts the index is committed, then the databases
  (one transaction for the batch); the crawl still commits per contract.
  `reprocess` sets `synchronous = NORMAL` on `processed.sqlite`. The tantivy
  writer gets 50 MB per indexing thread (tantivy uses up to 8). The
  processor-version pass at crawl start uses the same path. On 1210
  contracts / 566 MB of blobs / 43k docs (16 cores): 3 min 35 s at 32% of one
  core before, 14 s at 817% after, peak RSS 1.2 GB (was 0.3 GB); processed and
  crawl data identical. Scores differ in the third decimal: BM25 corpus
  statistics count replaced doc copies until tantivy merges them, which
  depends on the commit history.
* **Order-dependent results.** The crawl can see contracts in any order, and
  some derived values are not revisited when a later contract changes them:
  an app-owned doc's title uses the app's label (alias or site title) as it
  was when the doc was extracted. `reprocess` gives the value for the final
  state, which the crawl reaches only after re-extracting that contract.
* **CLI paths:** `--data-dir` (default `data`) holds `crawl/`, `processed/`,
  `build/` and `build.sqlite`; `--crawl-dir`, `--processed-dir` and
  `--build-dir` override each. `build` reads `processed.sqlite` with
  `crawl.sqlite` attached (contracts, blocklist).
* **`clover-search migrate-layout`** turns a single-database data dir
  (`data/clover.sqlite`, schema version 3, and `data/blobs/`) into the new
  layout: it copies the original data (contracts with their schedule, status
  and blob references, doc ids with the id counter, the blocklist, pointer
  floors, cached code searches) into `data/crawl/crawl.sqlite`, and moves
  `data/blobs/` to `data/crawl/blobs/`. Derived tables are not copied; run
  `reprocess`. Contract parameters were not stored in that layout, so the
  Freebird authors, River room owners and zone personas the old crawl had
  learnt (partly from params) are kept in the `migrated_*` tables and loaded
  into the processed tables before every crawl or reprocess. The old
  `clover.sqlite` and `index/` are left in place for the user to delete. Any
  command that opens the crawl database refuses to start while
  `data/clover.sqlite` exists and `data/crawl/crawl.sqlite` does not.

**Reprocess refills the frontier.** Reprocess re-enqueues every contract id
found in content (links and candidate literals) and in every stored code
blob. A `dropped` id that turns up again during reprocess becomes a due
candidate again, getting one fresh try before going back to the monthly retry.
This catches ids lost to early drops (user decision, 2026-11-30). The live
crawl still revives dropped ids only for real links.

**Processor versions (automatic re-detection).** Each contract in
`processed.sqlite` records the processor version it was handled with: one
constant for classification, plus one per extractor kind, bumped whenever that
code changes. At crawl start and in `reprocess`, any contract with an outdated
version is re-classified and re-extracted from its stored blobs and params,
with no network GET. So adding an extractor (asocial, Delta, …) re-detects
already-crawled contracts on the next run (user decision, 2026-11-30).

How it is implemented:
* The constants are in `clover-extract`'s `classify.rs`: `CLASSIFY_VERSION` and one
  `<KIND>_VERSION` per kind name (the three pointers, website, app-owned,
  the FreeNames registry and zone, the Freebird directory, feed and inbox,
  asocial store, River room, Atlas index, Delta site, unknown), each marked
  "bump when this extractor's output changes". A change to code shared by
  several extractors (`links.rs`, the link resolution in `Crawler::extract`)
  means bumping each kind it affects.
* `processed` has `classify_version` and `extractor_version` (the version of
  the extractor of the kind it was classified as), written with the rest of
  the processed data. The migration that added them gives existing rows 0, so
  after the upgrade every contract is re-done once, offline, at the next crawl
  start or `reprocess`.
* A contract is outdated when its classify version is not the current one, or
  its extractor version is not the current one for its recorded kind (a
  classify bump re-classifies, so the kind may change, e.g. `unknown` →
  `app-owned`). Pointers are never in the list: they are re-processed every run.
* At crawl start, once the pointers are resolved, the outdated contracts go
  through the same ordered pass as `reprocess` (`reprocess::redo_outdated`,
  same steps, same `Crawler::process`), from stored state and params. The crawl
  stats count them as `redone` / `redo_failed`.
* The crawl's unchanged-state skip also requires current versions; an
  outdated contract whose fetched state equals the stored one is processed
  from that state anyway.
* `clover-search reprocess` without `--force` brings a non-empty processed dir
  up to date: the pointers, then the outdated contracts in step order, then the
  code-search sources. An empty or missing processed dir is rebuilt in full;
  `--force` deletes it and rebuilds in full, as before.
* A contract whose re-extraction fails keeps its old processed data and stays
  outdated, so it is retried (and logged) at every crawl start. Contracts
  with a stored state but no processed row (their extractor always failed)
  have no recorded version and are not re-done; their next fetch retries them.

**Fetching.**

* All requests go through our node's WS API via `freenet-stdlib`'s `WebApi`.
* The first fetch of a contract asks for its code (to learn the code hash);
  later fetches don't.
* Concurrency is bounded and kept under the node's per-client operation limit.
* Re-crawls are scheduled by kind: posts and feeds hourly, sites daily, failed
  contracts with exponential back-off.
* A re-crawl whose `state_hash` hasn't changed is skipped.
* No subscriptions. ponytail: polling; subscribe to the hottest few hundred if
  freshness matters.

**Classification**, checked in this order:

1. Known code hashes. For River, Atlas and Delta, resolve their pointer
   records (Atlas and Delta also keep their retired generations). For Freebird,
   hash its vendored wasm, current generation and the `_v1` live generation.
   For asocial, hash its vendored records contract.
2. State layout: anything with the web container layout is a website.
3. Anything else is `unknown`.

**Extractors.** Each implements one trait:
`fn extract(state, params) -> (Vec<Doc>, Vec<Discovered>)`.

| Kind | Indexed | Links followed |
|---|---|---|
| **website** | One doc per HTML page: `<title>`, headings, visible text, `meta description`, and its time from the page itself (`website::page_date`: `article:published_time` / `og:published_time`, JSON-LD `datePublished`, `itemprop="datePublished"`, `<time datetime>` in `<article>`, `date` / `DC.date` / `dcterms.*` metas). Text files (`.md`, `.txt`) too. A Craftworks video reference (`.json` of type `application/vnd.craftworks.video+json`, FreenetTube's `video.json`): one doc (title, about, duration, size; author `by`), `type:video`, linking to the player page beside it | HTML `href`/`src`/`action`. In every file, including JS, CSS and wasm data sections: `freenet:<id>`, `freenet://<id>`, `/v1/contract/web/<id>`, `freenet.org/open#<id>`, plus bare base58 strings that decode to exactly 32 bytes (*candidates*, see below). Same-site links become page relations, not new contracts |
| **river room** | **Room name and description only**, and only for public rooms. Messages are never read or indexed. Private rooms are encrypted and skipped | Links in the description. Room keys come from the owner verifying key, found in River invite links/codes in other indexed content, using `river-core`'s derivation and the current room code hash from the `river.room-contract` pointer |
| **freebird feed** | One doc per peep (`PostV1.content`, time, author), one per profile (`ProfileV1`) | Follows (`FollowsV1`) turn into the followed authors' feed and inbox keys. A reply's `in_reply_to.author` turns into that author's feed. Links in peep text |
| **freebird inbox** | Nothing | Each reply's `PostRef.author` becomes a feed key |
| **freebird directory** | Nothing | Each listing's `author` becomes feed and inbox keys. This is the main source of Freebird authors |
| **radica feed** | One `Profile` (display name, bio; link `#user=<key>`), one `Peep` per post (caption without the article marker line, location, event date; time) and one per comment (by its own author), both linking to Radica's permalink; a post previews its first image contract and follows all of them `#post=<id>&author=<key>`. Deleted posts left out. `is_nsfw` posts and their comments are NSFW. `#noindex` in the bio marks every doc noindex. Only read if the id is the feed of the owner the state names (owner key ‖ app path), so the node checked every signature | Follows and commenters → their feeds. Links in captions, comments, bio |
| **radica media** (a post image, params = BLAKE3 of its bytes) | Nothing of its own: its post previews it (`radica-media:<hash>` in `media_uri`; older posts' inline `data:` images are not previewed) | Nothing |
| **radica log** | Nothing | Every entry's author → that persona's feed. The `directory` log (seeded) lists every persona that said hello |
| **calliope board** (kind by the slug in its parameters, `0x01 ‖ admin ‖ slug`) | Registry `@boards`: one `Page` per board (label, description; link `#/b/<slug>`), NSFW as its entry says. A board: one `Page` per thread (title, preview; link `#/b/<slug>/t/<thread>`, created time). `@rooms`: nothing (chat) | Registry → every board; a board → each thread (derived from its nonce). Links in text |
| **calliope thread** | One `Peep` per post with text (name, body, time), linking to its thread (the app has no per-post link). A board's threads and posts are NSFW when the registry says the board is (read from the registry's stored state when extracted). `@chat` threads: nothing | Links in posts |
| **calliope blob** (`freepic_blob`, an uploaded image) | Nothing (it would otherwise be app-owned and its bytes read as text) | Nothing |
| **pixie image** (`pixie_image`, every released code hash) | One `Page`: its caption, else its format and size (`WEBP image, 360×360`); link its own viewer page; previews its image file, which the node serves inside the container (`Preview.file`) | Links in the caption |
| **pixie album** (`pixie_album`) | Public: one `Page` (its title), previewing its first image. Encrypted (`album.sealed`): nothing | Public: every item's image |
| **pixie sealed** (encrypted image) | Nothing (only its link holds the key) | Nothing |
| **freenames registry** | Nothing | Every claimed or pinned name's owner (the winning claim: lowest proof hash, pins first) → that persona's zone contract |
| **freenames zone** | Nothing (records become **aliases**: the name `owner-name/record` is attached to the target contract and indexed with its docs) | Every record target. `freenet:<name>[/sub]` links in any content are resolved through the registry and zones |
| **atlas index** | Nothing (Atlas's own summaries are not ours to republish) | Every entry's contract id; `app:river/<owner>` → room, `app:delta/<prefix>` → Delta site |
| **delta site** | One `Page` doc per page: title, visible text of the page's markdown (GFM; raw HTML left out, `[[page]]` links as their text), `updated_at`. Link `freenet:EqJ5…/#<prefix>/<page id>/<slug>`, Delta's own share route | Links in titles and markdown (same patterns as websites); links into other Delta sites (`EqJ5…/#<prefix>` anywhere, relative `#<prefix>` in a page) → their site ids |
| **asocial store** (kind by the store's parameters) | Works store: one `Page` per listed work (title; kind word, description, tags; link `#work/<slot>`), unlisted works noindex, withdrawn ones nothing. Own store: the profile (`Profile`: name, about, public fields) and each playlist (`Page`: title, description). Discussion: one `Peep` per comment (text, author key, time), on works and on person pages alike, except deleted comments and those the page owner hid (with their answers). Directories, direct messages (`mailbox\0…`, never read) and other stores: nothing | Directory pointers, trusts and follows, comment authors, mentions and quotes, playlist works, linked works (downloads, trailers, moves, `asocial://` links) → each person's own store, page discussion and works stores, each work's discussion and sites. Links in every text |
| **app-owned** (code hash in the app map, see below) | Kind `App`. The state is decoded as JSON or CBOR, and JSON embedded in strings is walked too. A collection of records (the root, or the dominant nested collection) becomes **one doc per record**, every record with all its text (no cap on records or text, user decision 2026-11-30); anything else becomes one doc. The title is the app name plus the first title-like string; field names like title/name/subject are used as hints. If nothing decodes, UTF-8 text runs of 4+ words are used. The link is the app's site | Link patterns found in the state |
| **feed** (a bare state that sniffs as RSS 0.9x/1.0/2.0, Atom or JSON Feed; after the web container layout, before the app map) | One `Page` per entry (`clover_extract::feed`, parsed by `feed-rs`): title, content (else summary) as Markdown, author (entry, else feed), link made absolute (`xml:base`, the feed's link, then `freenet:<id>`), enclosures / `media:content` / thumbnails as attachments. Key: guid / `atom:id`, else hex BLAKE3 of link and title. Time: published, else updated; dates parsed leniently (zone abbreviations, no zone = UTC, month names in de/fr/es/it/nl/pl/pt) | Link patterns found in the state |
| **unknown** | Nothing | Byte scan for the same link patterns as websites |

**Id literals.** Contract wasm code is scanned for link patterns and
literals on its first fetch. Besides base58, 64-char hex strings that decode
to 32 bytes, and 32-byte binary values inside decoded JSON or CBOR byte
arrays, become candidates too. These are noisy: many are signatures or keys
rather than contract ids.

**Candidates.** Bare base58 matches go into the frontier at low priority with
`status = candidate`. One GET either confirms the contract exists or drops the
candidate. Every candidate found is enqueued, however many a source has
(user decision 2026-11-30, "everything findable": the former cap of 200 per
source could hide real contracts in a big bundle); each costs one GET.

**Freebird keys.** Feed and inbox keys are derived the way Freebird's
`ui/src/keys.rs` does it: `ContractKey::from_params_and_code(cbor(FeedParametersV1{author,..}), feed_contract.wasm)`.
We depend on `freebird-core` (AGPL-3.0) for the wire types and vendor the
wasm files listed in its `scripts/wasm-hashes.txt`.

**asocial** ([porky11/asocial](https://gitlab.com/porky11/asocial), MIT OR
Apache-2.0). Three pieces of frozen code: the site contract (a work, a
person's pictures, the portal; web container layout, so sites are websites),
the records contract (every catalog, discussion, profile and playlist) and
the identity delegate. All record stores share the records contract's code
hash (vendored `asocial_records_contract.wasm`, commit `44b6b92`); which store
a contract is comes from its parameters (an optional owner, proof-of-work
rules, a cap, the name), which the crawler keeps from the GET that returned
the code, so an asocial store without stored parameters fails. The parameters
must hash to the contract's id. Records are read with asocial's own crates
(`asocial-records`, `-catalog`, `-thread`, `-profile`, `-playlist`, a git
dependency pinned to the same commit), so formats, `hide:` records, deletions
and withdrawals are read as asocial reads them. Every record is checked as the
records contract checks it (signature for the store's name, owner, proof of
work); records that fail are dropped with a warning. Store ids are derived
from the parameters asocial's crates build (`directory\0<catalog>`,
`works\0<catalog>` with the publisher as owner, `own`, `discussion\0<subject>`),
site ids from the publisher, the title and every site contract generation
(`SITE_GENERATIONS`). Docs link into the portal
`BhhLhAiMAcZaSEJ31Zwri59D3F3E112DY6w3J51iLJT9` (`#work/<slot>`,
`#person/<key>`, `#playlist/<owner>/<id>`, `…/<comment id>`); authors are
base58 keys. The catalog `asocial` (the portal's) is the known catalog: its
directory is seeded, and every person found gets a works store in it (and in
the catalog of the store being read). Communities, lobbies, handlers and
trophies are not read.

**FreeNames** ([scobru/freenames](https://github.com/scobru/freenames)).
The registry and zone states are JSON. Zone key = instance of the zone code
hash `115ee6…0d15` with params `persona(32 bytes) ‖ "/v1/contract/web/CDC7PTxNxfaNnJ3RJs8UrNHTScpT2NTujhvUiwirVejE/"`.
The registry is the same code hash family (`79eba6…0476`) with the admin key
`4498bd…e9f3`. The code hashes come from FreeNames' `docs/integration.md`.

**Code links and sources.** Every extractor reports code-host URLs (GitHub,
GitLab, Codeberg) found in content as `code_links`. These are recorded only;
the crawler never fetches github.com pages. Each site gets a *source* repo,
stored as `sources(contract_id, repo_url, method, confidence)`, found by:
1. **known apps**: a `[[source]]` table in `seeds.toml` (confidence high);
2. **GitHub code search** for the contract id (needs `GITHUB_TOKEN`,
   rate-limited, cached). A repo found for more than 20 searched contract
   ids is a directory (an app list, a client bundling many ids) and ignored
   for all of them. Of the rest, a single repo is high; of several, those the
   site links to are high and the others low (user decision, 2026-11-30);
3. **Atlas entries** that carry a source URL (medium);
4. **links on the site**: `package.json` `repository`, footer and about-page
   links (low, high when exactly one repo is linked).

The best source is shown as a badge on results, and the repo's owner/name is
indexed with the site's docs, so a search for `scobru` finds that person's
sites.

How it is implemented:
* **Best source**: highest confidence, then method known > code-search >
  atlas > site-links, then the smallest URL. The crawler and the builder use
  the same order. It goes into the tantivy field `source` as `owner/repo` and
  `owner`; docs are re-indexed whenever a contract's best source changes.
* **known** is replaced from `seeds.toml` at the start of every crawl.
* **site-links** is replaced on every extraction of a website from its
  `code_links` (`package.json` `repository` counts as a link).
* **atlas** is replaced from the current Atlas index only (retired
  generations are frozen snapshots).
* **code-search**: `clover-search sources search [--limit N]` (default 10)
  calls `GET https://api.github.com/search/code?q=<contract id>` for website
  contracts not searched in the last 30 days, never-searched first. Requests
  are spaced 6 s apart (GitHub allows 10 code searches a minute); a 403/429
  with `Retry-After`, or with `X-RateLimit-Remaining: 0`, waits and retries
  (up to 3 times); a used-up quota after a success waits for
  `X-RateLimit-Reset`. The parsed first page (`total_count`, distinct repos) is
  cached in `code_search`. The `code-search` sources are derived from that
  cache, never stored on their own: per contract, repos that appear in the
  cached hits of more than `DIRECTORY_THRESHOLD` (20) distinct contracts are
  dropped (`directory ignored`); one repo left is high (`code-search
  unique`); of several, a repo in the site's `code_links` (which include
  `package.json` `repository`) is high (`code-search linked-by-site`) and the
  others low (`code-search ambiguous`). All of them are re-derived at the
  start of every crawl, before the first search of `sources search` and
  after each search; one contract's are re-derived when its site is
  extracted, with the new code links. No re-query is needed.
  The token is `GITHUB_TOKEN`, read from the environment or a gitignored
  `.env` at the working directory (loaded with `dotenvy`; real environment
  variables win); it is never logged.
* `clover-search sources list [id]` prints the sources, best first (`*`),
  with the reason of each code-search source, then the hits ignored as
  directories. A code-search row that no longer matches the cache (before the
  next crawl or `sources search`) is marked `stale`.

**Apps without source (e.g. Freefold `BQSfdAxj…`).** Many apps ship their
contract wasm inside their site archive (Freefold has `community_shard.wasm`,
`thread_shard.wasm`, `user_shard.wasm`, …) and derive content addresses at
runtime. The website extractor hashes every `.wasm` in an archive with BLAKE3,
which is Freenet's code hash, and records `app_code(code_hash, site_id, file)`.
Any contract whose code hash is in that table is attributed to that app and
goes through the *app-owned* generic extractor. It is reached through links
or through the node cache. Code hashes the app's JavaScript lists explicitly
(older generations) are attributed the same way, at lower confidence. This
works for any app with no custom extractor. Quality varies, and a dedicated
extractor replaces it where one exists.

**Delta sites** ([freenet/delta](https://github.com/freenet/delta),
user decision 2026-11-30 to index them). Every Delta site is its own
`site-contract` instance; the container `EqJ5…` is only the UI that shows
them. A site is addressed by its *prefix*, the first 10 base58 chars of the
owner's verifying key: the params are CBOR `SiteParameters { prefix }`, so the
site id is `BLAKE3(site code hash ‖ params)`, derivable from a prefix alone.
The UI routes to a site as `EqJ5…/#<prefix>[/<page id>[/<slug>]]`, and
Atlas's `app:delta/<prefix>` resolves to that route. The state is CBOR
`SiteState`: owner key, owner-signed config (name, description), owner-signed
markdown pages and signed deletions. We depend on `delta-core` (LGPL-3.0, a git
dependency pinned to a commit) for the types. The site contract re-keys on any
change to Delta's `common/` or contract: the current code hash comes from
Delta's `delta.site-contract` pointer (author key `54Rwkjvb…`, the web
container's params), and the generation the pointer named at the pinned commit
plus the retired ones in Delta's `legacy_contracts.toml` (C1–C10) are
classified as Delta sites too. Prefixes found in Atlas, in links anywhere
(`LinkSet` collects `EqJ5…/#<prefix>`) and in relative `#<prefix>` links in
Delta pages become site ids under the current code hash. The extractor checks
that the owner's prefix gives the contract's id under its code hash and that
every signature verifies, else it fails. Nothing new is stored: the prefix
comes from the state's owner key.

**Opt-out.** A website opts out with `<meta name="robots" content="noindex">`
in a page, or a `robots.txt` in its archive containing `Disallow: /`. A
Freebird author opts out with `#noindex` in their profile bio. Opted-out
content is not indexed, but its links are still followed. asocial has no
opt-out of its own: an unlisted work is noindex, and its site and discussion
are not followed; a comment the page owner hid is not indexed.

## 4. Ranking

* **BM25** (k1 = 1.2, b = 0.75), computed **at query time** (user decision,
  2026-11-30).
* **PageRank** over the contract graph `edges`, 20 iterations of power
  iteration in plain Rust.
* **Freshness** decay for peeps.
* **Static quality** (format v7, user decision 2026-12-06): half the doc's
  contract's PageRank percentile, half its LLM relevancy (§3 "LLM judgments"; an
  unjudged doc counts 50), quantized linearly to 256 levels. Relevancy points, from
  the model's raw answer at build time (so they can be reweighed without new calls):

  | Criterion | LLM answers | Points |
  |---|---|---|
  | `readable`: content a human can read | bool | 20 |
  | `substance` | none / thin / moderate / rich | 0 / 7 / 14 / 20 |
  | `template`: boilerplate, default, sample or test page | bool | 10 when false |
  | `copy`: reproduces content published elsewhere (mirror, archive) | bool | 5 when false |
  | `spam`: spam, scam, SEO filler, machine junk | bool | 15 when false |
  | `complete`: not a stub, placeholder or error page | bool | 10 |
  | `coherence` | poor / ok / good | 0 / 5 / 10 |
  | `hub`: a useful directory of other content | bool | 10 |

  The model's `nsfw` flags a doc NSFW like its source's flag does. Its tags are a
  searchable field weighted like titles (2).

Final score: `bm25 · (1 + α·quality) · freshness(kind, ts)`, all of it at
query time, with the weights read from the manifest. That way the weights can
be tuned without rebuilding, and freshness is always current.

**Why query-time BM25.** BM25 depends on corpus statistics (`N`, `avgdl`, each
term's `df`). Baked into the postings, they made nearly every term shard change
on every rebuild. Now the postings hold only what depends on the docs that
contain the term, and the statistics come from the manifest (`N`, `avgdl`),
the term's entry (`df`) and the doc's inputs inline in the same chunk (its
length `dl`; format v6):

* **Weighted tf and dl.** A doc's term frequency is the sum over its fields
  (title, text, aliases, source) of the raw frequency times a fixed field
  weight: title 2, text 1, aliases 2, source 1. Its length `dl` is the same
  sum over all its tokens. Both are exact integers (the builder reads raw
  frequencies from tantivy's postings and adds them up per doc, so no lossy
  fieldnorms).
* **Proxy.** A doc-local stand-in for BM25's tf part, `tf / (tf + k1·(1 − b +
  b·dl/128))`, i.e. BM25 saturation with a fixed reference length of 128
  weighted tokens in place of `avgdl`. Times `(1 + α·pagerank) · freshness`
  at build time it is the **impact** that orders a term's postings into tiers
  (§5); it is not stored, only each tier piece's largest one, as a bound.
* **Candidates** are *every* doc in the postings of a query term (format v5,
  user decision 2026-11-30: no caps). Each posting's chunk carries its doc's
  `dl`, PageRank (log-quantized), kind, app and `ts` (format v6), so the exact
  BM25 `Σ idf · (k1+1)·tf / (tf + k1·(1 − b + b·dl/avgdl))`, with
  `idf = ln(1 + (N − df + 0.5)/(df + 0.5))`, times PageRank and freshness is
  computed for every doc as soon as its posting is read. Postings are read
  tier by tier until the requested page's order is provably exact (§6), so
  the order is exact over every page of results.

## 5. Published index format

### Contracts (both in `~/freenet-shared`)

**`signed-shard-contract`: the manifest.** One instance per publisher.

* **Params:** `publisher_vk: [u8;32] ‖ "manifest"`. A client that knows our
  public key can work out the manifest's key, so there is no directory to
  fetch.
* **State:** `[version u64 BE][signature 64B][payload]`. The signature covers
  `params ‖ version ‖ payload`. `validate_state` checks it; on merge the
  higher version wins; `summarize` is the version.

**`chunk-contract`: everything else** (format v6, §12). One instance per chunk.

* **Params:** `content_hash: [u8;32] ‖ kind: u8` (33 bytes), the hash being
  BLAKE3 of the state. The kind keeps equal content of different roles apart.
* **State:** the chunk's bytes (1 B–4 MiB). `validate_state` checks
  `blake3(state) == content_hash`, so an instance has exactly one valid state
  and no chunk can be poisoned; merging is a no-op.

Both wasm modules are built reproducibly and committed (the same discipline as
`website_contract.wasm`): changing one moves every address of its kind. The
publisher links both crates (`publisher` features: params, signing, instance
ids, the bundled wasm); the UI checks manifest signatures with the shard crate
and chunk hashes itself, and derives addresses from the two code hashes it is
built with (`CLOVER_SHARD_CODE_HASH`, `CLOVER_CHUNK_CODE_HASH`), not the wasm.

### The snapshot (format v6)

All payloads are CBOR compressed with zstd: the native builder uses the C
`zstd` crate (level 19, and its dictionary trainer); the wasm UI decodes with
pure-Rust `ruzstd`, dictionaries included. A build is one **snapshot**: the
signed manifest and the chunks it lists. A query reads one manifest and only
chunks it lists, so it always sees one consistent build.

| Kind (byte) | Chunk | Content |
|---|---|---|
| manifest | `signed-shard-contract` `manifest` | `format_version` (6), `generation`, `tokenizer_version`, corpus stats (`n_docs`, `avgdl` in weighted tokens), ranking weights, `built_at`, the app table `apps`, and every chunk by role: `buckets` (per bucket: its head chunk and its tier chunks), `ranges` (first term and chunk of each term range), `passages` (first `(doc, passage)` and chunk of each passage block), `dictionary` |
| head (1) | one per bucket, bucket = `xxh3(term) mod buckets.len()` | `term → {df, top, pieces}`: `top` is the term's **tier A**, its best 32 postings (`TIER_A`) by a doc-local impact (below), each `(doc_id delta, passage, tf)`; `pieces` the rest of its postings, one entry per tier chunk holding some of them: `{tier: index into the bucket's tier chunks, count, bound}`. Plus, for every doc in a tier-A posting, its query-time **inputs** (weighted length `dl`, PageRank log-quantized to 64 levels, kind, app, `ts`) and its **display** (link, title cut to 120 chars, teaser: the first 160 chars of its text) |
| tier (2) | a bucket's tier chunks | `term → postings` (one piece per term) and the inputs of every doc in them. A bucket's terms' **tier B** (postings 32–511, `TIER_B_END`) come first, then their **tier C** (the rest), cut every 32 768 postings (`TIER_CHUNK_POSTINGS`) |
| range (4) | ordered term ranges | `[(term, df)]`, every text term in order, cut at about 256 KB of CBOR; the manifest lists each range's first term (the first range starts at "") |
| passages (3) | passage blocks | per doc in `(doc, passage)` order: its metadata (`link, title, kind, ts, author, source, aliases`), the number of its first passage here, and its passages; about 256 KB of CBOR per block, compressed with the dictionary |
| dictionary (5) | the passage dictionary | a zstd dictionary (112 KiB) trained on the docs as they go into blocks |

* **Postings** of a term are every indexed doc with it (no caps): `df` counts
  them all; each holds the doc id, the weighted term frequency `tf` (§4) and
  the doc's **passage** where the term occurs most (the first such; 0 when it
  occurs only in the title, aliases or source). On the wire, within a chunk,
  postings are in doc-id order as columns (doc-id deltas, passages, tfs) and
  doc inputs and displays are columns too.
* **Impact tiers.** A term's postings are ordered by `proxy(tf, dl) · (1 +
  α·pagerank) · freshness(kind, ts, built_at)` (type terms: without the
  proxy), ties by doc id; `proxy` is BM25's saturation at a fixed reference
  length of 128 (§4). Each piece carries an upper **bound**: the largest `tf`,
  smallest `dl`, largest proxy, largest PageRank, and the newest `ts` when all
  its docs are peeps. From it the query bounds what any unread posting of the
  piece could add to a score (§6).
* **Passages.** A doc's text is split into passages: whitespace collapsed, a
  passage ends at the first word ending in `.`, `!` or `?` once it has 100
  words, or at 300 words. A doc without text has no passages; its metadata is
  still in a block (at key `(doc, 0)`).
* **Dictionary and blocks across builds.** The dictionary is trained at a
  *full* build (`build --full`, or when `build.sqlite` has none) and kept in
  `build.sqlite` otherwise; so are the block boundaries (each block's first
  key). An incremental build keeps each block's range (a block that grows past
  512 KB of CBOR is split) and fills new blocks after the last boundary, so a
  block whose docs didn't change keeps its bytes and address, and new docs
  (higher ids) land in the last blocks. A full build re-cuts every block.
* **Ranges** replace the prefix shards: prefix completion reads the ranges a
  prefix falls into (§6). Posting data stays in hashed buckets, so fetching a
  bucket says little about which of its many terms was searched.
* **Format version.** Readers read `format_version` before anything else and
  refuse any version but their own with an error saying so. 1: BM25 scores in
  postings; 2: query-time BM25; 3: prefix shards; 4: app table and type
  terms; 5: every posting, chunked term lists, every completion; 6: the
  snapshot of content-addressed chunks above.
* **Types** (format v4, user decision 2026-11-30). Every doc has two types
  for `type:` search (§6): its **kind** (`page`, `peep`, `profile`, `room`,
  `app`) and its **source app**. The app comes from the `processed` kind of
  the doc's contract: `website`; `freebird` (directory, feed, inbox); `river`
  (room); `asocial`; `delta`; `freenames` (registry, zone); for an
  `app-owned` contract the label of its app (found as the crawler finds it:
  the site shipping its code hash, labelled by its shortest alias, else its
  title, else its short id) as a slug: ASCII letters and digits lowercased,
  every run of anything else one `-`, none at the ends (`My App` → `my-app`;
  empty → `app-<first 8 id chars, lowercased>`). A kind the builder doesn't
  know fails the build. The manifest's `apps` lists the six built-in apps
  first, in that fixed order (so their indexes never move), then the other
  apps that have docs, sorted; a doc's inputs hold an index into it, `None`
  for a doc of an app-owned contract whose app is gone (only its kind counts).
  For each kind and app with docs, a **type term** `"\u{1}type:<type>"` lists
  the docs of that type like any term (`tf` 0, every doc, tiered by
  `(1 + α·pagerank) · freshness`). U+0001 is no word character, so the
  tokenizer never produces it and no text term can collide. Type terms are
  left out of the ranges. A kind and an app of the same name are one type.
* **Prefixes** are defined on index terms, i.e. on the tokenizer's output
  (NFKC, lowercase, UAX #29 words, English stems of ASCII words), counted in
  chars. Completions are therefore stems: `librari`, not `library`.
* **Sizes.** Chunks aim at 64–256 KB and none may be over 512 KB
  (`MAX_CHUNK_BYTES`, well under the ~1 MB above which Freebird saw writes
  fail): the build fails otherwise. The bucket count is a power of two that
  never shrinks, chosen so the p95 head chunk is ≤ 256 KB.
* **Doc ids** are dense and stable across builds: the `doc_ids` registry in
  `crawl.sqlite` maps `(contract, item key)` to a doc id once and for all;
  ids are never reused (§3, "Crawled vs processed data").
* **Links:**
  * pages: `freenet:<site-id>/<path>`
  * peeps: `freenet:<freebird-webapp-id>/…` (whatever deep-link form Freebird
    supports; otherwise the author's profile)
  * rooms: a River invite or room link

The build output is `<build-dir>/manifest` (the unsigned payload),
`<build-dir>/chunks/<blake3 hex>` and `report.json` (per kind: count, total,
p95 and largest size, and how many chunks the previous build in the directory
did not have).

**Publishing.**

* `clover-search publish` checks every chunk file against its hash, PUTs the
  chunks never PUT before (content-addressed: an unchanged chunk has the same
  address and needs no PUT), then the signed manifest (`version = built_at`),
  last. A failure stops it; the next run PUTs what is left. Each PUT is
  recorded in `build.sqlite` (`chunks`), and the published snapshot marks
  every chunk it lists live and every other live chunk superseded (from then).
* **Hosting.** A contract nobody reads or subscribes to can disappear.
  `clover-search seed` (a long-running service) stays subscribed to every live
  chunk, to chunks superseded less than a grace period (default 1 day) ago,
  and to the manifests, so they stay hosted. Subscriptions last while their
  WebSocket connection is open and the node allows 500 per connection, so they
  are spread over connections of at most 450. Every 10 minutes the seeder
  re-reads `build.sqlite`: it subscribes to new chunks, and since there is no
  unsubscribe request, it closes a connection holding a chunk no longer
  wanted and subscribes its other chunks again elsewhere.
* `publish --republish-older-than` is kept as a fallback: it re-PUTs chunks
  (and the manifest) last PUT longer ago than given. The NixOS module no
  longer uses it.

**Consistency.** A snapshot never changes in place: a new build is new chunks
plus a new manifest. A client reads one manifest per session and only chunks
it lists, so generations never mix. The superseded snapshot's chunks stay
hosted for the grace period, so a session that started before the new
manifest keeps working; a chunk that doesn't hash to its address is a hard
error. Unchanged chunks keep their keys, and so the hosting they built up.

**What changes in a rebuild.** A head or tier chunk changes when a posting of
one of its bucket's terms does (a doc with the term added, removed or
changed), when a doc's inputs or display change (PageRank, title, text), or
when the impact order moves a posting across a tier boundary; the type terms
`peep`, `freebird` and `asocial` order by freshness at build time, so their
buckets change on most builds. Range chunks change with any `df` in them
(nearly every build for the common ranges). A passage block changes only when
one of its docs does; new docs go to the last blocks. The dictionary changes
only at a full build. The manifest changes on every build.

**Signing key.** A dedicated ed25519 key, stored outside the repo. Its public
key is compiled into the UI and documented in `FREENET.md`.

### Tantivy: used for building, not as the published format

**Building with tantivy.** The builder uses tantivy as its local index:

* It stores the doc text and inverts it, so we don't write our own indexer.
* `clover-search query` runs against it for local testing (tantivy's own BM25,
  unweighted fields; `query --built` runs the published ranking instead).
* To emit postings, `clover-search build` walks tantivy's term dictionary and
  postings, reading raw term frequencies (the fields index frequencies and
  positions) and weighting them per field (§4); the stored text gives the
  passages.
* `clover-index` defines the tokenizer, and the builder registers it in
  tantivy through `tantivy-tokenizer-api`. Builder and UI therefore split text
  the same way, and the UI doesn't have to link tantivy.

**Why not ship tantivy's on-disk format.** Quickwit and summa serve tantivy
segments over HTTP range requests, but that doesn't carry over to Freenet:

* **No range reads.** A GET returns a contract's whole state. Segment files
  would have to be split into ~512 KB chunk contracts, with a custom read-only
  `Directory` that maps byte ranges to chunk GETs. Tantivy's `Directory` trait
  is synchronous, while a GET from the browser is async.
* **Too many round trips.** A single query walks the term dictionary (an FST)
  and then the postings blocks, which is many scattered reads. Each read would
  be a Freenet GET, which is slow; Quickwit needs a precomputed hot cache just
  to make this work over S3. A bucket head answers a term with one GET.
* **Expensive updates.** Segment merges rewrite most files, so nearly every
  chunk changes on every build. Term-bucketed chunks only change where their
  terms' postings changed.
* **A large client.** The UI would ship the whole tantivy engine as wasm,
  where it currently needs only a small decoder and ranker.

### Operations

The flake's NixOS module (`nixosModules.default`, `nix/module.nix`,
`services.clover-search`) runs the pipeline as system units under one user
(user decision, 2026-11-30: recurring crawl + publish):

| Unit | When | Runs |
|---|---|---|
| `clover-search-crawl.service` | always (`Restart=on-failure`, 60 s) | `crawl --seeds <seedsFile>` (no `--once`) |
| `clover-search-publish.timer` | `publishSchedule`, default daily | `build`, then `publish --key %d/signing-key` |
| `clover-search-seed.service` | always (`Restart=always`, 60 s) | `seed --grace <seed.grace> --refresh <seed.refresh>` (defaults `1d`, `10m`) |
| `clover-search-sources.timer` | `sourcesSearch.schedule`, default weekly; only with `environmentFile` | `sources search --limit 10` |

* **Secrets stay out of the store.** The signing key is passed with
  `LoadCredential=` and `GITHUB_TOKEN` with `EnvironmentFile=`; systemd reads
  both as root, so they can be root-only files. Store paths are rejected.
* **Build runs while the crawler writes.** `build` opens the tantivy index
  with a reader only (`Index::open_in_dir` + `reader()`; no `IndexWriter`, so
  no writer lock) and reads `processed.sqlite` (WAL, so the crawler's writes
  don't block it). Tantivy's meta lock keeps the crawler's segment GC from
  deleting files while the reader opens them. The write order per fetch
  (tantivy before the processed database) means a build can see a doc in
  tantivy without its doc row yet; it is counted as `not_in_store` and left
  out until the next build. `build` and `publish` run one after the other in
  one unit, so `publish` never reads a half-written build dir. `seed` only
  reads `build.sqlite` (WAL), so it runs next to them; it picks up a new
  snapshot at its next refresh.
* **`sources search` needs the crawler stopped.** It opens a tantivy
  `IndexWriter`, and the crawler holds the index's single writer lock for its
  whole run. The sources unit has `Conflicts=` with the crawler (systemd
  stops the crawler first) and starts it again in `ExecStopPost=`, whether
  the search succeeded or not. Stopping the crawler is safe: per-fetch
  writes are ordered so that an interrupted fetch only leaves that
  contract's processed data stale until it is fetched again (§3).
* **Node outages** don't fail the crawler (it pauses, §3 "Fetching"); a
  `publish` that can't reach the node fails the unit, and the next run
  catches up (`Persistent=true`).

## 6. Query path (in `clover-ui`, shared with `clover-search query --built`)

1. GET the signed `manifest` (once per session: every query of the session
   reads that one snapshot).
2. Take the `type:` filters out of the query (see "Types" below), each
   replaced by a space. Tokenize the rest with the same tokenizer as the
   builder. If the query doesn't end in a space or punctuation and its last
   word (normalized, not stemmed) has at least 3 chars, GET the range chunks
   it falls into (the range whose first term is the last one ≤ the word, and
   every following range whose first term starts with it) and add the **8
   most frequent** terms starting with the word (by `df`; `EXPAND_TOP`) that
   aren't typed terms already, with weight 0.5 (user decision 2026-11-30: a
   short prefix no longer reads most of the index). When more terms start
   with it, the UI offers **"Show all words starting with “freen”"** under the
   results, which runs the search with every completion
   (`query --built --all-completions`). Nothing becomes unfindable: the full
   word, a longer prefix or that action finds the rest. The typed terms keep
   weight 1.
3. **Wave 1:** GET, in parallel, the head chunks of the terms' buckets and
   the passage dictionary (once per session). Every doc in a tier-A posting is
   a candidate, with its inputs inline, so its exact score from the postings
   read so far is computed at once: `Σ w · idf · bm25_tf(tf, dl, avgdl) ·
   (1 + α·pagerank) · freshness` (§4); with `type:` filters, a candidate whose
   kind and app fail them is dropped.
4. **Exactness.** Sort the candidates (score, then doc id). The order of page
   `p` (positions up to `20·p`) is exact when every candidate up to there is
   fully scored (every term either has all its pieces read, or the doc's
   posting for it was found), and the last of them scores more than any other
   candidate could (its score plus, per term it wasn't seen in, the most an
   unread piece of that term could add for its length) and more than an
   unseen doc could (per term, the largest bound of its unread pieces,
   summed). A piece's bound is the smaller of its `tf`/length/PageRank bound
   and its largest impact scaled to the query's `avgdl` (§5). If the page is
   not exact, GET (in parallel) every unread tier chunk whose bound reaches
   the page's last score (if there are fewer candidates than the page needs:
   every unread one), or else the next unread piece of every term, and repeat.
   Once every piece is read, the ranking is the complete one.
5. **Wave 2:** GET the passage blocks holding the page's hits (the block of
   each hit's best passage: the passage most of its matched terms point at,
   weighted by idf). They give each row its title, badges and the passage,
   highlighted on the client (every word whose index term is a query term,
   expansions included). The **snippet** is a window of about 300 chars
   (`SNIPPET_CHARS`) of the passage: of the windows starting a third of their
   length before a highlighted word, the one holding the most highlighted
   words, cut at word boundaries with `…` (user decision 2026-11-30). A
   **"Show the whole passage"** button (`aria-expanded`, `aria-controls` the
   snippet) shows all of it; `query --built` prints the window.

The UI renders in stages (one index): after wave 1 the rows with the inline
links, titles and teasers (clickable at once); after wave 2 with badges and
passages; if the page's order
was not exact from tier A, with an **"Order approximate"** notice until the
tier waves of step 4 are done and the page is re-rendered in the exact order.
It then prefetches the next page (its tiers and blocks) after a second.
`clover-search query --built` always ranks the page exactly and prints the
waves it took.

**Paging** (user decision 2026-11-30). The UI shows "N results" (with
"· page p of P" when there are several pages), and under the results a
`<nav aria-label="Pagination">`: Prev, the page numbers (the first, the
last, the current one and two either side of it, `…` for a gap of more than
one page; the current page is `aria-current="page"`), Next. The page is in
the URL hash as `&p=<n>` (1-based, left out for page 1), between `q=` and
`idx=`; a new search starts on page 1, and a page past the end shows the
last one. Until every piece of the query's terms is read the total is an
upper bound (the sum of the terms' `df`, at most `n_docs`) and the count
reads "up to N results"; reading every piece makes it exact. Turning a page
re-ranks from the session cache, reads the tiers that page needs, and GETs
its passage blocks. `clover-search query --built --page n` prints that page
and the total.

**Types.** `type:x` keeps the docs whose kind or app (§5 "Types") is `x`;
several `type:` are OR-ed and `-type:x` excludes, winning over any
`type:`. Parsing (`clover_index::parse_query`, shared by the UI and
`query --built`): whitespace-separated tokens `type:<v>` / `-type:<v>`, the
key in any case, the value lowercased; a bare `type:` (still being typed) is
dropped. Each token becomes a space, so the trailing-space rule of step 2
still sees whether the last word was finished.

* *With words* the filter is exact, applied to every candidate's inline
  kind and app (step 3), so every matching doc of the type is found.
* *Without words*, the included types' type terms are the query's terms
  (their heads in wave 1, their tiers as needed; the union, every doc of those
  types), scored `(1 + α·pagerank) · freshness` with the same filter, so
  excludes still apply, and the pages list every doc of the type. Only
  `-type:` filters and no words: no results.
* A filter value the manifest doesn't know (not a kind, not in `apps`)
  matches nothing and is reported; the UI shows "Unknown type “x”. Valid
  types: …" (kinds, then the apps). With several indexes each filters with
  its own app table; an index without the type finds nothing for it, and the
  notice shows only for a type no index that answered knows (the valid list
  is their union).
* The UI shows the active filters as chips under the box (× removes the
  token and searches again), and after an unfinished `type:` / `-type:` the
  autocomplete lists the known types starting with the typed value (the
  built-in manifest's, plus those of other indexes' manifests from earlier
  searches); choosing completes the filter and adds a space. Word
  completions skip the filters.

**Search tips page.** `#help` (with `&idx=…` kept) shows the search tips,
linked as "Search tips" under the search box and in the footer; the same
text is `docs/search.md`. Example queries are links that run the query. The
list of app types comes from the built-in index's manifest once it is
loaded, else the six built-in apps.

**Cost** (today's index, 43 k docs, `query --built` on a copy of the live
data, 2026-11-30; GETs after the manifest): `freenet ` page 1 takes wave 1
(1 head + the dictionary), one tier wave (1 chunk) and wave 2 (6 passage
blocks): 9 chunks, 750 KB; `privacy ` page 1 needs no tier wave (14 chunks,
1.0 MB); `river chat ` 11 chunks, 0.9 MB; `search engine ` (23 k matches) 22
chunks, 1.6 MB. An unfinished last word adds its range chunk and the heads
of its 8 most frequent completions' buckets: `freen` reads 9 heads (22
chunks, 2.5 MB; 792 of the 793 docs that every completion finds); with
every completion ("Show all words …") 53 of the 128 heads (64 chunks,
10.5 MB). Chunks are cached for the session (by hash, so across
manifests too); the next page costs its tiers (if any) and passage blocks.
Passage blocks are the largest part of wave 2: the 20 hits of a page sit in
6–17 different blocks, since neighbouring doc ids are not related.

**Progress bar** (user request 2026-11-30). While a search fetches, the UI
shows a `<progress>` bar with a label of the current step ("Loading the
index…", "Fetching 3 of 7 term chunks…", "Loading snippets 2/4…", prefixed by
the index name with several indexes). Each engine announces every round trip
with its number of GETs and reports each GET as it completes; the bar is
`done / planned` summed over the indexes, and indeterminate while an index is
still fetching its manifest (nothing after it can be planned). Later waves are
planned only when they start, so the bar can step back when one is added.
Answers from the session cache announce nothing: a fully cached search shows
no bar, and neither does the idle prefetch of the next page. The indeterminate
stripe does not move under `prefers-reduced-motion`.

**Autocomplete.** As the user types, the UI waits 200 ms after the last
keystroke, then fetches the manifest and the range chunks of the unfinished
last word (from 2 chars; through the same session cache, so the search that
follows reuses them) and lists its ten most frequent completions under the
search box: the ARIA
combobox pattern, ↑/↓ to move, Enter to choose, Escape to close. Choosing
replaces the last word with the completion and a space, and searches. The
query keeps a trailing space when submitted, so a finished word is not also
matched as a prefix. A range chunk that can't be fetched shows
"Suggestions unavailable" with the error under the box.

**Failures.**

* A chunk that can't be fetched, that doesn't hash to its address, or that
  doesn't decode, and a manifest whose signature or encoding doesn't check
  out, fail that index's search with an error naming it (`head chunk
  1a2b…`). With one index that is the whole search; with several, see below.
  There is no "index updating" any more: a query reads one snapshot.
* A manifest of another format version fails the search with "The index has
  format vX, this UI reads vY; a matching UI has to be published".
* `clover-search query --built` fails the same way on a missing chunk file or
  one whose content doesn't hash to its name.

**Several indexes (trust list).** Anyone can run the crawler and publish an
index under their own key with the same contracts. The manifest's address
depends only on `code_hash ‖ publisher_vk ‖ "manifest"` and it lists every
chunk by hash, so the UI searches another publisher's index by knowing
nothing but its verifying key.

* *Trust list.* The publisher compiled in (`CLOVER_PUBLISHER_VK`, label
  "clover-search") is always first and can't be removed. The user adds more
  in the settings panel (gear icon): a base58 key that must decode to a valid
  32-byte ed25519 point, and an optional label (≤ 40 chars). A key already on
  the list is refused. The panel shows each index's generation, document
  count and build time from its manifest, and its last error.
* *Persistence.* The app runs in the node's sandboxed iframe (opaque origin:
  `localStorage` throws, as River notes; the shell offers no storage bridge),
  so the list lives in the URL hash next to the query:
  `#q=…&idx=<vk>[:<label>],…`, the built-in key left out, labels
  percent-encoded. The shell copies its hash into the iframe on load and
  mirrors the app's `hash` messages into the address bar, so the list
  survives reloads and bookmarks, and travels with a shared link. An `idx=`
  entry that doesn't validate is skipped with a notice naming it.
* *Querying.* Each index runs the whole pipeline above with its own engine
  and session cache, all in parallel over one node connection. That
  includes step 2: each index expands the unfinished last word with its own
  term ranges, so a completion that exists only in one index still finds
  that index's docs.
* *Autocomplete* suggests from the built-in index only (its term ranges);
  the added indexes are not asked while typing.
* *Isolation.* Indexes are independent, so an index that fails (fetch,
  signature, format or tokenizer version) shows a notice naming it, and the
  other indexes' results still show. Only when every index fails is it
  "Search failed", listing each error.
* *Merge.* BM25 scores of different indexes aren't comparable (different
  `N`, `avgdl`, weights), so each index's scores are divided by that index's
  top score (its best hit scores 1). Hits are deduplicated by link, compared
  after resolving (`freenet:X`, `freenet://X/` and `/v1/contract/web/X/` are
  one), keeping the best normalized score and that index's metadata, and
  recording every index that found it. Order: normalized score, then the
  number of indexes that found it, then the rank in the index that gave the
  score, then trust-list order. With more than one index, each result names
  the indexes that found it.
* *Paging several indexes.* The merged list of every candidate of every
  index is paged; the total is the merged count. Deduplicating by link needs
  every hit's link, so with two or more indexes each reads every tier of the
  query's terms and the passage blocks of all its hits (once per session,
  cached), not only the page's: for a query matching most of an index that
  is most of its passage store (11.6 MB for today's 43 k docs). With one
  index nothing is merged: it ranks as far as the page needs, renders in
  stages and fetches only the page's blocks.

**Name.** The product is called **clover-search**: that is the UI wordmark, the page title and the CLI binary. Internal crates keep the `clover-*` names.

**Look.** A reddish palette with clover motifs (logo, accents, result
bullets), on a background that flows red → white → green. The keyboard
focus ring is the palette's green (at least 4.9:1 against every background,
light and dark). The wordmark is clo·**ver** (red)·-se·**arch** (the same
green).

Tokenizer: Unicode word segmentation (`unicode-segmentation`), lowercasing,
NFKC, and the English Snowball stemmer applied to every pure-ASCII token, with
no language detection. This keeps docs and queries in agreement. Prefix
search works on these terms (§5, §6); fuzzy matching comes later.

### NSFW

A doc its source flags as not safe for work (so far: Radica's `is_nsfw` posts and their
comments, and every thread and post on a Calliope board its registry entry flags) has type
`nsfw` (user decision 2026-12-01): `processed.docs.nsfw`, then
`DocInputs::nsfw`, carried on the wire as an optional `nsfw` column of the doc tables (the
positions of the flagged docs; readers that predate it ignore it, so no format bump), and
a `type:nsfw` term. The UI hides NSFW results unless "Show NSFW results" is on in the
settings (it adds `-type:nsfw` to every query); shown ones carry an NSFW badge.

### Media

Every contract's state is checked for being a media file by its magic bytes (`infer`;
user decision 2026-12-01: every contract): images, video, audio, PDF. For images the
crawler also decodes the size and a 4×3 BlurHash (~30 characters) and keeps them in
`processed.media`; the index never holds a copy of the file. A contract that is nothing
but a file (unknown, app-owned, Calliope image blobs) becomes one doc of it (`PNG image,
800×600`); a doc can also preview another contract's file (Calliope posts their image's
thumbnail). In the index: the doc's media type (`type:image`, `video`, `audio`, `pdf`) is
an optional doc-table column like `nsfw`, and the preview (contract, MIME type, size,
BlurHash) an optional `DocMeta.preview`; older readers ignore both. The UI draws the
BlurHash blurred and fetches the image from the user's own node only when it is clicked
(user decision: nothing is prefetched; NSFW results the same way), as a `blob:` URL.
A loaded image opens full screen on click.

### Reader

Every doc's `DocMeta.read` (optional, older readers ignore it) names its contract, the
crawler's kind for it (`clover_extract::kinds`) and its item key. **Read** on a result
opens the reader at `#q=…&read=<contract>~<kind>~<item>` (the query stays, so Back
returns to the results and its words are highlighted). The UI GETs the contract with its
code from the user's node and runs the crawler's own extractor for that kind
(`clover_extract::read`; the extractors live in `clover-extract`, which builds for
wasm): the item and its replies (a post's comments) in full, or on request everything
the contract holds. Kinds without an extractor (unknown contracts, Atlas indexes,
pointers, zones) get the generic JSON / CBOR / text-run pull; media files give nothing.
Websites are read from their static HTML (no headless render in the browser).

Rendering (`clover_extract::rich`, drawn by `clover-ui/src/rich.rs`):

* **App text** (posts, comments, profiles, generic pulls) is Markdown (pulldown-cmark:
  tables, strikethrough, task lists; single line breaks kept). The parse becomes a tree
  the UI draws with its own elements, so no HTML is ever injected; raw HTML in a post is
  shown as text. Links resolve like result links (§5 "Links"); others are plain text.
  Images load on click like result previews: Freenet ones from the node (a bare
  contract is the image, sniffed; a path is a file in a web container), `data:` ones
  inline. Web ones are a link that opens them in a new tab: the node serves every
  Freenet page (this UI too) with a CSP whose `default-src` is the node, so they can't
  load inside it. A doc's `preview` is shown too.
* **Website pages** (`.html`/`.htm` in the archive) show as themselves in an iframe
  sandboxed with only `allow-popups` (no scripts, no same origin), from a `srcdoc`:
  ammonia cleans the page (no scripts, handlers, forms, frames, `<link>` other than
  stylesheets, `javascript:` URLs; the site's `<style>`, stylesheets, classes and
  `style` attributes stay), query words are wrapped in `<mark>`, `freenet:` links point
  at the node, and a `<base>` at the site's directory on the node plus a CSP meta
  (`default-src 'none'`, images/styles/fonts only from the node and `data:`) keep every
  fetch on the node (the node's CSP, which `srcdoc` inherits, would block the web
  anyway). Our small stylesheet comes before the site's, so the site's wins. Images on
  the web are counted and the reader says they are not shown. The node URL comes from
  `location.href`: the UI's sandbox makes `location.origin` `"null"`.

Decoding runs in a module Web Worker (`clover-ui/src/worker.rs`) running the UI's own
wasm, whose `main` serves reader jobs there instead of launching the UI; the page
shows a progress bar from the archive's compressed bytes read. The worker starts from
a `data:` URL (the UI's sandbox, an opaque origin, refuses `blob:` worker scripts),
imports the wasm-bindgen module by absolute URL (the node sends ACAO `*`) and passes
the wasm's absolute URL (from the page's resource timing), because the module's own
start-up fetch uses a node-relative path. If no worker can start, it decodes on the
page (logged). `read_item` returns the docs and only the item's page HTML: looking
up every page re-decoded the archive per page (157 s for a 3668-page site). A whole
contract is drawn 50 docs at a time.

With the "Reader side by side" setting, windows at least 1100 px wide show the
results left and the reader right (narrower ones show the reader alone).

### Search SDK

Other Freenet sites can embed clover-search. The UI's web container also holds
`/search.js` and `/sdk/` (the `clover-search-sdk` wasm and its wasm-bindgen
glue), built into every UI deploy by `scripts/post-build.sh` →
`scripts/build-sdk.sh`. Every site is served by the visitor's own node and the
node's sandbox CSP allows any path on that node, so a site embeds it by path:

```html
<script type="module" src="/v1/contract/web/<UI contract>/search.js"></script>
<clover-search placeholder="Search Freenet"></clover-search>
```

or calls the API: `import { search, complete } from "/v1/contract/web/<UI contract>/search.js"`.

* **The engine is the UI's.** `clover-engine` holds the query path the UI runs
  (manifest, chunks verified by hash, ranking, multi-index merge), so the SDK
  ranks exactly like the UI. It searches the built-in index (the compiled-in
  publisher, as the UI's default trust list) with `Mode::Exact`.
* **The node is the visitor's.** The SDK opens its own WebSocket to the node
  with the embedding page's auth token (`window.__FREENET_AUTH_TOKEN__`), GETs
  only, retried like the UI's.
* **What it returns.** `search(query, {page})` → `{query, page, pages, total,
  totalExact, approximate, words, hits}`; a hit is `{title, link, href, external,
  kind, ts, author, snippet: [{text, match}], contract, contractKind}`: `contract`
  is where the doc lives (its `ReadRef`, so a social post's feed rather than the
  app site its link opens; the link's contract without one). `link` is the doc's
  own (`freenet:…` or a web URL), `href` where it opens (a node path, or the web
  URL). Snippets come as runs, never markup.
* **`<clover-search>`** draws a search form and results in a shadow root, with
  `textContent` only (no index text is parsed as HTML). Attributes `query`,
  `placeholder`, `limit`, `types` (space-separated; each search adds a `type:`
  filter per type, so only docs of one of them match), `target` (default `_blank`: a new tab escapes the
  page's sandbox and the node opens the result in its own shell); events
  `clover-search-results` and `clover-search-error`; CSS custom properties
  `--clover-search-*` and `::part`s for styling; a "more results" link to the UI.
  A click on a result fires the cancelable `clover-search-select` (detail
  `{hit}`), then calls `element.onSearchSelect(hit, event)` if set; either takes
  the click over (the handler returns `true` to let the link open).
* **Docs.** `/sdk.html`, next to `search.js` and linked from the UI's footer
  ("Embed search on your site"), documents all of this with a live demo, its
  snippets naming the contract path the page is served from.
* **Trust.** Loaded code runs with the embedding page's powers (its node
  connection, token and delegates), and the file changes with every UI deploy:
  sites that care pin it with `integrity`.
* **Tests.** `scripts/sdk-e2e.sh <dist>` runs the Playwright test in
  `crates/clover-search-sdk/tests/e2e` inside the UI's own sandboxed page on the
  user's node against the live index, serving a fresh build in place of the
  deployed files; without an argument it tests the deployed `/search.js`.

### Settings

Settings are kept on the user's node by the settings delegate (`clover-settings`), a
generic key/value store like River's chat delegate: values under
`<web app contract id>:<key>` in the delegate's secret storage, so another web app
can't read them; other delegates are refused. `Export` returns every key (the
delegate keeps their list), `Import` stores a set. The UI embeds the committed
`delegate.wasm` and registers it on every connection, waiting for the node's
confirmation before its first request (freenet/river#709). Its key is the hash of the
wasm, so rebuilding is a new, empty delegate: `scripts/build-settings-delegate.sh`
only on purpose, and a test pins the key. Settings move between nodes and delegate
versions by Export / Import (a JSON file) in the settings panel.

Stored: `idx` (the trust list), `nsfw`, `side`; for content reports (§14) also
`report-key`, `viso` and `viso-pending` (never written to an export file: they sign reports as this user). On load they are added to the URL hash
where it has no `idx=` / `nsfw=1` of its own (a link's settings apply to its visit);
they are saved only when the user changes a setting, never from a link.

**Delegate generations.** Earlier delegates are listed in `settings::LEGACY_DELEGATES`
(code hash and key, newest first; append the outgoing one before rebuilding, never
remove one), like River's `legacy_delegates.toml`. When the current delegate's `Export`
comes back empty, the UI asks each legacy delegate (the node still holds it from when it
was current; one it does not hold answers an error and is skipped) and `Import`s the
newest non-empty answer into the current one, then sets `migrated` so the search runs
once.

### Search history

The settings delegate also keeps the search history, per web app, under
`<origin>\0history`: `HistoryAdd` (a query goes first, moved there if already in,
at most 20, blank ones ignored), `HistoryRemove` (one query), `HistoryClear` and
`HistoryGet`, each answered with the whole list. `Export` carries it and `Import`
adds it after the current history, so the export file has `history` next to
`settings`. Every search records its query; clicking the empty search field shows the
list ("Recent searches") with a × per query, "Clear history", and the note "Search
history is local to your node".

### Node connection

The UI connects on load and, whenever the connection is lost, reconnects in the
background (1 s, doubling to 30 s); requests in between still connect at once. Right
of "Top sites" a dot and a word show it: green "Connected", red "Connecting..." or
"Disconnected". A GET that the dropped connection or the network fails
(including "not found") is tried again, up to 4 times 1 s, 2 s, 4 s apart; a 90 s
timeout or a refused auth token is final. The node's shell injects a
link interceptor that turns every same-origin link click into a shell navigation,
which closes all the app's sockets; the UI's own `#…` links carry
`data-freenet-no-intercept` so they stay in-page.

### Top sites

The build ranks every website with at least 30 words of indexed text by link-graph
PageRank (§4; ties: more docs, then id) and publishes the top 100 as one `TopSites` chunk (kind 6), referenced
by the manifest's optional `top_sites` field (readers that predate it ignore it). Each
entry: id, title and opening text of its `index.html` doc (else its first), link,
aliases, source repo, doc count. The UI shows it at `#top` (user decision 2026-12-01):
"Top sites" next to "Search tips" and in the footer. With several indexes, each index's
list is shown on its own under the index's name, in trust-list order (not merged: each
ranks by its own link graph); an index whose manifest has no `top_sites` says it was
built before top sites existed.

### Link graph

The build publishes the crawl's link graph as `LinkGraph` chunks (kind 7), listed in
order by the manifest's `graph_parts` (builds before 2026-12-06 wrote one chunk, the
optional `graph` field): as few as fit the chunk limit, each holding consecutive nodes and
the links from them, with the whole graph's node indexes, so the UI puts them back
together by concatenating (user decision 2026-12-06: at ~17k contracts and ~112k links
it outgrew one chunk). It holds every processed contract that is not blocked
(id, its main doc's title, its kind, its PageRank) and the links between them
(`edges`, deduplicated, no self-links). Contracts only seen as links, never fetched, are
left out (user decision 2026-12-02); the current crawl gives ~1.5k nodes and ~5.4k links,
~80 KB compressed. The UI loads it at `#graph=<id>` ("Link graph" next to "Top sites",
and a "Graph" link on every result, centred on the result's contract); with several
indexes their graphs are merged by contract id. The page draws the contract in the
middle, the contracts it links to on the right and those linking to it on the left (the
14 best ranked per side; both ways drawn once, on the right, with a green line), and lists
all of them below; any of them recentres. `#graph` alone starts from the 25 most
linked-to contracts.

### Author names

Results and the reader name authors instead of showing their keys. Every extractor can
give names: `Extracted::names` (`AuthorName`: a `Doc::author` key and its display name),
stored per contract in `author_names` and replaced when the contract is processed again.
Today Radica feeds, Freebird feeds and Asocial stores give their owner's profile name;
authors who opted out (`#noindex`) give none. The build publishes them as one
`AuthorNames` chunk (kind 8, sorted by key), referenced by the manifest's optional `names`
field: an author named by several contracts gets the first contract's name (by id), none
come from blocked contracts or for blocked authors, and names are cut to 64 chars. The UI
loads every trusted index's names once a search or the reader is shown (the first index
naming an author wins) and shows an unnamed author as the start of their key; the full
key stays in the tooltip.

### LLM summaries

The settings' "Show titles and descriptions written by an LLM" (setting `llm`) shows a
result's LLM title (inline in tier A as `Display::llm_title`) and description
(`DocMeta::llm`, in its passage block) in place of its own title and snippet. The LLM's
tags are always shown, as badges.

### Error reports

The node's sandbox keeps the UI from reaching Sentry (`connect-src` is the node), so
errors go through [sentry-relay](https://github.com/free-network/sentry-relay): with
"Send error reports" on (setting `reports`, off by default, offered only when the UI
was built with `CLOVER_SENTRY_RELAY`), a panic or an uncaught error/rejection becomes
a Sentry event, sealed to the relay (HPKE with X-Wing, X25519 + ML-KEM-768) and pushed
into the `clover-search` source's inbox contract, found through the relay's pointer.
The relay daemon forwards it to the `clover-search-frontend` project and acks it, which
removes it from the inbox. Events carry the message, the panic location and the JS
stack, never the page address (it holds the search); at most 10 per page load. Panics
in the reader worker are not reported. The capture and the events are sentry-relay's
`browser` module; each deploy uploads the wasm's DWARF to Sentry and ships it stripped
with a build id (`deploy.toml`), so wasm frames are symbolicated to function, file and
line. (binaryen cannot process the DWARF, so that build skips wasm-opt; stripped and
compressed it is no larger than the optimized one.)

## 7. Seeds

Every contract id found in the source trees, in `seeds.toml`:

| Id | What | Found in |
|---|---|---|
| `E4m5WbaC4cdbpDjL82WfYUnrM9iMnfaaN8Tsn7UHPMjZ` | freenet.org | node home page |
| `CaK7kGohya2cLhoXQTLgBsrjDVLZKszD6ktexjRSaXCf` | Freenet blog | River official room description |
| `771DvtPMwt2PumPyrFvsz7fpvU1gogcmb5qtS1yYEEH9` | Atlas (UI); its index contract is resolved through Atlas's pointer record | node home page |
| `raAqMhMG7KUpXBU2SxgCQ3Vh4PYjttxdSWd9ftV7RLv` | River web container | node home page, River `FREENET.md` |
| `122f6AR7PyF8d8mhczuNQM4xrLtBf5t8g2iB7PEVT7KC` | Freenet Mail (site only) | node home page |
| `EqJ5YpEEV3XLqEvKWLQHFhGAac2qXzSUoE6k2zbdnXBr` | Delta | node home page |
| `DLog47hEsrtuGT4N5XCeMBG45m4n1aWM89tBZXue2E1N` | Ghostkey Identity Vault | node home page, Freebird |
| `8nXH9SDHE28yPVbudRJDnf3mJi1AFZeV9EYGsqeya1Nv` | Freebird web app | Freebird `common/src/attestation.rs` |
| `9fGcxYMNAdMET8h9mBsBobCHqHKV2YzxCfAN68rB8JBQ` | Freebird directory (current build) | Freebird `ui/src/keys.rs` |
| `Lci4MiN15tQ41PKqkzbj2mi9qXMuphQG8vU4tqt5CJG` | Freebird directory (live build) | Freebird `ui/src/keys.rs` |
| `CDC7PTxNxfaNnJ3RJs8UrNHTScpT2NTujhvUiwirVejE` | FreeNames site (registry/zones derive from code hashes) | FreeNames docs |
| `H95nuEskNdZkteREY4fVRVQyj3cjiG5iNJcQM64pFK8p` | unknown app (🌦️ link) | River official room description |
| `HhGmKLAhGSpwUx46eTDnjxiAvaWtMSfMDQek8hwSUpnT` | FreeNames registry (names → owner personas → zones) | derived from the registry code hash and admin key (`freenames::registry_id`) |
| `BhhLhAiMAcZaSEJ31Zwri59D3F3E112DY6w3J51iLJT9` | asocial portal (site; shows the catalog `asocial`) | asocial `README.md` |
| `6bbcj4xCtDmKztYJrWrrrkvXMQXTrhyP75BzxjBRiUdv` | asocial catalog directory `asocial` (publishers → works, profiles, discussions) | derived from the records contract code hash and `directory_parameters("asocial")` (`asocial::directory_ids`) |
| room owner `4uNUKFzZQCnzo4K2ecZ16cMsYEEfoaRS35z6exEsbvm4` | River Official room (name and description only); `[[river_room]]`, its room id follows the current room code hash | River `ui/src/short_handle.rs` |

The Freebird directory ids are also derived in code
(`freebird::directory_ids()`) and enqueued on every run, whatever
`seeds.toml` says. The asocial directory id is derived in code as well
(`asocial::directory_ids()`), but only enqueued through `seeds.toml`; a test
checks it is there.

Pointer records used to resolve current code hashes (`[[pointer]]`, not
indexed; fetched at the start of every run, see §3 "Pointers"):

| Id | Pointer |
|---|---|
| `Ai4VLoC2jGdhpcB2UU8VPo3efUoxjm1Ju9VKXqRC63Az` | River `river.room-contract` |
| `6qF2H5JRPBxbKC45UtPnzdDzyfsejYFW1UwDLGDU66mu` | River chat delegate (listed, not used) |
| `BwsKx5iDhjBJGDNAPtZbbC9f6twDAUrnb2Yh1D6Wng2K` | Atlas `atlas.index-contract` (Atlas `FREENET.md`) |
| `6a8ZBaFft9wVFd1mAWVRRZepXXrnQNzRCD5tqM71hBm5` | Delta `delta.site-contract` (Delta `FREENET.md`) |

Known source repos (`[[source]]`, confidence high): River web container →
`freenet/river`, Freebird web app → `skandragon/freenet-freebird`, FreeNames
site → `scobru/freenames`, Atlas UI → `freenet/atlas`, freenet.org →
`freenet/web` (named as the freenet.org site repo in freenet-core's
`open_link.rs` and `operations.rs`), asocial portal → `gitlab.com/porky11/asocial`.

**Node cache.** At the start of every crawl run (and every 30 minutes during
a long run), the crawler asks our node for every contract it currently hosts:
`NodeQuery::NodeDiagnostics` with `contract_keys` left empty returns them as
`contract_states` (freenet-core `p2p_protoc.rs`, `collect_contract_states`).
These are enqueued as seeds with `found_via = node-cache`. They include
contracts the network routed through our node, so they reach well beyond our
own links. (`NodeQuery::NeighborHostingInfo` would also list neighbours'
contracts, but the node doesn't implement it yet.)

`clover-search seeds add <id|link>` adds more seeds by hand.

## 8. Policy

* Index only public content. Encrypted state is never decrypted or stored.
* River: room name and description only.
* Honour the opt-outs in §3.
* The index is signed with our key, so we are its curator. A `blocklist`
  table (by contract or author) keeps spam and abuse out, and is applied at
  build time.
* Users report content (§14): accepted reports force the NSFW flag or keep a
  contract or doc out of the index.
* Licensing: `freebird-core` is AGPL-3.0 and `river-core` is LGPL-3.0, so the
  crawler binary is AGPL-3.0. asocial's crates are MIT OR Apache-2.0. `clover-index` and `clover-ui` don't link
  either crate and can be licensed separately.

## 9. Build order

1. `clover-index` (format, tokenizer, ranking) with a self-check;
   `clover-crawl` with the SQLite store and the website extractor;
   `clover-search crawl` and `clover-search query` working locally against our node.
2. Freebird extractors (directory, feed, inbox).
3. River room extractor (name and description).
4. `signed-shard-contract` in `~/freenet-shared`, plus `clover-search build` and
   `clover-search publish`.
5. `clover-ui`, deployed with `deploy-tool`.
6. Done after the first release: the Delta and asocial extractors, prefix
   search, the multi-indexer trust list, and recurring crawl and publish
   (NixOS module).
7. Blocked: Atlas descriptor export. Atlas's index is root-signed and
   curated, and its open descriptors and self-submission are still at the
   RFC stage, so there is nothing to write to yet.

## 10. Open questions

* Freebird deep links: does the UI route to a single peep? If not, results
  link to the author's profile.
* Real GET latency per chunk size on the live network decides the chunk
  sizes and the tier depths (`TIER_A`, `TIER_B_END`).
* Whether the seeder's subscriptions keep every chunk hosted, and how long a
  superseded snapshot must stay subscribed (`seed --grace`, 1 day).

## 11. Decisions log

All groups below were approved by the user on 2026-11-30 ("approve all as
built"). Veto any item and it will be changed. Format v6 (§12) replaced the
shard layout: items below about term, chunk, factor, doc and prefix shards,
per-shard generations, "index updating" and re-publishing are history; the
ranking, tokenizer, types, paging and multi-index rules still hold.

Smaller choices made during implementation and accepted in bulk
(2026-11-30). Veto any of them and it gets changed.

**Index (`clover-index`)**
* ~~Score quantization on a log scale against `score_max`~~: replaced by
  query-time BM25 (format v2, user decision, 2026-11-30, §4). Postings carry
  `tf` and the proxy as `u16`s (on the wire, byte strings of big-endian
  `u16`s), the proxy quantized linearly over `[0, 1]`.
* Query-time BM25 details (2026-11-30, approved by the user 2026-11-30): field weights
  title 2, text 1, aliases 2, source 1 (integers, so `tf` and `dl` stay exact);
  the proxy is stored in each posting next to `tf` (the term shard alone must
  rank candidates, and `dl` is only in the factor shards), +2 bytes per posting
  before compression; proxy = BM25 saturation with reference length 128;
  `dl` is a plain `u32` in the factor shards; `k1`, `b` and the reference
  length are code constants, not manifest fields, because the stored proxy
  depends on them.
* Default weights: α = 1.0; the peep freshness half-life is 30 days.
* ~~Postings are sorted by proxy descending, then doc id, and truncated to
  1000.~~ Format v5: every posting, in doc-id order, chunked (see "No caps"
  below).
* `candidates` skips a term whose shard is missing and marks the result
  stale, as `rerank` does for missing factors (user decision, 2026-11-30).
* Per-shard generations: every shard carries the generation in which its
  content last changed, and the manifest lists the expected generation of
  every shard as plain `Vec<u64>`s per kind (user decision, 2026-11-30).
  Readers reject a manifest whose lists don't match the shard counts or that
  names a generation newer than its own.
* Snippets are truncated to 200 chars by the builder; the format doesn't
  enforce it.
* Prefix search (user decision, 2026-11-30: prefix shards, autocomplete,
  expansion of the last word, format v3). Details approved by the user (2026-11-30):
  * Prefixes and completions are index terms (stems), so the list shows
    `librari` and `run`, and an inflected partial word like `runni` finds
    nothing (its stem `run` doesn't start with it); surface forms would need
    a word → stem table at build time.
  * A typed prefix longer than 4 chars is looked up by its first 4 and the
    stored completions filtered by the whole of it. ~~Only the top 10 are
    stored~~: format v5 stores every completion (see "No caps" below).
  * Expansion weight 0.5 multiplies the completion's idf; ~~at most 5
    completions per query~~ every completion (format v5); the 8 most frequent, or every one on request (format v6, §6); a completion equal
    to a typed term is skipped.
  * A query is a prefix query unless it ends in whitespace or punctuation;
    the UI therefore keeps a trailing space when submitting (it used to trim
    both ends), and choosing a completion appends one.
  * Autocomplete errors (e.g. the prefix shard can't be fetched) show a
    one-line "Suggestions unavailable" under the box instead of failing the
    page; the search itself still fails loudly.
  * The build state gains `builds.n_prefix_shards` (0 for older builds, so
    the first v3 build sizes the prefix shards from 1).
* `DocKind` lives in `clover-index`; `clover-crawl` re-exports it.
* `type:` search (user decisions 2026-11-30: kinds plus source apps,
  OR-ed includes, `-type:` excludes, an unknown-type notice, type terms for
  `type:` alone, format v4; §5 "Types", §6 "Types"). Details approved by
  the user (2026-11-30):
  * `Factors.app` is an `Option<u16>` index into `Manifest.apps` (not a
    string): 1–3 bytes per doc before compression. `None` for app-owned docs
    whose app is gone (the crawler does not reclassify those contracts); the
    build report counts them (`docs_without_app`) instead of failing.
  * `apps` always lists the six built-in apps, even without docs, so
    `type:freenames` is a known type (it finds nothing: FreeNames has no
    docs); other apps only when they have docs. A new app sorts into the
    others and shifts the indexes after it, which changes those apps' factor
    shards.
  * Slug collisions are not resolved: an app named like a kind or a built-in
    app, or two apps with the same slug, are one type.
  * Type-term order uses `(1 + α·pagerank) · freshness` (not `pagerank ·
    freshness`), so docs with PageRank 0 are still ordered by freshness;
    weights are the default ones (the manifest's at build time).
  * ~~Type-only queries take the best 200 candidates (like words)~~: every
    doc of the included types (format v5).
  * `-type:` alone (no words, no `type:`) gives no results and says so.
  * The `type:` key matches in any case (`TYPE:peep`); values are
    lowercased.
  * Chips read "type: x" / "not x"; type autocomplete also uses the other
    indexes' manifests already fetched.

**Website and link extraction**
* Decompression uses `xz2` with caps of 200 MB per archive and 20 MB per
  file. Going over the archive cap fails the whole extraction. ~~An oversize
  file is skipped~~: since 2026-11-30 only an oversize file the extractor
  would just scan for links (images, fonts, other binaries) is skipped;
  pages, `.md`/`.txt`, scripts, wasm, `robots.txt` and `package.json` are
  read whatever their size, within the archive cap.
* `is_webapp` only checks the layout (lengths add up, metadata ≤ 1 KB); it
  doesn't parse the CBOR.
* Every file is byte-scanned, HTML included, and attribute values are scanned
  too after HTML decoding.
* Text under `head`, `script`, `style`, `template` and `noscript` is not
  visible text. A page's doc text is the meta description followed by the
  visible text.
* Any `Disallow: /` line in a root `robots.txt` opts out the whole site,
  whatever its user-agent group. `<meta name=robots>` is matched without
  regard to case, and any `noindex` value counts.
* An id inside a link pattern must also decode to 32 bytes and sit on a token
  boundary. If an id is seen both as a link and as a bare literal, the link
  wins.
* ~~At most 200 candidates per source contract.~~ Every candidate (user
  decision 2026-11-30, see "No caps" below).
* Code links are lowercased in full and cut to `owner/repo` (GitLab subgroups
  become `group/sub`). Subdomains such as `gist.github.com` are skipped, and a
  fixed list of non-repo paths is excluded.
* A code link must be followed by text (end of input, printable ASCII,
  whitespace, NUL or a valid UTF-8 char). In a wasm data section string
  literals sit back to back, so a URL runs into the next literals and ends
  only at binary data; such a link is dropped. (Freebird's UI wasm gave
  `skandragon/freenet-freebird_blanknoopener` from the literals
  `…/freenet-freebird`, `_blank`, `noopener`.) A URL followed by text in wasm
  still counts, and may still have absorbed a following literal.
* GitHub links must be names GitHub allows: owner 1–39 letters, digits and
  hyphens, not starting with a hyphen; repo 1–100 letters, digits, `.`, `-`,
  `_`. Other hosts are not checked beyond the scanner's character set.
* The `repository` field of the root `package.json` is read, including npm
  shorthands.

**FreeNames**
* A bare `freenet:name` is accepted, meaning `@`. Names of 32 or more chars
  are not treated as names in links, so they aren't confused with contract
  ids. The first segment must be lowercase.
* Path, query and fragment after `name/sub` are dropped.
* Targets are checked with FreeNames' loose `is_id`. Signatures are not
  verified; we only use the names as labels.
* Two records pointing at the same target give that target both aliases.

**Delta** (2026-11-30, approved by the user 2026-11-30)
* `delta-core` is a git dependency pinned to `freenet/delta@bcf0f22`. It brings
  a second `freenet-stdlib` (0.8.x, next to our 0.12) into the build.
* Markdown is parsed with `pulldown-cmark` (GFM tables, strikethrough, task
  lists, footnotes). Delta renders with `markdown-rs`, whose last release can
  panic on malformed input (Delta pins a patched branch).
* Raw HTML in a page is dropped from the text (Delta escapes it rather than
  rendering it). `[[id|Display]]` is its display text, `[[id]]` the linked
  page's title, `[[Title]]` the title.
* A page with an empty title takes the site name. The site name and
  description are not indexed otherwise, and there is no site-level doc.
* Doc ts is the page's `updated_at` (seconds → ms); no author.
* Atlas Delta resources and Delta links are enqueued under the current site
  code hash only, not the retired ones (Delta's own UI probes those to migrate
  a dormant site; we don't). Known prefixes are not stored, so after a Delta
  re-key a site is found under its new id only once whatever links to it is
  extracted again.
* An Atlas `app:delta/` resource that is not a 10-char base58 prefix fails
  the Atlas index, like a malformed River resource.
* The C10 generation predates prefix params; its states fail the id check.
* Delta sites are re-crawled daily, like websites.

**Sources**
* The directory threshold counts every contract whose cached first page of
  hits names the repo, the contract itself included; at 21 the repo is a
  directory. Only the first page (GitHub's default, 30 hits) is cached, so a repo past
  it isn't counted.
* "Linked by the site" compares normalized repo URLs with the site's
  `code_links` (any host); several linked repos are all high.
* The reason is not stored: `sources list` derives it from the cache, so the
  `sources` table and the builder are unchanged.
* Directory hits are not sources at all (not even low).

**Crawler**
* Contract statuses: `pending | candidate | ok | failed | dropped`. A
  candidate that isn't found is marked `dropped`. It **stays in the database
  indefinitely and is retried monthly**, at the lowest priority, since "not
  found" can be a transient routing miss (user decision, 2026-11-30). A real
  link, `seeds add`, or the node hosting it revives it immediately.
* Only candidates are dropped on not-found. Other contracts back off,
  starting at 10 minutes, doubling, and capped at 7 days.
* Websites and unknown contracts are re-crawled daily.
* Re-crawl intervals of the other kinds: Freebird feeds and directories and
  FreeNames hourly; Freebird inboxes, River rooms, the Atlas index and the
  pointers (also re-read at every run start) daily.
* A Freebird feed's author comes from the params stored from the GET that
  returned the code, else from `freebird_authors`; with neither the feed
  fails. A River room's owner comes the same way from its params (CBOR
  `ChatRoomParametersV1`, which the room id is derived from), else
  `river_rooms`.
* River room links and invite codes are looked for in the title and text of
  every doc (indexed or noindex), including room descriptions.
* Pointer GETs at run start don't count against `--max`.
* Back-off is per contract: 10 minutes, doubling, capped at 7 days, reset
  on success.
* **A node outage is not a contract failure.** If the local node can't be
  reached (connection refused, connect timeout, handshake failure), the
  crawler pauses, retries the connection from 5 s doubling to 5 min, and
  resumes on its own. No contract's failure count changes. Per-request
  timeouts after connecting still back off the contract (user decision,
  2026-11-30).
* Node-cache contracts are queued at depth 0, behind the seeds. A failed
  node-cache query is fatal.
* Errors fetching or extracting one contract are logged and backed off.
  Store and index errors are fatal.
* Doc ids come from `AUTOINCREMENT` in the `doc_ids` registry and are never
  reused.
* Noindex docs get no doc row (and no doc id), but their links and edges are
  kept.
* tantivy commits per contract, after the crawl database records the fetch
  and before the processed database records the result.
* Contract parameters are stored as a `params` column of `contracts` (not a
  blob), set from every GET that returns the code.
* The processed database is attached to the crawl database's connection
  (`processed_db`); table names differ between the two. A write touching both
  is two transactions, crawl first.
* `seeds add` writes to the database; `seeds.toml` is read at the start of
  every crawl.
* The blocklist is applied by contract id when crawling, and by author when
  building.
* `--once` stops when nothing is due.

**Processor versions** (2026-11-30, approved by the user 2026-11-30; §3)
* All versions start at 1; rows from before the migration have 0, so the
  first run after the upgrade re-does every contract once (offline).
* The version constants live together in `clover-extract`'s `classify.rs`, keyed by kind name,
  not in each extractor module. Pointer kinds have versions too, but are
  re-processed every run regardless.
* Only contracts with a processed row are checked. A stored contract without
  one (its extractor always failed) is retried by its next fetch, not by the
  version pass.
* A failed re-extraction keeps the old processed data and the old version, so
  it is retried at every crawl start until it succeeds (one warning per run).
* `reprocess` without `--force` on an empty or missing processed dir does the
  full rebuild (it used to; with no rows nothing would be outdated).
* Re-doing the FreeNames registry still marks every zone for re-fetch, and
  re-doing a site still marks the `unknown` contracts its app code covers, as
  processing always has; those follow-ups go through the network.

**Parallel reprocessing** (2026-11-30, approved by the user 2026-11-30; §3)
* Batches of 512 contracts per commit (index first, then one SQLite
  transaction over both databases, crawl writes included). A crash loses at
  most the batch in progress; its contracts have no processed data and are
  re-done.
* `synchronous = NORMAL` only on `processed.sqlite`, only in `reprocess`; the
  crawl database (doc id registry, frontier) keeps the default (FULL).
* Writer budget 50 MB × min(cores, 8) for every writer, the crawl's too (it
  is a cap that fills between commits, so it costs the crawl nothing); no
  free-memory probing. Before, the 50 MB total gave tantivy only 3 threads.
* rayon's global pool (one thread per core) does the preparing; results wait
  in memory until their turn, so a step's decompressed states can all be held
  at once (peak 1.2 GB RSS on the current data).
* Re-aliasing and source re-indexing rewrite committed docs only, so in batch
  mode the index is committed first whenever they happen.

**Rediscovery in reprocess** (2026-11-30, approved by the user 2026-11-30; §3)
* The crawl-start processor-version pass revives dropped candidates too (it
  re-extracts stored content, like `reprocess`), but does not rescan code
  blobs; only the `reprocess` command does.
* A code blob shared by several contracts is scanned once, its ids enqueued
  under the first contract by id (depth of that contract + 1).
* "Ids seen" counts distinct ids, the processed contracts' own excluded.
* Only `dropped` rows are revived; `failed` contracts keep their back-off.
* On a copy of the live data (2026-11-30): 2909 ids seen, 0 new, 143 of the
  144 dropped candidates revived.

**Operations (NixOS module, 2026-11-30, approved by the user 2026-11-30)**
* System units with a configurable `user`, not user units or home-manager:
  the machine has no home-manager, and the Freenet node only needs to be
  reachable on 127.0.0.1:7509, whoever runs it. The default user
  `clover-search` is created as a system user with data in
  `/var/lib/clover-search`; set `user` and `dataDir` to reuse an existing
  data dir.
* Publish daily. ~~Re-publish unchanged shards older than 3 days~~: v6 keeps
  published chunks hosted with the `clover-search-seed` service (§12).
* `sources search` weekly, 10 contracts per run (the CLI default), and only
  when `environmentFile` is set.
* `sources search` stops the crawler for its run and starts it afterwards
  (`Conflicts=` + `ExecStopPost=`); this also starts a crawler that was
  stopped by hand.
* `build` and `publish` share one oneshot unit; a failed build skips the
  publish.

**Several indexes (UI, user decision 2026-11-30 to build it; details approved by the user 2026-11-30)**
* The built-in publisher is always searched and can't be removed; `idx=`
  lists only the added ones.
* Persistence is the URL hash only (no storage works in the sandboxed
  iframe; a delegate would work but needs its own wasm and deployment).
* Merge: scores divided by each index's top score. Hits of different indexes
  are deduplicated by resolved link, best score wins, and ties go to the
  number of indexes, then rank, then list order. A link that some index uses
  for several docs (every record of an app without source links to the app's
  root) doesn't name a doc, so the title joins the key there. Hits of one
  index are never merged. (Fix 2026-11-30: before this, all records of an
  app collapsed into one result, e.g. `type:freefold-freenet`.)
* A failing index is a per-index notice, not a failed search (an exception
  to "fail the whole search": the indexes are independent). All failing is a
  failed search.
* A bad `idx=` entry (invalid key, duplicate) is skipped with a notice; the
  next edit in the panel rewrites the hash without it.
* Labels: optional, ≤ 40 chars, no control characters; without one the key
  is shown as `abcd…wxyz`. The built-in index is labelled "clover-search".
* Index status in the panel comes from the last search (the manifest isn't
  fetched just for opening the panel). Autocomplete also fills in the
  built-in index's manifest (footer and panel) before the first search.
* Autocomplete suggests from the built-in index only (accepted by default,
  2026-11-30): one prefix-shard GET per keystroke pause instead of one per
  index, and no merging of completion lists. Completions that only an added
  index has are not suggested, though the search still expands with them.

**asocial** (2026-11-30, approved by the user 2026-11-30)
* asocial's own crates are a git dependency pinned to commit `44b6b92`
  (rather than trimmed copies of the wire types as for Freebird): the
  formats, hide and deletion rules and the store checks are theirs. It adds
  a second ed25519-dalek (3.0) next to ours (2.2). Only the records contract
  wasm is vendored; site generations come from the crate's
  `SITE_GENERATIONS`.
* One kind, `asocial-store`, for every store, re-crawled hourly; the store
  type comes from the parameters, not the code hash.
* An asocial store without stored parameters fails: no map from ids to
  parameters is kept (Freebird keeps one for authors).
* Known catalogs: `asocial` only (the live portal's). The command line's
  default catalog `main` and the old single-store catalog `catalog\0asocial`
  are not seeded.
* Works are `Page` docs with the kind word (game, tool, picture, sound,
  video, link), description and tags as text and the publication time as
  `ts`; playlists are `Page` docs; comments are `Peep`s titled "Comment on
  <work title>" or "Comment on the page of <key>". Authors are base58 keys,
  not profile names (a name lives in another contract).
* Unlisted works are noindex and their site and discussion are not
  followed; withdrawn works give nothing but their move pointers.
* Comments on person pages are indexed (the README calls that section
  public). Comments the page owner hid, with their answers, are not; hides
  in community stores are not read (communities are not read at all).
* Reposts (a quote without text) give no doc; their quote is followed.
* Profile text includes the public fields (`key: value`) except `asocial.*`
  portal settings. Trusted and followed people are followed; blocked and
  ignored ones are not.
* Communities, lobbies, handlers, trophies, scores and account moves
  (`successor:`) are not read. Direct messages and private stores are never
  decoded.
* No opt-out of asocial's own; the Freebird `#noindex` convention is not
  applied to asocial profiles.

**No caps, paging (format v5)** (user decisions 2026-11-30: numbered pages;
"no caps on anything, make sure everything is findable"; large terms in
chunk shards; paging over the merged list of several indexes; `query --built
--page`). Every limit in the code, and what became of it:

| Limit | Where | Now |
|---|---|---|
| 1000 postings per term (`MAX_POSTINGS`) | index format | **removed**: every posting, chunked past 8192 |
| 200 candidates (`N_CANDIDATES`), also for `type:` lists | query | **removed**: every matching doc is ranked |
| 10 completions stored per prefix | prefix shards | **removed** from storage; the dropdown still shows 10 (`MAX_COMPLETIONS`) |
| 5 expansions of the last word (`MAX_EXPANSIONS`) | query | **removed**: every completion |
| top 20 results (`RESULTS`), top 20 merged | UI | **paged**: 20 per page, every page reachable |
| top 10 of `query --built` | CLI | **paged**: 20 per page, `--page n`, total printed |
| 5000 docs per app contract (`MAX_DOCS`) | generic extractor | **removed** |
| 20 KB text per app record (`MAX_TEXT`) | generic extractor | **removed** |
| 200 candidate ids per source (`MAX_CANDIDATES`) | link scanner | **removed** |
| 20 MB per archived file (`MAX_FILE`) | website extractor | **narrowed** to files only scanned for links |
| 200 MB per archive (`MAX_UNPACKED`), 1 KB container metadata | website extractor | kept: decompression-bomb guard, container check |
| 64 MiB decoded payload (`MAX_DECODED`) | shard decoding | kept: shards are ≤ 768 KB compressed, so nothing legitimate comes near it |
| p95 512 KB per shard kind, 2²⁰ shards per kind (`MAX_SHARDS`) | builder | kept; new hard maximum 768 KB per shard (`MAX_SHARD_BYTES`) |
| snippet 200 chars (`SNIPPET_CHARS`), generic title 80 chars (full string stays in the text) | builder, generic extractor | kept: presentation |
| word ≤ 30 chars, embedded JSON within 64 bytes, 4 levels of descent | generic extractor | kept: heuristics for what is text or a record collection; nothing is dropped (the rest goes to the contract's own doc) |
| prefixes of 2–4 chars | prefix shards | kept: a 1-char last word is not expanded; a longer one is filtered by all of it |
| 40-char trust-list labels | UI | kept: presentation |
| crawl batch (`due` limit), `sources search --limit 10`, retries, back-off caps, `--max-fetches` | crawler | kept: scheduling; every contract gets its turn |
| `tf` saturates at 65535, PageRank in a byte | index format | kept: precision, not findability |

Decisions needing approval (each the smallest reversible option; veto any):
* **Chunk layout.** One constant, 8192 postings, for a term entry's own
  postings and for each chunk; chunks are named `tc/<xxh3(term) hex>/<k>` and
  their generations live in the term entry, not the manifest (the manifest
  stays the same size; the publisher finds the chunks in the term shards and
  sends them before the term shards). Postings are now in doc-id order (was:
  proxy order), so new docs land in a term's last chunk and doc-id deltas
  compress better; the proxy only orders candidates without factors.
* **Hard maximum 768 KB per shard** for every kind (shard counts double
  until it holds; a chunk over it fails the build).
* **Exact order by fetching every candidate's factor shards** (the simplest
  correct option): today one 158 KB shard covers all 43 k docs.
* **Every completion is stored and expanded.** Prefix shards grew from 8
  shards / 3.8 MB to 16 / 5.7 MB. A short unfinished word now reads many
  term shards (`fr`: all 32, 9.8 MB; `freen`: 26, 8 MB; v4: ≤ 6). A
  finished word (trailing space) is unaffected.
* **Several indexes fetch all their hits' doc shards** to merge by link
  (one index fetches only the page's).
* **Website files over 20 MB** that are only scanned for links (images,
  fonts, binaries) are still skipped; text, pages, scripts and wasm are not.
* **No cap on candidate ids** enqueues many more contracts: a reprocess of
  today's crawl took the frontier's candidates from 1 929 to 50 095, 35 295
  from one website (`5cdjJ85t…`) and 13 628 from another (`B8Y3M8Z3…`).
  Each costs the crawler one GET.
* A page number past the end shows the last page (the hash keeps the
  number). Submitting a search (even the same words) goes to page 1; "Try
  again" keeps the page. The count reads "N results · page p of P"; the
  pager shows the first, the last and two pages either side of the current
  one, with `…` for gaps of more than one page.
* `query --built` prints 20 per page (was the top 10) and a first line
  "N results, page p of P"; `--page` needs `--built`.

**Rendering (2026-12-01, user decisions; §13).** Headless Chromium renders every
website weekly in its own service; read-only proxy with axum + tokio-tungstenite
(not Pingora); exploration follows links and `#` routes and clicks buttons; renders
merge with static extraction as in §13's table, app records and views both kept with
covered views dropped.

**Top sites (2026-12-01, user decision).** A `#top` page of the 100 websites with
the highest link-graph PageRank, published as one chunk (§6 "Top sites").
With several indexes the page shows each index's list under its name rather than
merging them (the simpler of the two options the user offered).
A site needs 30 words of indexed text to be listed (user request 2026-12-01): links are
found by scanning text, so a `<script src>` counts like an `<a href>`, and a shared nav
script every page of a series includes otherwise ranked #2.

**Radica (2026-12-01, user decisions).** Radica feeds and logs are crawled, current
generation only (Radica's UI carries older feeds forward): posts, profiles and comments
are indexed, linked by Radica's own permalinks; logs only lead to feeds. Posts the
author flags `is_nsfw` get the new `nsfw` type and are hidden by default (§6 "NSFW").

**Calliope (2026-12-01, user request).** Calliope's boards and threads are crawled
from its `@boards` registry and built-in boards, with ids derived as its `app.js` does
(contracts as reconstructed in `freenet-rev`): boards, threads (title, preview) and posts
are indexed, linking to `#/b/<board>` and `#/b/<board>/t/<thread>`. Chat rooms are not.

**Media and Pixie (2026-12-01, user decisions).** Every contract's state is checked for
being a media file; images carry a BlurHash; results show it blurred and fetch the image
from the user's node only on click, NSFW ones too (§6 "Media"). Pixie's public images and
albums are indexed (every released generation); encrypted ones are not. Repos the user
names for apps go into `seeds.toml` as `[[source]]` entries (Radica, Pixie).

**Reader (2026-12-01, user decisions).** "Read on clover-search" fetches a doc's
contract live in the browser and extracts it with the crawler's extractors (moved to
`clover-extract` so they build for wasm; web archives decoded with pure-Rust
`lzma-rust2`), shows the item and its replies with a link to the whole contract, in a
reader view whose URL holds the query and `read=`, with the query's words highlighted.
Contracts without an extractor get the generic pull (§6 "Reader").

**Reader rendering (2026-12-02, user decisions).** App text renders as Markdown with
click-to-load pictures like result previews; website pages render in a sandboxed
iframe, cleaned with ammonia, with an injected stylesheet; web images and resources
are blocked until the user clicks to load them. The node's CSP forbids loading them
inside Freenet pages, so the click opens a web image in a new tab, and a page's web
images are only counted (§6 "Reader").

**Reader worker, settings delegate, side by side (2026-12-02, user decisions).** The
reader decodes off the main thread with a progress bar. Settings (trust list, NSFW,
side by side) are saved by a key/value delegate on the user's node, like River's; all
three are stored, its wasm is committed so its key stays stable, and Export / Import
moves them to another node or delegate version. The reader shows beside the results
(results left) when the setting is on and the window is at least 1100 px wide. The UI
reconnects to the node by itself and shows a red/green connection dot (§6 "Settings",
"Node connection").

**FreenetTube (2026-12-02, user decision).** Craftworks video references in websites
(FreenetTube, `demo/tube` of github.com/craft-ec/craftworks) are indexed from their
`video.json` as `type:video` docs linking to the page that plays them. The film's
encrypted, coded `piece` contracts are not read: no poster frame, no playback in the
reader. A doc can now carry its media type itself (`Doc::media`, `docs.media`) when no
previewed file gives it.

**Link graph (2026-12-02, user decisions).** The crawl's link graph is published with
the index and browsable on its own page, centred on one contract with its neighbours
drawn around it and listed (not the whole graph at once); results get a "Graph" link.
Only crawled contracts are in it (§6 "Link graph").

**Search history and delegate generations (2026-12-02, user request).** The settings
delegate keeps up to 20 searches (newest first, a repeat moves to the front), exported
and imported with the settings, shown under the empty search field with a note that it
stays on the user's node. Delegate rebuilds carry data over from earlier generations as
River does (§6 "Settings", "Search history").

**Author names (2026-12-06, user decisions).** Results and the reader show authors'
display names, from a names table published with the index (not fetched live from the
authors' own contracts); every extractor can add names to it (§6 "Author names").

**Link graph in chunks (2026-12-06, user decision).** The link graph outgrew one chunk;
it is cut into as many as fit and still holds every crawled contract (§6 "Link graph").

**Sentry (2026-12-06, user decisions).** The `clover-search` binary reports errors,
panics, spans and logs to the `clover-search-server` Sentry project when `SENTRY_DSN`
is set (module option `sentryDsn`; traces sampled at 0.1 in release builds). The UI
reports only by opt-in, through sentry-relay (§6 "Error reports"): a Freenet inbox
contract per source, reports sealed with a throwaway X-Wing (X25519MLKEM768) HPKE key
so only the relay's public keys are published, cleaned up by the relay's signed acks,
and found through a freenet-migrate pointer contract; one relay daemon serves many
sources, each forwarded to its own DSN. Published as `free-network/sentry-relay`.

**LLM judgments (2026-12-06, user decisions).** Every indexed doc is summarized and judged
by an LLM during the crawl, through swiftide's structured prompt (DeepSeek
`deepseek-flash`). The raw answer is crawl data; processing merges it, the build scores
it. Static quality is half PageRank percentile, half LLM relevancy; tags are ranked
like titles. The judge may read the rest of the doc's own contract through tools, and
nothing outside it. Summaries are in English; titles ≤ 120 chars, descriptions ≤ 1200, ≤ 10
tags of ≤ 20 chars. An `LLM_VERSION` bump re-judges gradually. Retries back off like
fetches. A UI setting swaps in the LLM's title and description; tags show as badges.
Format v7.

**LLM judgment v3 (2026-12-07, user decisions).** From a review of 19k v2 answers: docs
without text of their own get a fixed answer without a call; tags are topics only (≤ 32
chars, form words dropped); titles and descriptions follow one labeling standard about
the subject, never its form or source; descriptions ≤ 300 chars; a lead-only article is
complete and a redirect unreadable; `original` is split into `template` (10 points) and
`copy` (5), so a faithful mirror keeps the template points. v2 answers stay in use until
their contract is re-fetched. Website redirect pages (`<meta http-equiv="refresh">`)
link to their target, so their title works as an alias of it (extractor v4).

**LLM spend limit and queue order (2026-12-07, user decision).** At most $0.50 per
sliding hour on LLM requests, priced from each response's token usage and kept in a
table so it survives restarts. The queue gives every contract its first docs before more
of any one, ordered by PageRank.

**Feed kind and page timestamps, for rss-reader (2026-12-08, user decision).** The
feed reader in `~/rss-reader` reuses this crate's extractors, so feed parsing lives here:
a `feed` kind for bare states that are RSS / Atom / JSON feeds (`clover_extract::feed`,
`FEED_VERSION` 1, classification v8), and website pages get the date the page states
(extractor v5). `feed::parse` also takes feed files read out of web containers, which
this crawler does not index separately.

**Search SDK (2026-12-08, user request).** Other Freenet sites embed clover-search
through `/search.js` in the UI's web container (§6 "Search SDK"): `search()`,
`complete()` and a `<clover-search>` element over a small wasm module, with a
permanent Playwright test. The query path moved from `clover-ui` into `clover-engine`,
shared by both (the UI keeps its `crate::engine::…` paths through re-exports), and
`deploy.toml`'s post-build step became `scripts/post-build.sh` (the Sentry debug files as
before, then the SDK build).


## 12. Index v6 (as implemented, user decision 2026-11-30)

This adapts the architecture proposed in `freenet-search-architecture.md`
(sharded index, two network waves) to the decisions above. It follows the v5
work (pagination, no caps on findability). §4–§6 describe the result; this
section records what was adopted, how, and what it measured.

**Adopted, as built**
* **Content-addressed, immutable chunks plus a signed snapshot manifest.**
  `chunk-contract` in freenet-shared (trunk `0a03cbe`; code hash
  `Gbex8Wq2neZHeFv5nGdiDnvKSWvyQHimqphvEtrx2A6d`): params `blake3(state) ‖
  kind`, `validate_state` checks the hash, merge is a no-op. The manifest stays
  a `signed-shard-contract` instance (`publisher_vk ‖ "manifest"`, highest
  version wins) and lists every chunk by role (§5). One snapshot per query;
  generations and "index updating" are gone, a hash mismatch is a hard error.
* **The indexer subscribes to keep every live chunk hosted:** `clover-search
  seed`, a long-running service in the NixOS module, replaces the 3-day
  re-publish; 450 subscriptions per connection; superseded chunks are dropped
  after a grace period (1 day). Bookkeeping in `build.sqlite` (`chunks`,
  `snapshots`; append-only migration 4).
* **Two waves per query**, query-time scoring kept: wave 1 = the bucket heads
  (tier A with every doc's `tf`, `dl`, PageRank (log-quantized, 64 levels),
  kind, app and `ts` inline, plus titles and teasers) and the dictionary;
  exact BM25 × PageRank × freshness on the client; wave 2 = the passage
  blocks of the page's rows. Factor and doc shards are gone.
* **Impact tiers, without caps.** Tier A = a term's best 32 postings by
  impact (in the head), tier B = the next 480, tier C = the rest, both packed
  per bucket into tier chunks of 32 768 postings. Every piece carries a bound,
  so the client reads tiers only until the page's order is provably exact
  (§6 step 4); the UI shows "Order approximate" until then. Every doc stays
  reachable: `type:website` lists all 42 014 website docs over 2 101 pages,
  `type:freefold-freenet` all 247 over 13 pages, each doc on exactly one page.
* **A passage store:** passages of 100–300 words; postings point at
  `(doc, passage)`; the snippet is the best passage, highlighted on the
  client. Blocks of ~256 KB CBOR are compressed with a zstd dictionary trained
  on the corpus (C `zstd`'s trainer; the UI decodes with `ruzstd`, whose
  dictionary support works in wasm: same code, tested natively).
* **Term-range boundaries in the manifest**, not an FST; each head carries
  its own term dictionary (its entries); completion reads the ordered ranges,
  which replace the prefix shards; posting data stays in hashed buckets.
* **Client:** the next page is prefetched a second after a page is shown;
  passage blocks are kept in an LRU of 32 MB (decoded size); other chunks for
  the session, by hash. A progress bar follows the GETs of a search (§6).

**Not adopted, or changed**
* Precomputed impacts in postings: dropped, because they conflict with
  query-time BM25 (only each piece's largest impact is stored, as a bound).
* Clustering docs to assign neighbouring IDs: not adopted (stable doc ids). It
  shows in wave 2: a page's 20 hits sit in 6–17 passage blocks.
* Chunk size: 64–256 KB targets, 512 KB hard maximum (§5).
* `hot_result` chunks for popular queries and per-segment delta/base
  merging: not built (incremental builds rewrite only changed chunks anyway).

**Measured** (a copy of the live data, `reprocess --force` then `build`,
2026-11-30; 43 227 docs, 135 263 terms, 77 087 passages, 128 buckets):

| Kind | Count | Total | p95 | Max |
|---|---|---|---|---|
| head | 128 | 23.5 MB | 201 KB | 211 KB |
| tier | 151 | 6.1 MB | 72 KB | 82 KB |
| passages | 173 | 11.6 MB | 116 KB | 364 KB |
| range | 15 | 2.0 MB | 154 KB | 154 KB |
| dictionary | 1 | 115 KB | | |
| manifest | 1 | 17 KB | | |

A full build takes 20 s (16 cores), an incremental one 9 s; rebuilding
unchanged data writes no new chunk. Heads are the largest part (links,
titles and teasers repeat in every bucket that has one of the doc's words
among its best 32); the inline links grew them from 19.9 MB (p95 170 KB, max
178 KB) by 18%. Waves per sample query (page 1): `freenet ` heads + 1 tier wave +
passages (9 chunks, 750 KB); `privacy ` heads + passages (14, 1.0 MB);
`river chat ` 11 chunks, 1.0 MB; `search engine ` 2 tier waves, 22 chunks,
1.6 MB; `freen` ranges + 9 heads + 2 tier waves + passages (22, 2.5 MB; was
53 heads, 64 chunks, 9 MB with every completion); `type:peep freenet ` 8
chunks, 0.7 MB.

Snippets (`[x]` marks highlighting):
* `river chat ` → "River: Real-Time Group Chat on Freenet": "We’ve reached an
  important milestone: real-time group [chat] between users on different
  machines, communicating through the Freenet network with sub-second …"
* `search engine ` → "Engineering mathematics" (the window around the best
  match): "…methods and techniques that are typically used in [engineering]
  and industry. Along with fields like [engineering] physics and
  [engineering] geology, both of which may belong in the wider category
  [engineering] science, [engineering] mathematics is an interdisciplinary
  subject motivated by [engineers]' needs…"
* `type:peep freenet ` → a peep by RedFox: "Don't know what to do on [Freenet]"

**v5 follow-ups (user decisions 2026-11-30)**
* An unfinished last word is expanded into its completions only from **3
  chars** on (`EXPAND_MIN_CHARS`). A shorter one is matched exactly.
  Autocomplete still suggests from 2 chars, and nothing becomes unfindable:
  the full word or a longer prefix finds it.
* Bare-literal candidates that don't exist are retried **monthly** (was
  weekly). All of them are still kept and crawled at the lowest priority.
* Other v5 choices were approved as built: 768 KB hard shard max (now 512 KB
  per chunk), postings in doc-id order (now within each chunk), exact ranking
  of every candidate (now by bounds, tier by tier), multi-index fetching all
  hits' metadata for the merge, link-scan-only files over 20 MB skipped, pager
  shape, CLI 20 per page.

**Changed by the user's review (2026-11-30)**; everything else below was
approved as built:
* **Inline links in tier A:** a head's display carries each doc's link next
  to its title and teaser, so wave-1 rows are clickable at once (heads +18%,
  19.9 → 23.5 MB).
* **Snippet = a window of about 300 chars around the best match**, with an
  accessible "Show the whole passage" toggle; `query --built` prints the
  window.
* **An unfinished word expands to its 8 most frequent completions**, with
  "Show all words starting with …" for every one (`freen`: 9 heads, 2.5 MB,
  instead of 53 heads, 10.5 MB).

**Decisions approved as built** (2026-11-30):
* **Tier depths and chunk packing:** tier A 32 postings, tier B to 512, tiers
  B and C of a bucket's terms packed together into tier chunks of 32 768
  postings (one piece per term and chunk). Tiers are cut by count, so a new
  high-impact doc shifts a large term's later tier chunks (more new chunks per
  build than a doc-id order would).
* **Impact** = BM25 saturation at reference length 128 × `(1 + α·pagerank)` ×
  freshness at build time (type terms without the saturation); each piece
  stores its max impact as a bound, used only when the manifest has the
  default weights and the query runs after the build.
* **Exactness rule:** a page is exact only when its last score is strictly
  above every bound; ties with unread postings force reading more (equal-score
  lists like `type:` read their tiers).
* **Totals before every tier is read** are an upper bound (sum of the terms'
  `df`, capped at `n_docs`), shown as "up to N results"; the pager uses it.
* **Passage blocks carry each doc's metadata** (link, title, badges) next to
  its passages (no separate doc blocks); with several indexes every hit's
  block is fetched to merge by link (with all tiers read: `Mode::Complete`).
* **One dictionary** (passages only; heads, tiers and ranges use plain zstd),
  112 KiB, trained on up to 32 MB of docs (evenly spread, each cut to 128 KiB;
  a tiny corpus is repeated so the trainer has enough).
* **Full rebuild = `build --full` or no dictionary in `build.sqlite`**: it
  retrains the dictionary and re-cuts every passage block. Otherwise the
  dictionary and the block boundaries are kept; a kept block is split only
  when it passes 512 KB of CBOR, new blocks fill to 256 KB.
* **Passages:** whitespace collapsed; cut at the first sentence end after 100
  words, at 300 at the latest; a doc's best passage per term is where the term
  occurs most (the first such), per hit the one most matched terms point at
  (idf-weighted).
* **PageRank log-quantized** to 64 levels over six decades (0 below 1e-6),
  about ±11%.
* **Seeder:** 450 subscriptions per connection, refresh every 10 minutes,
  grace 1 day; a connection holding an unwanted chunk is closed (no
  unsubscribe in freenet-stdlib 0.12) and its chunks re-subscribed; the
  manifests are subscribed too.
* **`publish --republish-older-than` stays** as a fallback (re-PUT chunks and
  the manifest last PUT before the given age); the NixOS module drops it and
  the `republishOlderThan` option (a removed-option error says why).
* **Staged UI render (one index):** heads → rows with inline titles; passages
  → rows with links and snippets; tiers → exact order. The next page is
  prefetched one second after a page is shown. Several indexes render once, at
  the end.
* **Progress bar:** `done / planned` GETs over all indexes, as announced wave
  by wave (it may step back when a wave is added), indeterminate only while a
  manifest is being fetched; no bar for cached answers or the prefetch.
* **Chunk sizes:** p95 head ≤ 256 KB (bucket count from an estimate, then
  doubled until it holds), every chunk ≤ 512 KB or the build fails; ranges cut
  at 256 KB of CBOR.
* **Dependency:** `chunk-contract` and `signed-shard-contract` from
  freenet-shared trunk `0a03cbe` (`Cargo.lock`).

* "Show all words starting with …" is kept in the URL as `&all=1`, next to
  `q`, `p` and `idx`, so reloads and shared links keep the full expansion. A
  new search drops it (user decision 2026-11-30).

## 13. Rendering (headless Chromium, user decisions 2026-12-01)

Static extraction (§3) sees only what a site ships. Apps that build their content in
JS/wasm (Freefold, the River and Freebird UIs) show little or nothing until they run.
`clover-search render` loads every website in headless Chromium through our node,
reads what it shows, and hands that to the crawler as one more input of the website.

**Components** (crate `clover-render`, AGPL like `clover-crawl`):

* **Read-only proxy** (axum + tokio-tungstenite, already in the tree; Pingora was
  considered and rejected: it passes upgraded WebSockets through as raw byte chunks).
  One proxy per site render, on an ephemeral `127.0.0.1` port, so every site has its own
  origin (separate storage) and its own read log. HTTP is forwarded to the node
  unchanged (`Host`/`Origin` rewritten to the node's). WebSocket messages from the page
  are decoded as `ClientRequest` (freenet-stdlib, `encodingProtocol` native or
  flatbuffers, as the node does). `GET` and `SUBSCRIBE` pass and their contract ids are
  logged; `PUT`, `UPDATE`, delegate and every other request get an error response in the
  same encoding and never reach the node. Undecodable messages are dropped (fail closed).
* **Driver** (chromiumoxide, CDP): one browser, sites in sequence. A site is loaded at
  `/v1/contract/web/<id>/`; the app runs in the node's sandboxed iframe, which the
  driver reads too. Per view: wait until network and DOM are quiet, then record
  `document.title`, the visible text (`innerText`) and every link. Views are explored
  breadth-first from the landing view: same-site links and `#` routes, and clicks on
  visible buttons, tabs and link-like elements (reloading the view before each click).
  A view is identified by its route plus a hash of its text; duplicates are dropped.
  Limits: 50 views and 5 minutes per site. Popups, downloads and navigation away from
  the site are blocked.

**Data.** A render depends on the live network, so it is crawl data (never derived):
the snapshot (`Render`: views, contract reads, the site's state hash it rendered) is a
zstd JSON blob in the blob store, referenced from the `renders` table of
`crawl.sqlite` (`contract_id`, `rendered_at`, `next_render`, `failures`, `blob`,
`state_hash`). `reprocess` uses the stored renders.

**Schedule.** A separate service (`clover-search-render`), so a Chromium crash or
memory spike never stalls crawling. Every website is due weekly; a site whose state
changed since its last render goes first; failures back off like fetches.

**Merging with static extraction** (website extractor, both inputs):

| What | When both exist |
|---|---|
| Same page (`index.html` ↔ landing view, a page path ↔ its view) | The render replaces the static doc under the same `item_key`; the static meta description is prepended; static `noindex` / `robots.txt` always win. |
| Static pages the render didn't reach | Kept. |
| Views only the render has (`#` routes, clicked states) | Own `page` docs, `item_key` `render:<route>[@<n>]`, link to the route. A view whose text duplicates another doc is dropped. The UI shows pages of one index with the same link and title (a route's clicked states) as one result, the best-ranked (user decision 2026-12-01). |
| Render missing, failed or older than the site's state | The last good render is still used and the site is re-rendered first; with no render at all, static docs only (logged). |
| Contract links / discovery | Union (rendered text and links are scanned like any content). |
| Code-host (GitHub) source links | Static only (`index.html` and the js/wasm it references): rendered text contains user content. |
| App attribution | Union: code hashes (`app_code`) and contracts the app read through the proxy. Reads only claim contracts classified `unknown`, and only when exactly one site read them; shared kinds keep their own extractors. |
| App records (generic extractor) vs. views showing them | Both. A view is dropped when its words, minus the landing view's words (app chrome), all occur in the record docs of contracts it read. |

The crawler re-extracts a website when its render blob differs from the one it last
processed (`processed.render_blob`), from the stored state, like outdated processor
versions.

## 14. Reports (user decisions 2026-12-07)

Searchers report content from the UI; an admin decides in a web UI on the
server; decisions are crawl data and take effect when the target is processed.

```
clover-ui ── seal(report) ──► reports inbox ──► clover-search admin ── decide ──► crawl.sqlite
  Viso or anonymous key     (sealed-inbox,      polls, opens, verifies,          reports, report_state
  signs the report           X-Wing HPKE)       acks; web UI on :6565            → re-process target
```

**Kinds.** `nsfw` ("should be flagged NSFW"): accepted, the target gets a forced
NSFW flag. `csam`: accepted, the target is blacklisted (never indexed, its
contract kept out of builds). CSAM reports are only collected for now: no
automatic action, and neither the admin UI nor the LLM ever loads the reported
media (a scanner comes later).

**Target.** A contract (`freenet:<id>` or a web link to it: the whole contract) or
one doc of it (`<id>/<item key>`); the link the reporter gave is kept as `url`.

**Reporter.** Signed, inside the sealed report:
* **Viso**: the UI signs in like freewiki (an app key in the page, Viso signs
  `wd1.<app key>.<nonce>` for the clover UI's `app_path`). The report carries the
  persona key, the `wd1.` certificate and the app key's signature. The admin side
  fetches the persona's Viso identity contract, takes its PoH or ghostkey badge
  and checks the `viso-auth` `Credential` (so `viso-core`, AGPL and on another
  freenet-stdlib, stays out of the UI). Checked: `verified`.
* **Anonymous**: an Ed25519 key the UI makes and keeps in its node settings; the
  report is signed but `verified` is false. Lower per-key cap; never auto-applied.

Both may file either kind; the admin queue lists verified reports first.

**Wire format** (`clover_index::report`, CBOR): `Report { kind, target, url,
note, at, reporter }`, signed over `clover-search/report-v1` and the CBOR of
everything but the signature.

**Inbox.** freenet-shared's `sealed-inbox` (also sentry-relay's), namespace
`clover-search`, name `reports`: X-Wing (X25519 + ML-KEM-768) HPKE to the admin
key, pointer-resolved, cleaned up by the admin's signed acks. The UI is built with
the inbox's address (`CLOVER_REPORTS_ADDRESS`); without it the UI offers no
reports.

**UI.** A "Report" action on every result, in the reader and in the footer ("Report
content", for any link: a media file, a whole contract) opens a dialog: the link (any
form `Target::parse` takes), the kind ("Should be flagged NSFW" / "Child sexual abuse
material (CSAM)", with "Don't open or share the material…"), an optional note (≤
`MAX_NOTE`) and who reports: the Viso persona if signed in, else the anonymous key
(made with `getrandom` on the first report, kept as `report-key` in the settings
delegate, shown only as a 4-byte fingerprint). "Sign in with Viso" keeps
`viso-pending` (challenge, app secret, `base` = the UI's own URL, and the dialog's
link) on the node and goes through the shell to Viso; on return (`?viso=ok&pk&sig&
challenge&ts`) the UI checks the challenge and that `ts` is within 10 minutes, keeps
`viso` (persona, app secret, certificate), drops the answer from its URL and reopens
the dialog. The UI checks no Viso signature (that is the admin's). Sending: body,
signature, `Report::encode`, `Address::push`, an UPDATE of the inbox (pointer resolved
once per page load). The settings panel offers "Sign out" while signed in.

**Admin** (`clover-search admin`): a Dioxus server-rendered web UI on
127.0.0.1:6565 (Cloudflare Access in front, so no auth of its own) and a poll of
the inbox every minute: open, check signature and credential, store, ack. Bad or
unverifiable reports are stored as `rejected` with the reason, never dropped
silently.

**State.** `crawl.sqlite` table `reports` (one row per report: kind, target,
reporter, verified, status `pending`/`accepted`/`rejected`, who decided, the
moderation answer) and the view `report_state` (per contract or doc: `blacklisted`,
`forced_nsfw`, from accepted reports). Processing applies it to every doc of a
contract (a contract-level row) or one doc; the build adds contract-level
blacklisted contracts to the blocklist. A decision re-schedules the target so the
crawler re-processes it.

**LLM moderation.** A toggle in the admin UI (stored in `crawl.sqlite`), off by
default. When on, each new report would be judged through the DeepSeek
connection; for now the moderation call is a stub that answers "not available",
and every report waits for the admin.
