//! LLM summaries and relevancy (DESIGN §3 "LLM judgments"): every indexed doc is sent once
//! (per content hash and [`LLM_VERSION`]) to an OpenAI-compatible endpoint (DeepSeek by
//! default) as a swiftide agent. Its tools read the doc's own contract only ([`Contract`]:
//! its other docs, a web container's files), so a judgment depends on nothing else; it
//! answers through a stop tool whose arguments are a [`Judgment`]. The crawl keeps that raw
//! answer (JSON) in the crawl database; processing merges it with the doc, and the build
//! turns it into points ([`Judgment::score`]), so weights change without new calls.

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use schemars::{JsonSchema, schema_for};
use serde::{Deserialize, Serialize};
use swiftide::Tool;
use swiftide::agents::Agent;
use swiftide::agents::StopReason;
use swiftide::agents::tools::control::StopWithArgs;
use swiftide::chat_completion::errors::ToolError;
use swiftide::chat_completion::{Tool as _, ToolOutput};
use swiftide::integrations::openai::{OpenAI, Options};
use swiftide::traits::AgentContext;

/// Bump when the prompt or [`Judgment`] changes. Answers of an older version stay in use;
/// a doc is judged again once its contract was re-fetched after it was judged.
pub const LLM_VERSION: u32 = 3;

pub const DEFAULT_BASE_URL: &str = "https://api.deepseek.com";
pub const DEFAULT_MODEL: &str = "deepseek-flash";
/// Characters of a doc's text sent to the model.
const MAX_TEXT_CHARS: usize = 6000;
const MAX_TITLE_CHARS: usize = 120;
const MAX_DESCRIPTION_CHARS: usize = 300;
const MAX_TAGS: usize = 10;
/// Longer tags are dropped, not cut: a cut word is no tag.
const MAX_TAG_CHARS: usize = 32;
/// A doc with fewer letters and digits than this besides its title is not sent to the
/// model ([`trivial`]).
const MIN_TEXT_CHARS: usize = 40;
/// Words about a page's form rather than its topic; the model is told not to tag with
/// them, and tags that still are are dropped.
const FORM_TAGS: &[&str] = &[
    "stub",
    "redirect",
    "mirror",
    "wikipedia mirror",
    "copy",
    "placeholder",
    "template",
    "boilerplate",
    "empty",
    "empty page",
    "no content",
    "page",
    "website",
    "html",
    "wiki",
];
const TIMEOUT: Duration = Duration::from_secs(300);
/// Model turns per judgment (each tool call is one).
const MAX_STEPS: usize = 8;
/// Entries per page of a listing tool.
const LIST_PAGE: usize = 100;
/// Characters of another page, or bytes of a file, a tool returns.
pub const TOOL_TEXT: usize = 4000;

/// How much real information a doc holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Substance {
    None,
    Thin,
    Moderate,
    Rich,
}

/// How well-formed a doc's writing is, in its own language.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Coherence {
    Poor,
    Ok,
    Good,
}

/// The model's answer for one doc, as stored (version 3; [`JudgmentV2`] answers are read
/// into it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Judgment {
    /// A short English title naming the document's subject, at most 120 characters.
    /// About what it says, not how it is published: no "mirror", "stub", "redirect",
    /// "Wikipedia", "excerpt", file names, sizes or ids.
    pub title: String,
    /// What the document says about its subject, in English plain text, at most 300
    /// characters. Its content only: not its source, site, format, size, links or
    /// contract.
    pub description: String,
    /// Up to 10 lowercase English tags naming its topics (subjects, fields, names,
    /// places), each at most 32 characters, words separated by spaces. Never words about
    /// the page's form or quality such as stub, redirect, mirror, copy, placeholder,
    /// template, empty or wikipedia.
    pub tags: Vec<String>,
    /// True when it holds content a human can actually read: not code dumps, keys,
    /// hashes, encoded or binary data, or bare lists of identifiers. False for a page with
    /// no text of its own besides its title, such as a redirect.
    pub readable: bool,
    /// How much real information it holds.
    pub substance: Substance,
    /// True when it reproduces content published elsewhere: a mirror, an archive or a
    /// repost of another work, however faithful.
    pub copy: bool,
    /// True when it is boilerplate rather than content: a default, template, sample or
    /// test page, or generated scaffolding.
    pub template: bool,
    /// True when it is spam, a scam, SEO filler or machine-generated junk.
    pub spam: bool,
    /// True when it is a finished document: not a stub, placeholder, error page,
    /// "coming soon" page or empty listing. An excerpt or an article's lead section that
    /// reads as a whole is complete.
    pub complete: bool,
    /// How well-formed its writing is, in its own language.
    pub coherence: Coherence,
    /// True when it is a useful directory or index pointing to other content.
    pub hub: bool,
    /// True when it is not safe for work: sexual, pornographic or gory content.
    pub nsfw: bool,
}

/// A version-2 answer: one `original` where version 3 has `copy` and `template`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JudgmentV2 {
    title: String,
    description: String,
    tags: Vec<String>,
    readable: bool,
    substance: Substance,
    original: bool,
    spam: bool,
    complete: bool,
    coherence: Coherence,
    hub: bool,
    nsfw: bool,
}

impl From<JudgmentV2> for Judgment {
    /// `original: false` meant copy or template; both lose its points, as before.
    fn from(v: JudgmentV2) -> Self {
        Judgment {
            title: v.title,
            description: v.description,
            tags: v.tags,
            readable: v.readable,
            substance: v.substance,
            copy: !v.original,
            template: !v.original,
            spam: v.spam,
            complete: v.complete,
            coherence: v.coherence,
            hub: v.hub,
            nsfw: v.nsfw,
        }
    }
}

impl Judgment {
    /// Relevancy in points, 0..=100 (DESIGN §4).
    pub fn score(&self) -> u8 {
        let pts = |b: bool, p: u8| if b { p } else { 0 };
        pts(self.readable, 20)
            + match self.substance {
                Substance::None => 0,
                Substance::Thin => 7,
                Substance::Moderate => 14,
                Substance::Rich => 20,
            }
            + pts(!self.template, 10)
            + pts(!self.copy, 5)
            + pts(!self.spam, 15)
            + pts(self.complete, 10)
            + match self.coherence {
                Coherence::Poor => 0,
                Coherence::Ok => 5,
                Coherence::Good => 10,
            }
            + pts(self.hub, 10)
    }

    /// Hold the summary to its limits: models overshoot them now and then.
    fn clean(mut self) -> Self {
        let cut = |s: &str, n: usize| s.trim().chars().take(n).collect::<String>();
        self.title = cut(&self.title, MAX_TITLE_CHARS);
        self.description = cut(&self.description, MAX_DESCRIPTION_CHARS);
        let mut tags: Vec<String> = Vec::new();
        for t in &self.tags {
            let t = t
                .to_lowercase()
                .replace(['-', '_'], " ")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            if !t.is_empty()
                && t.chars().count() <= MAX_TAG_CHARS
                && !FORM_TAGS.contains(&t.as_str())
                && !tags.contains(&t)
                && tags.len() < MAX_TAGS
            {
                tags.push(t);
            }
        }
        self.tags = tags;
        self
    }

    /// A stored answer of any version; `None` (logged) for one that no longer parses.
    pub fn parse(json: &str) -> Option<Self> {
        serde_json::from_str(json)
            .or_else(|_| serde_json::from_str::<JudgmentV2>(json).map(Self::from))
            .inspect_err(|e| tracing::warn!("stored LLM judgment does not parse: {e}"))
            .ok()
    }
}

/// The answer for a doc with no text of its own besides its title (an empty page, a
/// redirect), given without asking the model.
pub fn trivial(d: &DocText) -> Option<Judgment> {
    let own = d.text.replacen(d.title.trim(), "", 1);
    if own.chars().filter(|c| c.is_alphanumeric()).count() >= MIN_TEXT_CHARS {
        return None;
    }
    Some(Judgment {
        title: d.title.trim().chars().take(MAX_TITLE_CHARS).collect(),
        description: String::new(),
        tags: Vec::new(),
        readable: false,
        substance: Substance::None,
        copy: false,
        template: true,
        spam: false,
        complete: false,
        coherence: Coherence::Poor,
        hub: false,
        nsfw: false,
    })
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// What the model sees of a doc.
#[derive(Debug, Clone)]
pub struct DocText {
    pub kind: String,
    pub title: String,
    pub link: String,
    pub text: String,
}

/// What the judge's tools may read: the judged doc's contract, nothing else.
#[derive(Debug, Default)]
pub struct Contract {
    /// Its docs: item key, title, and text cut to [`TOOL_TEXT`] chars.
    pub pages: Vec<(String, String, String)>,
    /// A web container's files: path, size, and first [`TOOL_TEXT`] bytes. Empty for
    /// other contracts.
    pub files: Vec<(String, u64, Vec<u8>)>,
}

const SYSTEM: &str = "You review one document found on Freenet, a peer-to-peer network, \
for a search engine: summarize it and judge how useful it is to a human searcher. Answer \
in English whatever the document's language. You may look at the rest of the contract the \
document comes from (its other pages, and a website's files) when that helps you judge it, \
for example to tell a template or a copy from original content; most documents need no \
tools. Judge the document itself, not the rest of the contract. When done, call `stop` \
with your judgment as its arguments.

Title, description and tags are shown to searchers and must follow one standard for \
every document:
- They are about the document's subject only. Its form, source and quality (a mirror, a \
copy, a redirect, a stub, an excerpt, a template, which site or wiki it comes from, its \
size or format) go only in the fields made for them: copy, template, complete, readable, \
substance. Never write words like mirror, stub, redirect, Wikipedia, excerpt, page, \
document or website about the document itself.
- Title: the name of the subject as a searcher would type it, in its usual spelling: \
\"Bernstein polynomial\", \"Joseph L. Doob\", \"Skandragon's Dev Notes\". For a post \
or article with a headline of its own, that headline. Add a short qualifier in \
parentheses only to tell apart a common name: \"Decline (disambiguation)\", \"DM32 \
(calculator)\". No prefixes, suffixes, dashes or quotes around it.
- Description: one or two plain sentences, present tense, starting with what the subject \
is or what the text says: \"A polynomial written as a linear combination of Bernstein \
basis polynomials, used to approximate continuous functions.\" Never start with \"This \
page\", \"This document\", \"A mirror of\" or the title. Empty when the document says \
nothing beyond its title.
- Tags: 3 to 8, most specific first: the subject itself if it is a known term, then its \
field, then the broader field, then notable people, places, software or organizations it \
is about. Singular lowercase nouns as they are commonly written (\"number theory\", \
\"privacy\", \"rust\"), spaces between words, no hyphens. Use the common broad field \
names: mathematics, physics, computer science, cryptography, software, freenet, politics, \
history, art, music, literature, science, technology.";

fn prompt(d: &DocText, c: &Contract) -> String {
    let text: String = d.text.chars().take(MAX_TEXT_CHARS).collect();
    let cut = if d.text.chars().count() > MAX_TEXT_CHARS {
        " (cut)"
    } else {
        ""
    };
    format!(
        "Kind: {kind}\nLink: {link}\nTitle: {title}\nIts contract has {pages} documents \
         and {files} files.\nText{cut}:\n<<<\n{text}\n>>>",
        kind = d.kind,
        link = d.link,
        title = d.title,
        pages = c.pages.len(),
        files = c.files.len(),
    )
}

/// Entries `offset..offset + LIST_PAGE` of `items`, one per line, with a header.
fn listing(what: &str, offset: &str, items: impl ExactSizeIterator<Item = String>) -> ToolOutput {
    let n = items.len();
    let from = offset.trim().parse::<usize>().unwrap_or(0).min(n);
    let to = (from + LIST_PAGE).min(n);
    let mut out = format!("{n} {what}; {from}..{to}:\n");
    for line in items.skip(from).take(to - from) {
        out.push_str(&line);
        out.push('\n');
    }
    ToolOutput::text(out)
}

#[derive(Clone, Tool)]
#[tool(
    description = "Lists the other documents of the same contract: item key and title, 100 at a time.",
    param(name = "offset", description = "Index of the first entry, e.g. \"0\"")
)]
struct ListPages(Arc<Contract>);

impl ListPages {
    async fn list_pages(
        &self,
        _: &dyn AgentContext,
        offset: &str,
    ) -> Result<ToolOutput, ToolError> {
        let lines = self.0.pages.iter().map(|(k, t, _)| format!("{k} — {t}"));
        Ok(listing("documents", offset, lines))
    }
}

#[derive(Clone, Tool)]
#[tool(
    description = "Reads another document of the same contract by its item key (title and the start of its text).",
    param(name = "item", description = "The item key, as list_pages gives it")
)]
struct ReadPage(Arc<Contract>);

impl ReadPage {
    async fn read_page(&self, _: &dyn AgentContext, item: &str) -> Result<ToolOutput, ToolError> {
        Ok(match self.0.pages.iter().find(|(k, _, _)| k == item) {
            Some((_, title, text)) => ToolOutput::text(format!("Title: {title}\n{text}")),
            None => ToolOutput::fail(format!("no document {item:?} in this contract")),
        })
    }
}

#[derive(Clone, Tool)]
#[tool(
    description = "Lists the files of this website's archive: path and size, 100 at a time.",
    param(name = "offset", description = "Index of the first entry, e.g. \"0\"")
)]
struct ListFiles(Arc<Contract>);

impl ListFiles {
    async fn list_files(
        &self,
        _: &dyn AgentContext,
        offset: &str,
    ) -> Result<ToolOutput, ToolError> {
        let lines = self
            .0
            .files
            .iter()
            .map(|(p, n, _)| format!("{p} ({n} bytes)"));
        Ok(listing("files", offset, lines))
    }
}

#[derive(Clone, Tool)]
#[tool(
    description = "Reads the start of a file in this website's archive (text; binary files are described).",
    param(name = "path", description = "The path, as list_files gives it")
)]
struct ReadFile(Arc<Contract>);

impl ReadFile {
    async fn read_file(&self, _: &dyn AgentContext, path: &str) -> Result<ToolOutput, ToolError> {
        Ok(match self.0.files.iter().find(|(p, _, _)| p == path) {
            Some((_, size, head)) => match std::str::from_utf8(head) {
                // A cut may split the last char: allow a few invalid bytes at the end.
                Ok(t) => ToolOutput::text(format!("{size} bytes:\n{t}")),
                Err(e) if e.valid_up_to() + 4 >= head.len() => ToolOutput::text(format!(
                    "{size} bytes:\n{}",
                    String::from_utf8_lossy(&head[..e.valid_up_to()])
                )),
                Err(_) => ToolOutput::text(format!("a binary file of {size} bytes")),
            },
            None => ToolOutput::fail(format!("no file {path:?} in this website")),
        })
    }
}

/// The model endpoint.
#[derive(Debug, Clone)]
pub struct Llm {
    client: OpenAI,
    pub model: String,
    /// The model's list prices; `None` for a model [`prices`] doesn't know.
    pub prices: Option<Prices>,
}

/// List prices in USD per 1M tokens, off-peak; [`peak`] hours cost double.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Prices {
    pub input_cache_hit: f64,
    pub input_cache_miss: f64,
    pub output: f64,
}

/// DeepSeek's prices (api-docs.deepseek.com/quick_start/pricing, 2026-12).
pub fn prices(model: &str) -> Option<Prices> {
    let (input_cache_hit, input_cache_miss, output) = match model {
        "deepseek-flash" | "deepseek-v4-flash" => (0.003, 0.15, 0.6),
        "deepseek-v4-pro" => (0.022, 0.66, 1.98),
        _ => return None,
    };
    Some(Prices {
        input_cache_hit,
        input_cache_miss,
        output,
    })
}

/// DeepSeek's peak hours: 01-04 and 06-10 UTC, Monday to Friday. Chinese public
/// holidays are off-peak there; counting them as peak overestimates, never under.
pub fn peak(unix: i64) -> bool {
    // 1970-01-01 was a Thursday: day 0 is weekday 3 counting from Monday.
    let weekday = (unix.div_euclid(86_400) + 3).rem_euclid(7);
    let hour = unix.rem_euclid(86_400) / 3600;
    weekday < 5 && matches!(hour, 1..=3 | 6..=9)
}

impl Prices {
    /// USD for one response's `usage`, at `unix` time.
    pub fn cost(&self, usage: &swiftide::chat_completion::Usage, unix: i64) -> f64 {
        let cached = usage
            .normalized()
            .details
            .and_then(|d| d.input.cached_tokens)
            .unwrap_or(0)
            .min(usage.prompt_tokens);
        let usd = (f64::from(cached) * self.input_cache_hit
            + f64::from(usage.prompt_tokens - cached) * self.input_cache_miss
            + f64::from(usage.completion_tokens) * self.output)
            / 1e6;
        if peak(unix) { 2.0 * usd } else { usd }
    }
}

impl Llm {
    /// From `DEEPSEEK_API_KEY` (required), `LLM_BASE_URL` and `LLM_MODEL`; `None` without
    /// a key.
    pub fn from_env() -> Result<Option<Self>> {
        let Some(key) = std::env::var("DEEPSEEK_API_KEY")
            .ok()
            .filter(|k| !k.is_empty())
        else {
            return Ok(None);
        };
        let base = std::env::var("LLM_BASE_URL").unwrap_or_else(|_| DEFAULT_BASE_URL.into());
        let model = std::env::var("LLM_MODEL").unwrap_or_else(|_| DEFAULT_MODEL.into());
        let client = OpenAI::builder()
            .api_base(&base)
            .api_key(key)
            .default_prompt_model(&model)
            .default_options(
                Options::builder()
                    .temperature(0.0)
                    // Room for the model's reasoning as well as the answer.
                    .max_completion_tokens(4000),
            )
            .build()
            .context("configuring the LLM client")?;
        let prices = prices(&model);
        Ok(Some(Self {
            client,
            model,
            prices,
        }))
    }

    /// Summarize and judge `doc`, with tools reading its `contract`. Also returns what it
    /// cost in USD (by [`Self::prices`], 0 without), failed or not.
    pub async fn judge(&self, doc: &DocText, contract: Arc<Contract>) -> (Result<Judgment>, f64) {
        let spent = Arc::new(Mutex::new(0.0));
        let result = self.judge_counting(doc, contract, spent.clone()).await;
        let usd = *spent.lock().expect("not poisoned");
        (result, usd)
    }

    async fn judge_counting(
        &self,
        doc: &DocText,
        contract: Arc<Contract>,
        spent: Arc<Mutex<f64>>,
    ) -> Result<Judgment> {
        let mut tools: Vec<Box<dyn swiftide::chat_completion::Tool>> = vec![
            ListPages(contract.clone()).boxed(),
            ReadPage(contract.clone()).boxed(),
            StopWithArgs::with_parameters_schema(schema_for!(Judgment)).boxed(),
        ];
        if !contract.files.is_empty() {
            tools.push(ListFiles(contract.clone()).boxed());
            tools.push(ReadFile(contract.clone()).boxed());
        }
        let prices = self.prices;
        let mut agent = Agent::builder()
            .llm(&self.client)
            .system_prompt(SYSTEM)
            .without_default_stop_tool()
            .after_completion(move |_, response| {
                if let (Some(p), Some(u)) = (prices, &response.usage) {
                    *spent.lock().expect("not poisoned") += p.cost(u, unix_now());
                }
                Box::pin(async { Ok(()) })
            })
            .tools(tools)
            .limit(MAX_STEPS)
            .build()
            .context("building the LLM agent")?;
        tokio::time::timeout(TIMEOUT, agent.query(prompt(doc, &contract)))
            .await
            .context("LLM request timed out")??;
        match agent.stop_reason() {
            Some(StopReason::RequestedByTool(_, Some(args))) => Ok(parse_answer(args)?.clean()),
            other => bail!("the LLM stopped without a judgment: {other:?}"),
        }
    }
}

/// The stop tool's arguments as a [`Judgment`]. Models sometimes wrap them in an
/// object named after the schema (`{"judgment": {...}}`, seen with deepseek-flash).
fn parse_answer(args: &serde_json::Value) -> Result<Judgment> {
    let direct = serde_json::from_value::<Judgment>(args.clone());
    match (direct, args.as_object()) {
        (Ok(j), _) => Ok(j),
        (Err(e), Some(o)) if o.len() == 1 && o.values().all(|v| v.is_object()) => {
            serde_json::from_value(o.values().next().expect("one value").clone())
                .map_err(|_| e)
                .context("the LLM's answer does not match the judgment")
        }
        (Err(e), _) => Err(e).context("the LLM's answer does not match the judgment"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrapped_answer_is_unwrapped() {
        let j = serde_json::to_value(judgment()).unwrap();
        assert!(parse_answer(&j).is_ok());
        assert!(parse_answer(&serde_json::json!({ "judgment": j })).is_ok());
        assert!(parse_answer(&serde_json::json!({ "judgment": 1 })).is_err());
        assert!(parse_answer(&serde_json::json!({ "a": {}, "b": {} })).is_err());
    }

    fn judgment() -> Judgment {
        Judgment {
            title: format!("  {}  ", "long title ".repeat(20)),
            description: "x".repeat(1300),
            tags: [
                "Freenet",
                "freenet",
                " ",
                "Number-Theory",
                "number theory",
                "Wikipedia mirror",
                "stub",
                "a tag much longer than thirty two chars",
            ]
            .into_iter()
            .map(String::from)
            .chain((0..20).map(|i| format!("t{i}")))
            .collect(),
            readable: true,
            substance: Substance::Rich,
            copy: false,
            template: false,
            spam: false,
            complete: true,
            coherence: Coherence::Good,
            hub: true,
            nsfw: false,
        }
    }

    #[test]
    fn scores_and_limits() {
        let j = judgment();
        assert_eq!(j.score(), 100);
        let junk = Judgment {
            readable: false,
            substance: Substance::None,
            copy: true,
            template: true,
            spam: true,
            complete: false,
            coherence: Coherence::Poor,
            hub: false,
            ..j.clone()
        };
        assert_eq!(junk.score(), 0);
        let c = j.clean();
        assert_eq!(c.title.chars().count(), 120);
        assert!(!c.title.starts_with(' '));
        assert_eq!(c.description.chars().count(), 300);
        assert_eq!(c.tags.len(), 10);
        // Lowercased, hyphens as spaces, form words and over-long tags dropped, deduped.
        assert_eq!(c.tags[..3], ["freenet", "number theory", "t0"]);
        let back = Judgment::parse(&serde_json::to_string(&c).unwrap()).unwrap();
        assert_eq!(back, c);
        assert!(Judgment::parse(r#"{"title":"x"}"#).is_none());
    }

    #[test]
    fn version_2_answers_still_parse_and_score_the_same() {
        let v2 = |original: bool| {
            format!(
                r#"{{"title":"T","description":"D","tags":["a"],"readable":true,
                "substance":"thin","original":{original},"spam":false,"complete":true,
                "coherence":"good","hub":false,"nsfw":false}}"#
            )
        };
        let orig = Judgment::parse(&v2(true)).unwrap();
        assert!(!orig.copy && !orig.template);
        // Version 2: 20 + 7 + 15 (original) + 15 + 10 + 10.
        assert_eq!(orig.score(), 77);
        let not = Judgment::parse(&v2(false)).unwrap();
        assert!(not.copy && not.template);
        assert_eq!(not.score(), 62);
    }

    #[test]
    fn docs_without_text_of_their_own_are_not_sent() {
        let doc = |title: &str, text: &str| DocText {
            kind: "page".into(),
            title: title.into(),
            link: "freenet:x/a.html".into(),
            text: text.into(),
        };
        let j = trivial(&doc("Bicantellated 8-simplex", "Bicantellated 8-simplex")).unwrap();
        assert_eq!(j.title, "Bicantellated 8-simplex");
        assert!(!j.readable && !j.complete && j.template && j.tags.is_empty());
        assert_eq!(j.score(), 20);
        assert!(trivial(&doc("Empty", "")).is_some());
        assert!(
            trivial(&doc(
                "T",
                "T A real sentence with more than forty letters in it."
            ))
            .is_none()
        );
    }

    #[test]
    fn cost_counts_cache_hits_and_peak_hours() {
        let p = prices("deepseek-flash").unwrap();
        let usage = |cached| swiftide::chat_completion::Usage {
            prompt_tokens: 1_000_000,
            completion_tokens: 1_000_000,
            total_tokens: 2_000_000,
            details: Some(swiftide::chat_completion::UsageDetails {
                prompt_tokens_details: Some(
                    serde_json::from_value(serde_json::json!({ "cached_tokens": cached })).unwrap(),
                ),
                ..Default::default()
            }),
        };
        // 2026-12-06 is a Sunday: off-peak all day.
        let sunday = 1_796_515_200 + 2 * 3600;
        assert!((p.cost(&usage(0), sunday) - 0.75).abs() < 1e-9);
        assert!((p.cost(&usage(1_000_000), sunday) - 0.603).abs() < 1e-9);
        // Monday 02:00 UTC is peak; 05:00 and 10:00 are not.
        let monday = 1_796_515_200 + 86_400;
        assert!(peak(monday + 2 * 3600) && !peak(monday + 5 * 3600) && !peak(monday + 10 * 3600));
        assert!((p.cost(&usage(0), monday + 2 * 3600) - 1.5).abs() < 1e-9);
        assert!(prices("gpt-x").is_none());
    }

    #[test]
    fn prompt_cuts_long_text() {
        let d = DocText {
            kind: "page".into(),
            title: "T".into(),
            link: "freenet:x/".into(),
            text: "é".repeat(MAX_TEXT_CHARS + 5),
        };
        let p = prompt(&d, &Contract::default());
        assert!(p.contains("Text (cut):"));
        assert_eq!(p.matches('é').count(), MAX_TEXT_CHARS);
    }

    /// Judges a doc with the configured endpoint (`.env`).
    #[tokio::test]
    #[ignore = "calls the LLM API"]
    async fn live_judgment() {
        let _ = dotenvy::dotenv();
        let llm = Llm::from_env().unwrap().expect("DEEPSEEK_API_KEY");
        let contract = Arc::new(Contract {
            pages: vec![
                (
                    "index.html".into(),
                    "Tulips".into(),
                    "Mein Garten im Herbst.".into(),
                ),
                (
                    "about.html".into(),
                    "Über mich".into(),
                    "Ich gärtnere seit 20 Jahren in Graz.".into(),
                ),
            ],
            files: vec![("index.html".into(), 60, b"<h1>Tulpen</h1>".to_vec())],
        });
        let (j, usd) = llm
            .judge(
                &DocText {
                    kind: "page".into(),
                    title: "Tulips".into(),
                    link: "freenet:x/index.html".into(),
                    text: "Mein Garten im Herbst: wie man Tulpenzwiebeln pflanzt, wie tief, \
                           und wann sie blühen."
                        .into(),
                },
                contract,
            )
            .await;
        let j = j.unwrap();
        println!("{j:#?} score {} cost ${usd:.6}", j.score());
        assert!(usd > 0.0 && usd < 0.01, "cost {usd}");
        assert!(j.readable && !j.spam);
    }
}
