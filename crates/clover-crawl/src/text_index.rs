//! Local tantivy index of doc text, tokenized with `clover_index::tokenize`.

use std::path::Path;

use anyhow::{Context, Result};
use tantivy::collector::{DocSetCollector, TopDocs};
use tantivy::directory::MmapDirectory;
use tantivy::query::{QueryParser, TermQuery};
use tantivy::schema::{
    FAST, Field, INDEXED, IndexRecordOption, STORED, STRING, Schema, TextFieldIndexing,
    TextOptions, Value,
};
use tantivy::tokenizer::{Token, TokenStream, Tokenizer};
use tantivy::{Index, IndexReader, IndexWriter, ReloadPolicy, TantivyDocument, Term};

use crate::extract::{Doc, DocKind};

const TOKENIZER: &str = "clover";
/// Writer memory budget per indexing thread. Tantivy splits the budget over its threads
/// (at most 8) and wants at least 15 MB each; a budget, not an allocation: it fills only
/// between commits (`reprocess` commits once per batch of contracts).
const WRITER_HEAP_PER_THREAD: usize = 50_000_000;
/// Tantivy's `MAX_NUM_THREAD` (not exported): `Index::writer` uses at most this many.
const TANTIVY_MAX_THREADS: usize = 8;

/// Tantivy adapter for `clover_index::tokenize`, so the local index and the published
/// shards split text the same way. The tokenizer yields terms without source offsets, so
/// every token spans the whole input.
#[derive(Clone)]
struct CloverTokenizer;

struct CloverTokenStream {
    tokens: Vec<Token>,
    next: usize,
}

impl Tokenizer for CloverTokenizer {
    type TokenStream<'a> = CloverTokenStream;

    fn token_stream<'a>(&'a mut self, text: &'a str) -> CloverTokenStream {
        let tokens = clover_index::tokenize(text)
            .into_iter()
            .enumerate()
            .map(|(position, term)| Token {
                offset_from: 0,
                offset_to: text.len(),
                position,
                text: term,
                position_length: 1,
            })
            .collect();
        CloverTokenStream { tokens, next: 0 }
    }
}

impl TokenStream for CloverTokenStream {
    fn advance(&mut self) -> bool {
        self.next += 1;
        self.next <= self.tokens.len()
    }

    fn token(&self) -> &Token {
        &self.tokens[self.next - 1]
    }

    fn token_mut(&mut self) -> &mut Token {
        &mut self.tokens[self.next - 1]
    }
}

pub fn doc_kind_str(kind: DocKind) -> &'static str {
    match kind {
        DocKind::Page => "page",
        DocKind::Peep => "peep",
        DocKind::Profile => "profile",
        DocKind::Room => "room",
        DocKind::App => "app",
    }
}

struct Fields {
    doc_id: Field,
    contract_id: Field,
    title: Field,
    text: Field,
    link: Field,
    kind: Field,
    ts: Field,
    author: Field,
    /// Names other contracts give this doc's contract (FreeNames records), one value each.
    aliases: Field,
    /// The contract's best source repo as `owner/repo` and `owner`, one value each.
    source: Field,
    /// The LLM's tags for the doc, one value each.
    tags: Field,
    /// The LLM's answer for the doc (`llm::Judgment` JSON), stored only.
    llm: Field,
}

fn schema() -> (Schema, Fields) {
    let mut b = Schema::builder();
    let text_opts = TextOptions::default()
        .set_indexing_options(
            TextFieldIndexing::default()
                .set_tokenizer(TOKENIZER)
                .set_index_option(IndexRecordOption::WithFreqsAndPositions),
        )
        .set_stored();
    let fields = Fields {
        doc_id: b.add_u64_field("doc_id", INDEXED | STORED | FAST),
        contract_id: b.add_text_field("contract_id", STRING | STORED),
        title: b.add_text_field("title", text_opts.clone()),
        text: b.add_text_field("text", text_opts.clone()),
        link: b.add_text_field("link", STORED),
        kind: b.add_text_field("kind", STRING | STORED),
        ts: b.add_u64_field("ts", STORED | FAST),
        author: b.add_text_field("author", STRING | STORED),
        aliases: b.add_text_field("aliases", text_opts.clone()),
        source: b.add_text_field("source", text_opts.clone()),
        tags: b.add_text_field("tags", text_opts),
        llm: b.add_text_field("llm", STORED),
    };
    (b.build(), fields)
}

pub struct Hit {
    pub score: f32,
    pub doc_id: u64,
    pub title: String,
    pub link: String,
    pub aliases: Vec<String>,
    pub source: Vec<String>,
}

pub struct TextIndex {
    index: Index,
    reader: IndexReader,
    fields: Fields,
}

impl TextIndex {
    pub fn open(dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let (schema, fields) = schema();
        let index =
            Index::open_or_create(MmapDirectory::open(dir)?, schema).with_context(|| {
                format!(
                    "opening tantivy index in {} (after a schema change it must be rebuilt: \
                     see DESIGN.md §3, \"Rebuilding the local index\")",
                    dir.display()
                )
            })?;
        Self::init(index, fields)
    }

    #[cfg(test)]
    pub fn open_in_ram() -> Result<Self> {
        let (schema, fields) = schema();
        Self::init(Index::create_in_ram(schema), fields)
    }

    fn init(index: Index, fields: Fields) -> Result<Self> {
        index.tokenizers().register(TOKENIZER, CloverTokenizer);
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()?;
        Ok(Self {
            index,
            reader,
            fields,
        })
    }

    pub fn writer(&self) -> Result<IndexWriter> {
        let threads = std::thread::available_parallelism()
            .context("number of CPUs")?
            .get()
            .min(TANTIVY_MAX_THREADS);
        Ok(self.index.writer(WRITER_HEAP_PER_THREAD * threads)?)
    }

    pub fn delete(&self, w: &IndexWriter, doc_id: u64) {
        w.delete_term(Term::from_field_u64(self.fields.doc_id, doc_id));
    }

    /// Replace the indexed copy of `doc`, whose contract has these aliases and source terms
    /// (see [`crate::sources::source_terms`]), with its LLM answer `llm` if it has one.
    #[allow(clippy::too_many_arguments)]
    pub fn upsert(
        &self,
        w: &IndexWriter,
        doc_id: u64,
        contract_id: &str,
        doc: &Doc,
        aliases: &[String],
        source: &[String],
        llm: Option<&str>,
    ) -> Result<()> {
        self.delete(w, doc_id);
        let f = &self.fields;
        let mut d = TantivyDocument::new();
        if let Some(json) = llm {
            self.add_llm(&mut d, json);
        }
        for a in aliases {
            d.add_text(f.aliases, a);
        }
        for t in source {
            d.add_text(f.source, t);
        }
        d.add_u64(f.doc_id, doc_id);
        d.add_text(f.contract_id, contract_id);
        d.add_text(f.title, &doc.title);
        d.add_text(f.text, &doc.text);
        d.add_text(f.link, &doc.link);
        d.add_text(f.kind, doc_kind_str(doc.kind));
        if let Some(ts) = doc.ts {
            d.add_u64(f.ts, ts);
        }
        if let Some(author) = &doc.author {
            d.add_text(f.author, author);
        }
        w.add_document(d)?;
        Ok(())
    }

    /// Re-index every committed doc of `contract_id` with a new alias set. Returns how many
    /// docs were rewritten.
    pub fn set_aliases(
        &self,
        w: &IndexWriter,
        contract_id: &str,
        aliases: &[String],
    ) -> Result<usize> {
        self.rewrite(w, contract_id, self.fields.aliases, aliases)
    }

    /// Re-index every committed doc of `contract_id` with new source terms. Returns how many
    /// docs were rewritten.
    pub fn set_source(
        &self,
        w: &IndexWriter,
        contract_id: &str,
        source: &[String],
    ) -> Result<usize> {
        self.rewrite(w, contract_id, self.fields.source, source)
    }

    /// Re-index every committed doc of `contract_id` with `values` in the multi-valued text
    /// field `replaced`, keeping every other field.
    fn rewrite(
        &self,
        w: &IndexWriter,
        contract_id: &str,
        replaced: Field,
        values: &[String],
    ) -> Result<usize> {
        let term = Term::from_field_text(self.fields.contract_id, contract_id);
        self.rewrite_where(w, term, &[replaced], |d| {
            for v in values {
                d.add_text(replaced, v);
            }
        })
    }

    /// Re-index committed doc `doc_id` with the LLM answer `json` (`llm::Judgment`).
    /// Returns whether the doc is indexed.
    pub fn set_llm(&self, w: &IndexWriter, doc_id: u64, json: &str) -> Result<bool> {
        let term = Term::from_field_u64(self.fields.doc_id, doc_id);
        let f = &self.fields;
        let n = self.rewrite_where(w, term, &[f.tags, f.llm], |d| self.add_llm(d, json))?;
        Ok(n > 0)
    }

    fn add_llm(&self, d: &mut TantivyDocument, json: &str) {
        d.add_text(self.fields.llm, json);
        for t in crate::llm::Judgment::parse(json).map_or(vec![], |j| j.tags) {
            d.add_text(self.fields.tags, t);
        }
    }

    /// Re-index every committed doc matching `term`, without the values of `replaced` and
    /// with what `add` adds. Returns how many docs were rewritten.
    fn rewrite_where(
        &self,
        w: &IndexWriter,
        term: Term,
        replaced: &[Field],
        add: impl Fn(&mut TantivyDocument),
    ) -> Result<usize> {
        self.reader.reload()?;
        let searcher = self.reader.searcher();
        let addrs = searcher.search(
            &TermQuery::new(term, IndexRecordOption::Basic),
            &DocSetCollector,
        )?;
        for addr in &addrs {
            let old: TantivyDocument = searcher.doc(*addr)?;
            let doc_id = old
                .get_first(self.fields.doc_id)
                .and_then(|v| v.as_u64())
                .context("indexed doc without doc_id")?;
            let mut d = TantivyDocument::new();
            for (field, value) in old.field_values() {
                if !replaced.contains(&field) {
                    d.add_field_value(field, value);
                }
            }
            add(&mut d);
            self.delete(w, doc_id);
            w.add_document(d)?;
        }
        Ok(addrs.len())
    }

    /// What the LLM is shown of committed doc `doc_id`, with its author; `None` when it is
    /// not indexed.
    pub fn doc_text(&self, doc_id: u64) -> Result<Option<(crate::llm::DocText, Option<String>)>> {
        let searcher = self.reader.searcher();
        let q = TermQuery::new(
            Term::from_field_u64(self.fields.doc_id, doc_id),
            IndexRecordOption::Basic,
        );
        let Some(&addr) = searcher.search(&q, &DocSetCollector)?.iter().next() else {
            return Ok(None);
        };
        let d: TantivyDocument = searcher.doc(addr)?;
        let text = |field| {
            d.get_first(field)
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_owned()
        };
        let f = &self.fields;
        let author = Some(text(f.author)).filter(|a| !a.is_empty());
        Ok(Some((
            crate::llm::DocText {
                kind: text(f.kind),
                title: text(f.title),
                link: text(f.link),
                text: text(f.text),
            },
            author,
        )))
    }

    /// Make committed changes visible to [`Self::doc_text`].
    pub fn reload(&self) -> Result<()> {
        Ok(self.reader.reload()?)
    }

    /// BM25 over title, text, aliases, source and tags.
    pub fn query(&self, query: &str, limit: usize) -> Result<Vec<Hit>> {
        self.reader.reload()?;
        let searcher = self.reader.searcher();
        let parser = QueryParser::for_index(
            &self.index,
            vec![
                self.fields.title,
                self.fields.text,
                self.fields.aliases,
                self.fields.source,
                self.fields.tags,
            ],
        );
        let q = parser.parse_query(query)?;
        let top = searcher.search(&q, &TopDocs::with_limit(limit).order_by_score())?;
        top.into_iter()
            .map(|(score, addr)| {
                let d: TantivyDocument = searcher.doc(addr)?;
                let text = |field| {
                    d.get_first(field)
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string()
                };
                Ok(Hit {
                    score,
                    doc_id: d
                        .get_first(self.fields.doc_id)
                        .and_then(|v| v.as_u64())
                        .context("indexed doc without doc_id")?,
                    title: text(self.fields.title),
                    link: text(self.fields.link),
                    aliases: d
                        .get_all(self.fields.aliases)
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect(),
                    source: d
                        .get_all(self.fields.source)
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect(),
                })
            })
            .collect()
    }
}
