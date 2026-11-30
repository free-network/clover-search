# clover-search — design

A full-text search engine for Freenet. A crawler running next to our own node
discovers contracts by following links, pulls content out of each one with an
extractor for its type, and builds an inverted index. The index is published
**into Freenet** as signed, versioned shard contracts. A search UI, itself a
Freenet web app, answers queries in the user's browser by fetching only the
shards its query terms land in.

## 1. Constraints from the platform

Taken from `freenet-core`, River and Freebird source; these decide the shape.

| Fact | Source | Consequence |
|---|---|---|
| Contract id = hash(wasm, params); there is no list of all contracts | `docs/design/demand-driven-hosting.md` | Discovery happens only by following links, starting from seeds |
| `GET { return_contract_code: true }` returns the wasm | `river/cli/src/api.rs` | The code hash identifies the contract type, which picks the extractor |
| Every website uses the same state layout `[u64 len][CBOR meta][u64 len][tar.xz]` (`fdev website`, River's and freenet-shared's web containers) | `crates/website-contract/README.md` | Websites are detected by state layout, without knowing their code hash |
| State cap is 50 MiB, but writes start failing well before that; ~1 MB is the practical ceiling | `MAX_STATE_SIZE`, Freebird `kb/specs/architecture.md` | Index shards stay ≤ 1 MB |
| Contracts do no I/O and cannot read other contracts; nothing in the network runs queries | Freebird architecture spec | Queries are answered by the client |
| Web apps run in a sandboxed iframe that can only reach the local node's WS API | `server/path_handlers.rs` | An external search server is unreachable from a web app, and would see every query anyway |
| Hosting follows demand; anything nobody reads gets dropped ("an unwatched contract rots") | hosting doc, Freebird | Popular shards replicate on their own; the publisher has to re-PUT periodically |
| A client gets 500 subscriptions per connection, and client operations are rate-limited | `contract/executor.rs`, `client_events/user_op_rate_limit.rs` | The crawler re-crawls on a schedule instead of subscribing to everything |
| Addresses move whenever an app's wasm changes | River `FREENET.md`, Freebird `address-derivation.md` | Code hashes come from pointer records or vendored wasm, never hard-coded |

### Why build locally and publish into Freenet

* **Indexing needs a local download either way.** Text and links can only be
  extracted from fetched content, so the crawler pulls everything it indexes.
* **An external query server** can't be reached from a Freenet web app and
  learns what every user searches for. Rejected.
* **Every client crawling for itself** means every user downloads the whole
  network. Rejected.
* **A static sharded index in Freenet** means a query costs a handful of GETs.
  The network does the replication for us, and the index is signed, so readers
  can verify it came from us. **Chosen.**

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
                                     shards + manifest (signed)
                                                   │
                                     publisher ──► Freenet (signed-shard-contract)
                                                   ▲
           search UI (Dioxus web app) ── GET shards ┘
```

Workspace crates (Rust; River and Freebird provide Rust types):

| Crate | Role |
|---|---|
| `clover-index` | Index format, tokenizer, query and ranking. Used by the builder, the CLI and the UI (compiled to wasm), so all three rank identically |
| `clover-crawl` | Frontier, fetcher, extractors, SQLite stores (crawl and processed), tantivy (doc text, BM25) |
| `clover-search` (bin, in `crates/clover`) | `crawl`, `reprocess`, `migrate-layout`, `build`, `publish`, `query` (local), `seeds`, `sources`, `blobs`; run as services by the NixOS module in `nix/module.nix` (§5 "Operations") |
| `clover-ui` | Dioxus search UI, deployed with `deploy-tool` from `~/freenet-shared` (`type = "dioxus"`) |
| `signed-shard-contract` | Lives in `~/freenet-shared`; reusable by other publishers |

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
* **Doc ids** have to stay stable for the published doc shards (§5), and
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
* The constants are in `classify.rs`: `CLASSIFY_VERSION` and one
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
| **website** | One doc per HTML page: `<title>`, headings, visible text, `meta description`. Text files (`.md`, `.txt`) too | HTML `href`/`src`/`action`. In every file, including JS, CSS and wasm data sections: `freenet:<id>`, `freenet://<id>`, `/v1/contract/web/<id>`, `freenet.org/open#<id>`, plus bare base58 strings that decode to exactly 32 bytes (*candidates*, see below). Same-site links become page relations, not new contracts |
| **river room** | **Room name and description only**, and only for public rooms. Messages are never read or indexed. Private rooms are encrypted and skipped | Links in the description. Room keys come from the owner verifying key, found in River invite links/codes in other indexed content, using `river-core`'s derivation and the current room code hash from the `river.room-contract` pointer |
| **freebird feed** | One doc per peep (`PostV1.content`, time, author), one per profile (`ProfileV1`) | Follows (`FollowsV1`) turn into the followed authors' feed and inbox keys. A reply's `in_reply_to.author` turns into that author's feed. Links in peep text |
| **freebird inbox** | Nothing | Each reply's `PostRef.author` becomes a feed key |
| **freebird directory** | Nothing | Each listing's `author` becomes feed and inbox keys. This is the main source of Freebird authors |
| **freenames registry** | Nothing | Every claimed or pinned name's owner (the winning claim: lowest proof hash, pins first) → that persona's zone contract |
| **freenames zone** | Nothing (records become **aliases**: the name `owner-name/record` is attached to the target contract and indexed with its docs) | Every record target. `freenet:<name>[/sub]` links in any content are resolved through the registry and zones |
| **atlas index** | Nothing (Atlas's own summaries are not ours to republish) | Every entry's contract id; `app:river/<owner>` → room, `app:delta/<prefix>` → Delta site |
| **delta site** | One `Page` doc per page: title, visible text of the page's markdown (GFM; raw HTML left out, `[[page]]` links as their text), `updated_at`. Link `freenet:EqJ5…/#<prefix>/<page id>/<slug>`, Delta's own share route | Links in titles and markdown (same patterns as websites); links into other Delta sites (`EqJ5…/#<prefix>` anywhere, relative `#<prefix>` in a page) → their site ids |
| **asocial store** (kind by the store's parameters) | Works store: one `Page` per listed work (title; kind word, description, tags; link `#work/<slot>`), unlisted works noindex, withdrawn ones nothing. Own store: the profile (`Profile`: name, about, public fields) and each playlist (`Page`: title, description). Discussion: one `Peep` per comment (text, author key, time), on works and on person pages alike, except deleted comments and those the page owner hid (with their answers). Directories, direct messages (`mailbox\0…`, never read) and other stores: nothing | Directory pointers, trusts and follows, comment authors, mentions and quotes, playlist works, linked works (downloads, trailers, moves, `asocial://` links) → each person's own store, page discussion and works stores, each work's discussion and sites. Links in every text |
| **app-owned** (code hash in the app map, see below) | Kind `App`. The state is decoded as JSON or CBOR, and JSON embedded in strings is walked too. A collection of records (the root, or the dominant nested collection) becomes **one doc per record**, every record with all its text (no cap on records or text, user decision 2026-11-30); anything else becomes one doc. The title is the app name plus the first title-like string; field names like title/name/subject are used as hints. If nothing decodes, UTF-8 text runs of 4+ words are used. The link is the app's site | Link patterns found in the state |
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

Final score: `bm25 · (1 + α·pagerank) · freshness(kind, ts)`, all of it at
query time, with the weights read from the manifest. That way the weights can
be tuned without rebuilding, and freshness is always current.

**Why query-time BM25.** BM25 depends on corpus statistics (`N`, `avgdl`, each
term's `df`). Baked into the postings, they made nearly every term shard change
on every rebuild. Now the postings hold only what depends on the docs that
contain the term, and the statistics come from the manifest (`N`, `avgdl`),
the term's entry (`df`) and the doc's factor shard (its length `dl`):

* **Weighted tf and dl.** A doc's term frequency is the sum over its fields
  (title, text, aliases, source) of the raw frequency times a fixed field
  weight: title 2, text 1, aliases 2, source 1. Its length `dl` is the same
  sum over all its tokens. Both are exact integers (the builder reads raw
  frequencies from tantivy's postings and adds them up per doc, so no lossy
  fieldnorms).
* **Proxy.** Each posting also stores a doc-local stand-in for BM25's tf part:
  `tf / (tf + k1·(1 − b + b·dl/128))`, i.e. BM25 saturation with a fixed
  reference length of 128 weighted tokens in place of `avgdl`, quantized
  linearly to a `u16`. It only orders candidates whose factors are missing
  (and type terms carry a doc's quality in it, §5).
* **Candidates** are *every* doc in the postings of a query term (format v5,
  user decision 2026-11-30: no caps; formerly the top 200 of postings cut to
  1000). Their factor shards give each one's `dl`, and the exact BM25
  `Σ idf · (k1+1)·tf / (tf + k1·(1 − b + b·dl/avgdl))`, with
  `idf = ln(1 + (N − df + 0.5)/(df + 0.5))`, times PageRank and freshness
  ranks all of them, so the order is exact over every page of results.

## 5. Published index format

### `signed-shard-contract` (in `~/freenet-shared`)

* **Params:** `publisher_vk: [u8;32] ‖ shard_name: bytes`. A client that
  knows our public key can work out every shard's key, so there is no
  directory of keys to fetch.
* **State:** `[version u64 BE][signature 64B][payload]`. The signature covers
  `params ‖ version ‖ payload`.
* **`validate_state`:** checks the signature.
* **`update_state` / merge:** the higher version wins.
* **`summarize`:** the version.
* **`get_state_delta`:** the full state if it is newer, otherwise empty.

The wasm is built reproducibly and committed (the same discipline as
`website_contract.wasm`), because changing it moves every shard's address.

Both sides link the crate (freenet-stdlib 0.12, pinned by `Cargo.lock`):
`clover-search publish` uses its `publisher` feature (params, signing,
instance ids), and the UI uses its state parsing and signature check. The UI
still derives addresses itself, because it knows only the contract's code
hash, not its wasm.

### Shards

All payloads are CBOR, compressed with zstd. The native builder uses the C
`zstd` crate at a high level for small shards. The wasm UI decodes with
pure-Rust `ruzstd`. Both use the same format.

| Name | Content |
|---|---|
| `manifest` | Format version (`format_version`, now 5), index generation (the build), tokenizer version, `n_term_shards`, `n_factor_shards`, `n_doc_shards`, `n_prefix_shards`, corpus stats (`N`, `avgdl` in weighted tokens), ranking weights, build time, the expected generation of every shard (`shard_generations`: one `Vec<u64>` per kind, indexed by shard number), and the app table `apps` (see "Types" below) |
| `t/<i>`, i = `xxh3(term) mod n_term_shards` | `term → {df, postings, chunks}`: `df` counts every indexed doc with the term; every one of them has a posting, in doc-id order, each `(doc_id u32 varint-delta, tf u16, proxy u16)` with `tf` the weighted term frequency (saturating). The entry holds the first 8192 (`CHUNK_POSTINGS`, all of them for nearly every term); `chunks` lists, per continuation chunk `k = 1, 2, …`, the generation that chunk carries. Also the synthetic type terms (see "Types") |
| `tc/<h>/<k>`, h = `xxh3(term)` as 16 hex digits | Continuation chunk `k` of a large term's postings: `{term, k, postings}`, postings `8192·k ..` of the doc-id-ordered list (format v5). A term in `n` docs takes `⌈n/8192⌉` GETs: "freenet" (776 docs) one, `type:website` (42 014) six |
| `f/<k>`, k = `doc_id mod n_factor_shards` | `doc_id → {pagerank u8 (normalized 0–1, quantized), kind, ts?, dl u32, app u16?}`, a few bytes per doc; `app` indexes the manifest's `apps` |
| `d/<j>`, j = `doc_id mod n_doc_shards` | `doc_id → {link, title, snippet ≤ 200 chars, kind, ts, author?, source?, aliases}` |
| `p/<i>`, i = `xxh3(prefix) mod n_prefix_shards` | `prefix → [term]`: for every prefix of 2 to 4 chars of an index term, every term starting with it, highest `df` first (ties: the smaller term first); format v5, formerly the top 10 |

* **Format version.** Readers (the UI, `clover-search query --built`) read the
  manifest's `format_version` before anything else and refuse any version but
  their own with an error saying so; a manifest without the field is v1 (BM25
  scores in the postings), v2 has no prefix shards, v3 no app table, apps in
  the factors or type terms, v4 cuts postings to the best 1000 by proxy (no
  chunks) and completions to the top 10. A change to the meaning or layout of any shard
  bumps it.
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
  apps that have docs, sorted; `Factors.app` is an index into it, `None` for
  a doc of an app-owned contract whose app is gone (only its kind counts).
  For each kind and app with docs, a **type term** `"\u{1}type:<type>"` in
  the term shards lists the docs of that type: `df` all of them, a posting for
  every one (chunked like any term), with `(1 + α·pagerank) · freshness` at
  build time (scaled by `1/(1 + α)`) as the proxy and `tf` 0. U+0001 is no word character, so the
  tokenizer never produces it and no text term can collide. Type terms are
  left out of the prefix shards. A kind and an app of the same name are one
  type.
* **Prefixes** are defined on index terms, i.e. on the tokenizer's output
  (NFKC, lowercase, UAX #29 words, English stems of ASCII words), counted in
  chars (Unicode scalar values). A term of 2 to 4 chars is listed under
  itself too; terms of one char (single CJK ideographs) get no prefixes.
  Completions are therefore stems: `librari`, not `library`.
* **Every shard payload** carries the generation in which its content last
  changed, not the current build's.
* **Shard counts** are powers of two, chosen so that p95 shard size is
  ≤ 512 KB after compression and no shard is over 768 KB (a hard maximum
  well under Freenet's ~1 MB, format v5). A count only grows, and only in a
  new generation. Chunk shards hold at most 8192 postings (≈ 25 KB); the
  build fails if one is over 768 KB, or if two terms' chunk names collide.
* **Chunks** keep the generation scheme without a manifest entry: a chunk
  carries its generation like any shard, and its term's entry records it,
  so a chunk of another generation than its entry says marks the result
  "index updating". Unchanged chunks keep their generation and bytes. New
  docs get higher ids, so they land in a term's last chunk.
* **Doc ids** are dense and stable across builds: the `doc_ids` registry in
  `crawl.sqlite` maps `(contract, item key)` to a doc id once and for all;
  ids are never reused (§3, "Crawled vs processed data").
* **Links:**
  * pages: `freenet:<site-id>/<path>`
  * peeps: `freenet:<freebird-webapp-id>/…` (whatever deep-link form Freebird
    supports; otherwise the author's profile)
  * rooms: a River invite or room link

**Publishing.**

* The builder writes every shard. A shard whose content (everything but its
  generation field: BLAKE3 of its CBOR with the generation set to 0) matches
  the previous build's keeps that build's generation, so its bytes are
  identical. The build state DB keeps each shard's content hash and
  generation from the last build. The build report counts the changed shards
  of each kind.
* The publisher hashes each payload and PUT/UPDATEs only the shards that
  changed, with `version = build time`. The manifest changes on every build.
  It finds the chunk shards in the term shards' entries and puts them before
  the term shards.
* The manifest goes last.
* A shard is re-published periodically even when unchanged, to keep it
  resident (`publish --republish-older-than`; the NixOS module defaults to
  `3d`, see "Operations"); the interval is tuned once real eviction
  behaviour is observed.

**Consistency.** Shards update one by one, not atomically. Each payload
carries its own generation, and the manifest lists the generation it expects
for every shard. If a fetched shard's generation differs from the manifest's
entry for it, the client uses the shard anyway and marks the result "index
updating". An unchanged shard from an older build is current, not stale.
This is deliberate: updating in place keeps the replication each shard has
built up, which new keys per generation would throw away.

**What changes in a rebuild.** A term entry depends only on the docs that
contain the term (their weighted tf and length), so a term shard changes only
when a doc containing one of its terms is added, removed or changed. Doc and
factor shards change only where their docs did, except that a change in the
contract graph moves PageRank, which can touch many factor shards. The
manifest changes on every build (`N`, `avgdl`, generations). A prefix shard
changes when the completion list of one of its prefixes does: a new term, a
term dropping out, or a change in `df` that reorders them. A large term's
chunk changes only where its docs did (the last chunk for new docs; every
chunk after a removed doc), and its entry with it. A type term changes
with any doc of its type, and the order of the peep-bearing ones (`peep`,
`freebird`, `asocial`) with the build time (freshness), so those few term
shards change on most builds. Deleted copies
of replaced docs that tantivy has not merged away yet are skipped, so they
don't count either.

**Signing key.** A dedicated ed25519 key, stored outside the repo. Its public
key is compiled into the UI and documented in `FREENET.md`.

### Tantivy: used for building, not as the published format

**Building with tantivy.** The builder uses tantivy as its local index:

* It stores the doc text and inverts it, so we don't write our own indexer.
* `clover-search query` runs against it for local testing (tantivy's own BM25,
  unweighted fields; `query --built` runs the published ranking instead).
* To emit term shards, `clover-search build` walks tantivy's term dictionary and
  postings, reading raw term frequencies (the fields index frequencies and
  positions) and weighting them per field (§4).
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
  to make this work over S3. Term shards answer a term with one GET.
* **Expensive updates.** Segment merges rewrite most files, so nearly every
  chunk changes on every build. Term-partitioned shards only change where
  their terms' postings changed.
* **A large client.** The UI would ship the whole tantivy engine as wasm,
  where it currently needs only a small decoder and ranker.

### Operations

The flake's NixOS module (`nixosModules.default`, `nix/module.nix`,
`services.clover-search`) runs the pipeline as system units under one user
(user decision, 2026-11-30: recurring crawl + publish):

| Unit | When | Runs |
|---|---|---|
| `clover-search-crawl.service` | always (`Restart=on-failure`, 60 s) | `crawl --seeds <seedsFile>` (no `--once`) |
| `clover-search-publish.timer` | `publishSchedule`, default daily | `build`, then `publish --key %d/signing-key --republish-older-than 3d` |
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
  one unit, so `publish` never reads a half-written build dir.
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

## 6. Query path (in `clover-ui`, shared with `clover-search query`)

1. GET `manifest` (cached by the UI).
2. Take the `type:` filters out of the query (see "Types" below), each
   replaced by a space. Tokenize the rest with the same tokenizer as the builder. If the query
   doesn't end in a space or punctuation, its last word (normalized, not
   stemmed) is also a prefix: GET the prefix shard of its first ≤ 4 chars,
   keep the completions that start with the whole word, and add every one
   that isn't a typed term already, with weight 0.5 (format v5: all of them,
   so no doc matching the unfinished word is left out). The typed terms, that
   last word included, keep weight 1.
3. Terms map to term shard ids; GET the distinct shards in parallel. Then GET,
   in parallel, the chunk shards their entries list (only terms in more than
   8192 docs have any).
4. Every doc in the postings of a term is a candidate (no top-k: user
   decision 2026-11-30, "no caps on anything"), with
   `Σ w · idf · (k1+1) · proxy` (§4) kept as a fallback score, `idf` from each
   term's `df` and the manifest's `N`, `w` the term's weight.
5. GET the factor shards covering all candidates, compute exact BM25 from
   each candidate's `dl` and the manifest's `avgdl`, apply PageRank and
   freshness, and sort them all: the order is exact across every page.
   With `type:` filters, a candidate whose factors fail them is dropped here.
   (Factor shards are small: the whole corpus of 43 k docs fits one shard of
   158 KB, so ranking every candidate costs at most that one GET today.)
6. Cut the ranked list into pages of 20; GET the doc shards for the hits of
   the page asked for and render title, snippet, link and source badge.
   Prefix matches are shown like any other result.

**Paging** (user decision 2026-11-30). The UI shows "N results" (with
"· page p of P" when there are several pages), and under the results a
`<nav aria-label="Pagination">`: Prev, the page numbers (the first, the
last, the current one and two either side of it, `…` for a gap of more than
one page; the current page is `aria-current="page"`), Next. The page is in
the URL hash as `&p=<n>` (1-based, left out for page 1), between `q=` and
`idx=`; a new search starts on page 1, and a page past the end shows the
last one. Turning a page reruns steps 2–5 from the session cache and GETs
only the doc shards of the new page. `clover-search query --built --page n`
prints that page and the total.

**Types.** `type:x` keeps the docs whose kind or app (§5 "Types") is `x`;
several `type:` are OR-ed and `-type:x` excludes, winning over any
`type:`. Parsing (`clover_index::parse_query`, shared by the UI and
`query --built`): whitespace-separated tokens `type:<v>` / `-type:<v>`, the
key in any case, the value lowercased; a bare `type:` (still being typed) is
dropped. Each token becomes a space, so the trailing-space rule of step 2
still sees whether the last word was finished.

* *With words* the filter is exact, applied at step 5 to every candidate's
  factors, so every matching doc of the type is found. A candidate without
  factors can't be checked: it is dropped and the result marked stale.
* *Without words*, the included types' type terms are the candidates (step
  3 fetches their shards and chunks; the union, every doc of those types);
  step 5 scores them `(1 + α·pagerank) · freshness` with the same filter, so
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

A finished one-to-three-term query costs 1 (manifest) + ≤3 term shards +
the chunks of its terms (one per 8192 docs past the first 8192) +
the factor shards of the candidates (≤ n_factor_shards, 1 today) +
≤ min(20, n_doc_shards) doc shards: on today's index (43 k docs) 11 GETs,
2.8 MB, for `freenet `, as in v4. An unfinished last word adds its prefix
shard and the term shards of *all* its completions: `freen` reads 26 of the
32 term shards (8 MB), `fr` all 32 (9.8 MB), where v4 read the shards of at
most 5 completions. Fetched shards are cached for the session, so the next
page costs only its doc shards.

**Autocomplete.** As the user types, the UI waits 200 ms after the last
keystroke, then fetches the manifest and the prefix shard of the unfinished
last word (through the same session cache, so the search that follows
reuses them) and lists its completions under the search box: the ARIA
combobox pattern, ↑/↓ to move, Enter to choose, Escape to close. Choosing
replaces the last word with the completion and a space, and searches. The
query keeps a trailing space when submitted, so a finished word is not also
matched as a prefix. A prefix shard that can't be fetched shows
"Suggestions unavailable" with the error under the box.

**Failures and staleness.**

* In the UI, a shard that can't be fetched or whose signature or encoding
  doesn't check out fails that index's search with an error naming the
  shard. With one index that is the whole search; with several, see below.
* A shard whose generation differs from the manifest's entry for it is used,
  and the results show "index updating".
* A manifest of another format version fails the search with "The index has
  format vX, this UI reads vY; a matching UI has to be published".
* The library functions (`expand`, `candidates`, `rerank`) also mark
  results stale when a requested prefix, term, chunk or factor shard is missing
  from the map they get.
  That case is for callers that read a partial set of shards:
  `clover-search query --built` on a directory missing some prefix, term, chunk or
  factor files. The manifest and doc shards are still required there. A candidate
  without factors keeps its approximate score.

**Several indexes (trust list).** Anyone can run the crawler and publish an
index under their own key with the same shard contract. Shard addresses
depend only on `code_hash ‖ publisher_vk ‖ shard_name`, so the UI searches
another publisher's index by knowing nothing but its verifying key.

* *Trust list.* The publisher compiled in (`CLOVER_PUBLISHER_VK`, label
  "clover-search") is always first and can't be removed. The user adds more
  in the settings panel (gear icon): a base58 key that must decode to a valid
  32-byte ed25519 point, and an optional label (≤ 40 chars). A key already on
  the list is refused. The panel shows each index's generation, document
  count and build time from its manifest, whether it is updating, and its
  last error.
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
  prefix shards, so a completion that exists only in one index still finds
  that index's docs.
* *Autocomplete* suggests from the built-in index only (its prefix shards);
  the added indexes are not asked while typing.
* *Isolation.* Indexes are independent, so an index that fails (fetch,
  signature, format or tokenizer version) shows a notice naming it, and the
  other indexes' results still show. Only when every index fails is it
  "Search failed", listing each error. A stale index gets its own "updating"
  notice.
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
  every hit's link, so with two or more answering indexes the doc shards of
  all their hits are fetched (once per session, cached), not only the
  page's: for a query matching most of an index that is most of its doc
  shards (2.4 MB for today's 43 k docs). With one index (or one answering)
  nothing is merged and only the page's doc shards are fetched.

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
* Real GET latency per shard size on the live network decides the shard
  counts and K. Measure this in step 4.
* The re-publish interval needed to keep unread shards resident.

## 11. Decisions log

All groups below were approved by the user on 2026-11-30 ("approve all as
built"). Veto any item and it will be changed.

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
    completions per query~~ every completion (format v5); a completion equal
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
* The version constants live together in `classify.rs`, keyed by kind name,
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
* Publish daily; re-publish unchanged shards older than 3 days, so each
  unchanged shard is PUT again every 3–4 days.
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

## 12. Index v6 (planned, user decision 2026-11-30)

This adapts the architecture proposed in `freenet-search-architecture.md`
(sharded index, two network waves) to the decisions above. It follows the v5
work (pagination, no caps on findability).

**Adopted**
* **Content-addressed, immutable chunks plus a signed snapshot manifest.**
  * A new chunk contract in freenet-shared: params `{content_hash, kind}`,
    and `validate_state` checks that `blake3(state) == content_hash`. Merge
    is a no-op.
  * The signed manifest (fixed key from `publisher_vk ‖ index_name`, highest
    version wins) lists the hash of every chunk. A query reads one
    consistent snapshot, so generations no longer mix and the "index
    updating" notice goes away.
  * Unchanged chunks keep their keys and so their hosting.
  * The per-shard ed25519 check becomes a hash check, and only the manifest
    is signed.
* **The indexer subscribes to keep every live chunk hosted.** This replaces
  the 3-day re-publish. The 500-subscriptions-per-connection cap is handled
  with several connections. Chunks of superseded snapshots are dropped after
  a grace period.
* **Two waves per query**, with query-time scoring kept:
  * Wave 1, term chunks: postings carry the query-time inputs inline (`tf`,
    doc length, coarse log-quantised PageRank, kind, app, ts), so the
    separate factor-shard wave is gone.
  * Exact BM25 × PageRank × freshness is computed on the client from those
    inputs and the manifest's `N` and `avgdl`.
  * The first page's titles come inline (tier A).
  * Wave 2: passage blocks for the visible rows only.
* **Impact tiers, without caps.** Tier A holds a term's top postings by a
  doc-local proxy, with title and a short teaser, so the first page renders
  after wave 1. Tiers B and C hold everything else, loaded as the user pages.
  Every doc stays reachable, and the order is exact once the tiers involved
  have been read. The UI shows when a page's order is still approximate.
* **A passage store:** docs are split into passages of about 100–300 words,
  and postings point at `(doc_id, passage_id)`. The snippet is the passage
  that matched, highlighted on the client. Passages are packed into blocks
  of about 64–256 KB, compressed with zstd dictionaries trained on the corpus
  and shipped in the manifest. Dictionaries are retrained only at full
  rebuilds.
* **Term-range boundaries in the manifest**, not a full FST. Each term chunk
  carries its own dictionary, and prefix completion uses the ordered ranges,
  which replace the prefix shards. Posting data stays in hashed buckets for
  privacy.
* **Client:** the next page is prefetched while idle, and memory is bounded
  (an LRU passage cache).

**Not adopted, or changed**
* Precomputed impacts in postings: dropped, because they conflict with
  query-time BM25 (they would make every rebuild rewrite every term shard).
* Clustering docs to assign neighbouring IDs: not adopted, because it
  conflicts with stable doc ids. It may be revisited for full rebuilds only.
* Chunk size: the 50 MiB state cap is not a target. Freebird saw writes fail
  well above ~1 MB, so chunks stay at 64–256 KB, and at most around 512 KB.

**v5 follow-ups (user decisions 2026-11-30)**
* An unfinished last word is expanded into its completions only from **3
  chars** on (`EXPAND_MIN_CHARS`). A shorter one is matched exactly.
  Expanding `fr` read most of the index (32 term shards, ~10 MB).
  Autocomplete still suggests from 2 chars, and nothing becomes unfindable:
  the full word or a longer prefix finds it.
* Bare-literal candidates that don't exist are retried **monthly** (was
  weekly). This keeps the steady load from the ~50k candidates the uncapped
  link scanner enqueues (35k from one site, 13.6k from another) down. All of
  them are still kept and crawled at the lowest priority.
* Other v5 choices were approved as built: 768 KB hard shard max,
  8192-posting chunks `tc/…`, postings in doc-id order with exact ranking
  from all candidates' factor shards, multi-index fetching all hits' doc
  shards for the merge, link-scan-only files over 20 MB skipped, pager shape,
  CLI 20 per page.
