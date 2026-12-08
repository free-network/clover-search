use clover_index::mini::{MiniDoc, mini_build};
use clover_index::{DocKind, encode};
use ed25519_dalek::SigningKey;
use futures::executor::block_on;

use super::*;

pub(crate) const NOW: u64 = 1_790_000_000_000;
pub(crate) const SHARD_CODE: [u8; 32] = [9; 32];
pub(crate) const CHUNK_CODE: [u8; 32] = [8; 32];

/// The network: states by instance id, and a log of GETs.
#[derive(Default)]
pub(crate) struct Mem {
    pub(crate) states: HashMap<ContractInstanceId, Vec<u8>>,
    pub(crate) gets: RefCell<Vec<String>>,
}

impl Fetch for &Mem {
    async fn get(&self, name: &str, id: ContractInstanceId) -> Result<Vec<u8>, String> {
        self.gets.borrow_mut().push(name.to_owned());
        self.states
            .get(&id)
            .cloned()
            .ok_or_else(|| "not found on the network".into())
    }
}

pub(crate) fn sk() -> SigningKey {
    SigningKey::from_bytes(&[3; 32])
}

impl Mem {
    pub(crate) fn put_manifest<T: serde::Serialize>(&mut self, payload: &T) {
        let state = shard::sign(&sk(), MANIFEST_SHARD, NOW, &encode(payload));
        self.states.insert(
            shard::instance_id(&SHARD_CODE, &sk().verifying_key(), MANIFEST_SHARD),
            state,
        );
    }

    pub(crate) fn id(h: &ChunkHash, kind: ChunkKind) -> ContractInstanceId {
        shard::chunk_instance_id(&CHUNK_CODE, h, kind)
    }
}

pub(crate) fn engine(mem: &Mem) -> Engine<&Mem> {
    Engine::new(mem, sk().verifying_key(), SHARD_CODE, CHUNK_CODE)
}

/// A published index of `docs`: (text, pagerank), titled by their text.
pub(crate) fn publish(docs: &[(&str, f32)]) -> Mem {
    let docs: Vec<MiniDoc> = docs
        .iter()
        .map(|(t, pr)| MiniDoc {
            title: t.to_string(),
            ..MiniDoc::page(t, *pr)
        })
        .collect();
    publish_docs(&docs, 4, 8)
}

pub(crate) fn publish_docs(docs: &[MiniDoc], buckets: u32, block_docs: usize) -> Mem {
    let ix = mini_build(docs, buckets, block_docs, NOW);
    let mut mem = Mem::default();
    for (h, (kind, state)) in &ix.chunks {
        mem.states.insert(Mem::id(h, *kind), state.clone());
    }
    mem.put_manifest(&ix.manifest);
    mem
}

pub(crate) fn manifest_of(mem: &Mem) -> Manifest {
    let vk = sk().verifying_key();
    let state = &mem.states[&shard::instance_id(&SHARD_CODE, &vk, MANIFEST_SHARD)];
    decode(shard::verify(&vk, MANIFEST_SHARD, state).unwrap().payload).unwrap()
}

fn titles(o: &Outcome) -> Vec<&str> {
    o.hits.iter().map(|h| h.title()).collect()
}

#[test]
fn two_waves_and_a_session_cache() {
    let mem = publish(&[
        ("freenet search", 0.0),
        ("cooking recipes", 0.0),
        ("freenet freenet blog", 0.0),
        ("freenet node", 1.0),
    ]);
    let e = engine(&mem);
    let mut stages = vec![];
    let o = block_on(e.search("Freenet ", NOW, 1, Mode::Exact, |s| stages.push(s))).unwrap();
    assert_eq!(
        titles(&o),
        ["freenet node", "freenet freenet blog", "freenet search"]
    );
    assert!(!o.approximate && o.total_exact);
    // Each wave is announced with its GETs (the head and the dictionary), and each GET
    // reports when it is done.
    assert_eq!(
        stages,
        [
            Stage::Manifest,
            Stage::Fetched,
            Stage::Heads(2),
            Stage::Fetched,
            Stage::Fetched,
            Stage::Passages(1),
            Stage::Fetched
        ]
    );
    // Fed to the progress bar: every planned GET done.
    let mut bar = crate::progress::Bar::new(1);
    for s in &stages {
        bar.event(0, *s);
    }
    assert_eq!(bar.value(), Some((4, 4)));
    // The rows come with their metadata and best passage.
    let top = &o.hits[0];
    assert_eq!(top.meta.as_ref().unwrap().kind, DocKind::Page);
    assert_eq!(top.passage.as_deref(), Some("freenet node"));
    assert_eq!(o.words, ["freenet"]);

    // Again: all from the session cache.
    let before = mem.gets.borrow().len();
    let mut stages = vec![];
    let again = block_on(e.search("freenet ", NOW, 1, Mode::Exact, |s| stages.push(s))).unwrap();
    assert_eq!(again, o);
    assert!(stages.is_empty());
    assert_eq!(mem.gets.borrow().len(), before);

    // Before wave 2 the rows carry the inline titles and teasers.
    let r = block_on(e.rank("freenet ", NOW, 1, Mode::TierA, false, |_| {})).unwrap();
    let rows = block_on(e.docs(&r.manifest, &r.hits, false, |_| {})).unwrap();
    assert_eq!(rows[0].title(), "freenet node");
    assert_eq!(
        rows[0].ranked.display.as_ref().unwrap().teaser,
        "freenet node"
    );
    assert!(rows[0].meta.is_none());

    assert!(
        block_on(e.search("absent ", NOW, 1, Mode::Exact, |_| {}))
            .unwrap()
            .hits
            .is_empty()
    );
    assert!(
        block_on(e.search("!!!", NOW, 1, Mode::Exact, |_| {}))
            .unwrap()
            .hits
            .is_empty()
    );
}

/// A page past tier A is approximate from wave 1 and exact once the tiers are read.
#[test]
fn tiers_make_later_pages_exact() {
    let texts: Vec<String> = (0..120).map(|i| format!("bulk doc{i}")).collect();
    let docs: Vec<(&str, f32)> = texts.iter().map(|t| (t.as_str(), 0.0)).collect();
    let mem = publish(&docs);
    let e = engine(&mem);
    let approx = block_on(e.search("bulk ", NOW, 2, Mode::TierA, |_| {})).unwrap();
    assert!(approx.approximate);
    let mut stages = vec![];
    let o = block_on(e.search("bulk ", NOW, 2, Mode::Exact, |s| stages.push(s))).unwrap();
    assert!(!o.approximate);
    assert!(
        stages.iter().any(|s| matches!(s, Stage::Tiers(_))),
        "{stages:?}"
    );
    // Equal scores: doc id order.
    assert_eq!(o.hits[0].title(), "bulk doc20");
    assert_eq!(o.total, 120);
    let last = block_on(e.search("bulk ", NOW, 6, Mode::Exact, |_| {})).unwrap();
    assert_eq!(last.hits.len(), 20);
    assert_eq!(last.hits[19].title(), "bulk doc119");
}

#[test]
fn verification_failures_are_errors() {
    // A chunk whose content doesn't match its hash.
    let mut mem = publish(&[("freenet", 0.0)]);
    let m = manifest_of(&mem);
    let id = Mem::id(&m.dictionary, ChunkKind::Dictionary);
    mem.states.get_mut(&id).unwrap().push(0);
    let err = block_on(engine(&mem).search("freenet ", NOW, 1, Mode::Exact, |_| {})).unwrap_err();
    assert!(
        matches!(&err, SearchError::Invalid { shard, reason }
        if shard.starts_with("dictionary chunk") && reason.contains("hashing to")),
        "{err}"
    );

    // A missing chunk.
    let mut mem = publish(&[("freenet", 0.0)]);
    let m = manifest_of(&mem);
    for b in &m.buckets {
        mem.states.remove(&Mem::id(&b.head, ChunkKind::Head));
    }
    let err = block_on(engine(&mem).search("freenet ", NOW, 1, Mode::Exact, |_| {})).unwrap_err();
    assert!(matches!(err, SearchError::Fetch { ref shard, .. } if shard.starts_with("head chunk")));

    // A manifest signed by someone else.
    let mut mem = publish(&[("freenet", 0.0)]);
    let id = shard::instance_id(&SHARD_CODE, &sk().verifying_key(), MANIFEST_SHARD);
    let forged = shard::sign(&SigningKey::from_bytes(&[4; 32]), MANIFEST_SHARD, NOW, b"x");
    mem.states.insert(id, forged);
    let err = block_on(engine(&mem).search("x", NOW, 1, Mode::Exact, |_| {})).unwrap_err();
    assert!(matches!(err, SearchError::Invalid { .. }), "{err}");

    // Another format version.
    let mut mem = publish(&[("freenet", 0.0)]);
    let mut m = manifest_of(&mem);
    m.format_version = 5;
    mem.put_manifest(&m);
    let err = block_on(engine(&mem).search("x", NOW, 1, Mode::Exact, |_| {})).unwrap_err();
    assert_eq!(
        err,
        SearchError::Format {
            index: 5,
            ui: FORMAT_VERSION
        }
    );
    assert!(
        err.to_string()
            .contains("a matching UI has to be published")
    );
}

#[test]
fn completes_and_expands_the_last_word() {
    let mem = publish(&[
        ("freenet search", 0.0),
        ("freedom fighters", 0.0),
        ("freenet node", 0.0),
        ("cooking", 0.0),
    ]);
    let e = engine(&mem);
    assert_eq!(block_on(e.complete("fre")).unwrap(), ["freenet", "freedom"]);
    assert_eq!(block_on(e.complete("search freen")).unwrap(), ["freenet"]);
    assert!(block_on(e.complete("fre ")).unwrap().is_empty());
    assert!(block_on(e.complete("f")).unwrap().is_empty());
    // The search reuses the cached ranges.
    let mut stages = vec![];
    let o = block_on(e.search("fre", NOW, 1, Mode::Exact, |s| stages.push(s))).unwrap();
    assert!(!stages.iter().any(|s| matches!(s, Stage::Ranges(_))));
    let mut found = titles(&o);
    found.sort();
    assert_eq!(
        found,
        ["freedom fighters", "freenet node", "freenet search"]
    );
    assert!(
        block_on(e.search("fre ", NOW, 1, Mode::Exact, |_| {}))
            .unwrap()
            .hits
            .is_empty()
    );
    // A fresh engine reports the ranges round trip first.
    let e = engine(&mem);
    let mut stages = vec![];
    block_on(e.search("cook", NOW, 1, Mode::Exact, |s| stages.push(s))).unwrap();
    assert_eq!(stages[..2], [Stage::Manifest, Stage::Fetched]);
    assert!(matches!(stages[2], Stage::Ranges(_)), "{stages:?}");
}

#[test]
fn type_filters() {
    let mem = publish(&[
        ("freenet search", 0.0),
        ("freenet node", 1.0),
        ("cooking", 0.0),
    ]);
    let e = engine(&mem);
    let search = |q: &str| block_on(e.search(q, NOW, 1, Mode::Exact, |_| {})).unwrap();
    assert_eq!(
        titles(&search("type:page freenet ")),
        ["freenet node", "freenet search"]
    );
    assert_eq!(
        titles(&search("type:website freenet ")),
        ["freenet node", "freenet search"]
    );
    assert!(search("type:peep freenet ").hits.is_empty());
    let o = search("type:Nope freenet ");
    assert!(o.hits.is_empty());
    assert_eq!(o.unknown_types, ["nope"]);
    assert_eq!(search("type:website").total, 3);
    assert!(
        block_on(e.types())
            .unwrap()
            .contains(&"freenames".to_string())
    );
}

/// Passage blocks are dropped past the byte budget and fetched again when needed.
#[test]
fn passage_cache_is_bounded() {
    let texts: Vec<String> = (0..40)
        .map(|i| format!("word{i} {}", "filler ".repeat(50)))
        .collect();
    let docs: Vec<(&str, f32)> = texts.iter().map(|t| (t.as_str(), 0.0)).collect();
    let docs: Vec<MiniDoc> = docs.iter().map(|(t, p)| MiniDoc::page(t, *p)).collect();
    let mem = publish_docs(&docs, 2, 1);
    let e = Engine::with_budget(&mem, sk().verifying_key(), SHARD_CODE, CHUNK_CODE, 1000);
    for i in 0..40 {
        let o = block_on(e.search(&format!("word{i} "), NOW, 1, Mode::Exact, |_| {})).unwrap();
        assert!(
            o.hits[0]
                .passage
                .as_deref()
                .unwrap()
                .starts_with(&format!("word{i} "))
        );
    }
    assert!(e.cache.borrow().passages.total <= 1000 || e.cache.borrow().passages.blocks.len() == 1);
    assert!(e.cache.borrow().passages.blocks.len() < 40);
    let before = mem.gets.borrow().len();
    block_on(e.search("word0 ", NOW, 1, Mode::Exact, |_| {})).unwrap();
    assert_eq!(
        mem.gets.borrow().len(),
        before + 1,
        "evicted: fetched again"
    );
}

/// An unfinished word reads only the heads of its 8 most frequent completions;
/// every completion on request.
#[test]
fn expands_to_the_top_completions_unless_asked_for_all() {
    let texts: Vec<String> = (0..10)
        .flat_map(|i| (0..(10 - i)).map(move |k| format!("zeta{i} doc{k}")))
        .collect();
    let docs: Vec<(&str, f32)> = texts.iter().map(|t| (t.as_str(), 0.0)).collect();
    let mem = publish(&docs);
    let e = engine(&mem);
    let top = block_on(e.rank("zet", NOW, 1, Mode::Complete, false, |_| {})).unwrap();
    assert_eq!(
        (top.prefix.as_deref(), top.more_completions),
        (Some("zet"), 2)
    );
    assert_eq!(top.total, (3..=10).sum::<usize>(), "zeta0..zeta7");
    let all = block_on(e.rank("zet", NOW, 1, Mode::Complete, true, |_| {})).unwrap();
    assert_eq!(all.more_completions, 0);
    assert_eq!(all.total, (1..=10).sum::<usize>());
    // The full word finds a left-out completion's docs.
    let one = block_on(e.rank("zeta9 ", NOW, 1, Mode::Complete, false, |_| {})).unwrap();
    assert_eq!(one.total, 1);
}

/// Wave-1 rows carry their link inline (clickable before wave 2).
#[test]
fn wave_one_rows_have_links() {
    let mem = publish(&[("freenet search", 0.0)]);
    let e = engine(&mem);
    let r = block_on(e.rank("freenet ", NOW, 1, Mode::TierA, false, |_| {})).unwrap();
    let rows = block_on(e.docs(&r.manifest, &r.hits, false, |_| {})).unwrap();
    assert!(rows[0].meta.is_none());
    assert_eq!(
        rows[0].link(),
        Some("freenet:E4m5WbaC4cdbpDjL82WfYUnrM9iMnfaaN8Tsn7UHPMjZ/")
    );
}

fn site(n: u8, title: &str) -> clover_index::TopSite {
    clover_index::TopSite {
        id: format!("id{n}"),
        title: title.into(),
        description: format!("about {title}"),
        link: format!("freenet:id{n}/"),
        aliases: vec![format!("{title}.fn")],
        source: (n == 0).then(|| "https://github.com/freenet/river".into()),
        pages: 10 * u32::from(n) + 1,
    }
}

/// Put a top sites list of `titles` into `mem`'s index; its chunk hash.
pub(crate) fn add_top_sites(mem: &mut Mem, titles: &[&str]) -> clover_index::TopSites {
    let sites = clover_index::TopSites {
        sites: titles
            .iter()
            .enumerate()
            .map(|(i, t)| site(i as u8, t))
            .collect(),
    };
    let state = encode(&sites);
    let h = ChunkHash::of(&state);
    mem.states.insert(Mem::id(&h, ChunkKind::TopSites), state);
    let mut m = manifest_of(mem);
    m.top_sites = Some(h);
    mem.put_manifest(&m);
    sites
}

#[test]
fn top_sites() {
    // An index built before top sites has no list: only the manifest is fetched.
    let mut mem = publish(&[("freenet node", 1.0)]);
    let mut stages = vec![];
    assert_eq!(
        block_on(engine(&mem).top_sites(|s| stages.push(s))).unwrap(),
        None
    );
    assert_eq!(stages, [Stage::Manifest, Stage::Fetched]);

    let sites = add_top_sites(&mut mem, &["river", "delta"]);
    let e = engine(&mem);
    let mut stages = vec![];
    assert_eq!(
        block_on(e.top_sites(|s| stages.push(s))).unwrap(),
        Some(sites.clone())
    );
    assert_eq!(
        stages,
        [
            Stage::Manifest,
            Stage::Fetched,
            Stage::TopSites,
            Stage::Fetched
        ]
    );
    // Again: from the session cache, no GET, no progress.
    let before = mem.gets.borrow().len();
    let mut stages = vec![];
    assert_eq!(
        block_on(e.top_sites(|s| stages.push(s))).unwrap(),
        Some(sites)
    );
    assert!(stages.is_empty());
    assert_eq!(mem.gets.borrow().len(), before);

    // A missing or tampered chunk is an error.
    let mut broken = publish(&[("freenet node", 1.0)]);
    add_top_sites(&mut broken, &["river"]);
    let h = manifest_of(&broken).top_sites.unwrap();
    broken
        .states
        .insert(Mem::id(&h, ChunkKind::TopSites), b"tampered".to_vec());
    assert!(matches!(
        block_on(engine(&broken).top_sites(|_| {})),
        Err(SearchError::Invalid { .. })
    ));
    broken.states.remove(&Mem::id(&h, ChunkKind::TopSites));
    assert!(matches!(
        block_on(engine(&broken).top_sites(|_| {})),
        Err(SearchError::Fetch { .. })
    ));
}
