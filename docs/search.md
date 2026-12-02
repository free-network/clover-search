# Search tips

How to search with clover-search, the full-text search engine for Freenet. The
same text is in the UI, under **Search tips** next to the search box and in the
footer (`#help` in the address).

## Words

* Type words, for example `freenet search`. Every result has all or some of
  them, and **every** doc that has one of them is found: nothing is cut off,
  however common the word. Results are ranked by **BM25**, a standard relevance score: rare words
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
  longer word: `freen` finds `freenet` and the other **8 most common** words
  starting with `freen`. Its completions count half as much as a word you
  typed in full. This starts at **3 letters**: a shorter last word (`fr`) is
  matched as typed (suggestions still show from 2 letters).
* When more words start with it, **Show all words starting with “freen”**
  under the results searches every one of them (it reads more of the index,
  so it takes longer). A rarer word is still found by typing it in full or a
  longer start of it.
* A **space at the end** finishes the word: `freen ` (with a space) looks for
  the word `freen` only. Choosing a suggestion adds that space for you.

## Suggestions

* After a short pause the list under the box suggests the ten most common
  completions of the last word (the search uses the eight most common). They are index terms, so they may look stemmed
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
* `type:` alone, without words, lists every doc of that type, best first (by
  PageRank and freshness): `type:asocial`, `type:room`.
* After `type:` the suggestions list the types the index knows.
* Every active filter shows as a chip under the box; its **×** removes it.
* A type the index doesn't know shows an "unknown type" notice with the list
  of valid types.
* The filter applies to every doc the words find, so `type:peep freenet`
  finds every peep with `freenet`, however many pages of websites match too.

### Media

Contracts that are images, videos, audio or PDFs have the type `image`, `video`,
`audio` or `pdf` (by their content, whatever app made them), and so do posts that
show an image (Calliope and Radica posts), and FreenetTube videos: `type:image cat`. Images show as a blurred preview; click it to fetch
the image from your node (nothing is fetched before you click). Click a loaded image to
see it full screen.

### Reading a result

**Read** under a result fetches its contract from your node and shows the whole text
right here: a post with its comments, a page, a profile, with your search words
highlighted. **Show everything in this contract** shows the rest of the feed, thread or
site. Contracts of apps the index doesn't know are read too, as well as their data
allows. The reader's address keeps your search, so Back returns to the results.

Posts are shown with their formatting (Markdown) and pictures, which load when you
click them. Web pages are shown as they look, with their scripts switched off. Nothing
is fetched from the normal web: a picture hosted there is a link that opens it in a new
tab.

Big sites take a moment to unpack; a progress bar shows how far it is. On a wide
window, **Reader side by side with the results** (in the settings, ⚙) keeps the
results on the left while you read.

### Settings and the node

Your settings (the indexes searched, NSFW, side by side) are saved on your own
Freenet node. **Export** in the settings saves them to a file; **Import** loads such
a file, for example on another node. A link that names indexes or NSFW applies to
that visit without changing your saved settings. Right of **Top sites**, a dot shows
the connection to your node: green **Connected**, red **Connecting...** or
**Disconnected** (it reconnects by itself).

Your searches are remembered on your node too (the last 20). Click the empty
search field to see them: click one to search again, **×** removes it, **Clear
history** removes them all. Export and Import include them.

### NSFW

Posts their authors mark not safe for work (Radica's NSFW flag), and everything on
a board its admin marks NSFW (Calliope), have the type
`nsfw` and carry an **NSFW** badge. They are hidden unless **Show NSFW
results** is on in the settings (⚙), or the query asks for them:
`type:nsfw` lists only them.

Types are what a doc **is**:

| Type | Docs |
|---|---|
| `page` | web pages, Delta pages, asocial works and playlists, Calliope boards and threads |
| `peep` | Freebird peeps, Radica posts and comments, Calliope posts, asocial comments |
| `profile` | Freebird, Radica and asocial profiles |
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
| `radica` | Radica |
| `calliope` | Calliope |
| `pixie` | Pixie |
| e.g. `freefold` | an app's own contracts, named after the app: lowercase ASCII letters and digits, anything else becomes `-` (`My App` → `my-app`) |

The UI lists the exact app types of the index you search.

## Pages

* Results come 20 to a page. The count above them says how many there are in
  all ("123 results · page 2 of 7").
* Under the results: **Prev**, the page numbers (first, last, and the pages
  around the current one; `…` stands for the pages left out) and **Next**.
* The page is in the address as `&p=2`, so a link to a page of results works.
  A new search starts on page 1.
* The first page shows as soon as the first postings of your words arrive.
  Later pages, and a first page whose order isn't settled yet, read more of
  your words' postings first: the order of every page is the exact one.
* Turning a page fetches that page's passages (and more postings when its
  order needs them). The next page is fetched in the background while you
  read.
* Until every posting of your words has been read, the count is "up to N
  results": N is the number of documents in your words' lists (a document
  with several of your words, or one a filter leaves out, is counted anyway).

## Several indexes

* Anyone can run a clover-search crawler and publish an index under their own
  key. Add one in the settings panel (the gear next to the search box) with its
  publisher key and an optional label.
* The list lives in the page address (`#q=…&idx=<key>:<label>,…`), so bookmark
  the page or share the link to keep it. The built-in index is always searched.
* Every index is searched in parallel. Each index's scores are divided by its
  best score, the same doc found by several indexes is one result, and with
  more than one index each result names the indexes that found it. The pages
  and the count are of this merged list. To merge, the UI reads every result
  of every index (all their postings and their links), so a search over
  several indexes with many results takes longer than one over a single
  index.
* An index that fails shows a notice; the others' results still show.
* Each index filters `type:` with its own list of apps: an index without a
  type finds nothing for it, and "unknown type" shows only if no index knows
  it.

## Top sites

* **Top sites**, next to **Search tips** and in the footer (`#top` in the
  address), lists the 100 websites on Freenet that the most other sites link
  to, directly or through linked sites (their PageRank), best first.
* Each shows its title (it opens on your own node), its FreeNames names, the
  start of its main page, how many of its pages are indexed, and its source
  repository when known.
* With several indexes, each index's list is shown under the index's name.
  An index built before the list existed says so.

## Link graph

* **Link graph**, next to **Top sites** (`#graph` in the address), shows which
  crawled contracts link to which, starting from the most linked-to.
* **Graph** on a result opens it centred on that result's contract: what it
  links to on the right, what links to it on the left (green lines link both
  ways), and below, the full lists. Click any of them to move there.
* Only contracts the crawler fetched are in it; links to contracts it never
  fetched are not shown.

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
* The **snippet** is about 300 characters around the best match in the
  passage of the doc (a paragraph of 100–300 words) that matches your words
  best, with your words highlighted. **Show the whole passage** under it shows
  all of the passage. Until the passage arrives, a result shows its title,
  link and the start of its text.
* **Order approximate:** the first rows show as soon as the first postings of
  your words arrive. While more are read the notice stays and the order of
  the page may still change; when it goes away, the order is exact.
* Every search reads one consistent version of the index: a new build is
  published as new chunks and a new manifest, never by changing chunks in
  place.

## More

* Source: <https://github.com/free-network/clover-search>
* Design, ranking and index format: [DESIGN.md](../DESIGN.md)
