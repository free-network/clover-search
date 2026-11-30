# Search tips

How to search with clover-search, the full-text search engine for Freenet. The
same text is in the UI, under **Search tips** next to the search box and in the
footer (`#help` in the address).

## Words

* Type words, for example `freenet search`. Every result has all or some of
  them. Results are ranked by **BM25**, a standard relevance score: rare words
  count more, and a short doc counts more than a long one with the same
  matches. That score is multiplied by the doc's **PageRank** (contracts that
  many others link to rank higher), and peeps by their **freshness** (a peep's
  score halves every 30 days).
* Words are **stemmed**: `running`, `runs` and `run` find the same docs. Case
  is ignored, and full-width and other compatibility forms count as the plain
  letters (NFKC). Words in other scripts are matched as written; Chinese,
  Japanese and Korean text is matched one character at a time.
* A title match counts twice as much as a match in the text.

## Unfinished words

* While you type, the **last word** is also matched as the beginning of a
  longer word: `freen` finds `freenet`. Its completions count half as much as
  a word you typed in full.
* A **space at the end** finishes the word: `freen ` (with a space) looks for
  the word `freen` only. Choosing a suggestion adds that space for you.

## Suggestions

* After a short pause the list under the box suggests completions of the last
  word, most common first. They are index terms, so they may look stemmed
  (`librari` for `library`).
* **↓** / **↑** move through the list, **Enter** chooses (with nothing
  highlighted it searches what you typed), **Esc** closes it. Clicking a
  suggestion chooses it too.

## Filter by type: `type:`

* `type:peep freenet` keeps only peeps that match `freenet`. `-type:website
  freenet` leaves websites out.
* Several `type:` filters are OR-ed: `type:peep type:room freenet` finds peeps
  or rooms. A `-type:` always wins: `type:asocial -type:peep` is asocial docs
  that are not comments.
* `type:` alone, without words, lists the best docs of that type (by PageRank
  and freshness): `type:asocial`, `type:room`.
* After `type:` the suggestions list the types the index knows.
* Every active filter shows as a chip under the box; its **×** removes it.
* A type the index doesn't know shows an "unknown type" notice with the list
  of valid types.
* Only the docs the words find first (the best 200 candidates) are filtered,
  so a filter on a very common word can miss a rarer match: add another word.

Types are what a doc **is**:

| Type | Docs |
|---|---|
| `page` | web pages, Delta pages, asocial works and playlists |
| `peep` | Freebird peeps, asocial comments |
| `profile` | Freebird and asocial profiles |
| `room` | River rooms |
| `app` | records of an app's own contracts |

and where it **comes from**:

| Type | Source |
|---|---|
| `website` | websites (and web apps) published on Freenet |
| `freebird` | Freebird |
| `river` | River |
| `asocial` | asocial |
| `delta` | Delta |
| `freenames` | FreeNames |
| e.g. `freefold` | an app's own contracts, named after the app: lowercase ASCII letters and digits, anything else becomes `-` (`My App` → `my-app`) |

The UI lists the exact app types of the index you search.

## Several indexes

* Anyone can run a clover-search crawler and publish an index under their own
  key. Add one in the settings panel (the gear next to the search box) with its
  publisher key and an optional label.
* The list lives in the page address (`#q=…&idx=<key>:<label>,…`), so bookmark
  the page or share the link to keep it. The built-in index is always searched.
* Every index is searched in parallel. Each index's scores are divided by its
  best score, the same doc found by several indexes is one result, and with
  more than one index each result names the indexes that found it.
* An index that fails shows a notice; the others' results still show.
* Each index filters `type:` with its own list of apps: an index without a
  type finds nothing for it, and "unknown type" shows only if no index knows
  it.

## What is indexed

* Websites and web apps on Freenet (visible text and meta description),
  Freebird peeps and profiles, River rooms, Delta pages, asocial works,
  comments and profiles, and records of other apps' contracts. FreeNames names
  are shown as aliases of what they point to.
* **River:** only room names and descriptions, never messages.
* **Never:** private or encrypted content. Nothing encrypted is decrypted or
  stored.
* **Opt-out:** a page with `<meta name="robots" content="noindex">`, a site
  whose root `robots.txt` has `Disallow: /`, and a Freebird profile whose bio
  contains `#noindex` are not indexed.

## Results

* Each result shows its **kind** (page, peep, profile, room, app), the
  **source repository** when the code's repository is known, and its
  **FreeNames** names.
* Links open on your own Freenet node, including Freenet share links
  (`https://freenet.org/open#<id>`).
* **Index updating:** the index is published shard by shard. While a new build
  is going out, some shards are from the previous build; the results are still
  shown with an "index updating" notice, and a few may be missing or ranked
  slightly off.

## More

* Source: <https://github.com/free-network/clover-search>
* Design, ranking and index format: [DESIGN.md](../DESIGN.md)
