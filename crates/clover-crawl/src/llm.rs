//! LLM summaries and relevancy (DESIGN §3 "LLM judgments"): every indexed doc is sent once
//! (per content hash and [`LLM_VERSION`]) to an OpenAI-compatible endpoint (DeepSeek by
//! default) as a swiftide agent. Its tools read the doc's own contract only ([`Contract`]:
//! its other docs, a web container's files), so a judgment depends on nothing else; it
//! answers through a stop tool whose arguments are a [`Judgment`]. The crawl keeps that raw
//! answer (JSON) in the crawl database; processing merges it with the doc, and the build
//! turns it into points ([`Judgment::score`]), so weights change without new calls.

use std::sync::Arc;
use std::time::Duration;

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

/// Bump when the prompt or [`Judgment`] changes: docs judged by an older version keep
/// their judgment and are re-judged gradually, after every unjudged doc.
pub const LLM_VERSION: u32 = 2;

pub const DEFAULT_BASE_URL: &str = "https://api.deepseek.com";
pub const DEFAULT_MODEL: &str = "deepseek-flash";
/// Characters of a doc's text sent to the model.
const MAX_TEXT_CHARS: usize = 6000;
const MAX_TITLE_CHARS: usize = 120;
const MAX_DESCRIPTION_CHARS: usize = 1200;
const MAX_TAGS: usize = 10;
const MAX_TAG_CHARS: usize = 20;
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

/// The model's answer for one doc, as stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Judgment {
    /// A short English title for the document, at most 120 characters.
    pub title: String,
    /// What the document is and what it contains, in English plain text, at most 1200
    /// characters.
    pub description: String,
    /// Up to 10 lowercase English topic tags, each at most 20 characters.
    pub tags: Vec<String>,
    /// True when it holds content a human can actually read: not code dumps, keys,
    /// hashes, encoded or binary data, or bare lists of identifiers.
    pub readable: bool,
    /// How much real information it holds.
    pub substance: Substance,
    /// True when it is its own content: not boilerplate, a default or template page, a
    /// copy or mirror of something else, or a test page.
    pub original: bool,
    /// True when it is spam, a scam, SEO filler or machine-generated junk.
    pub spam: bool,
    /// True when it is a finished document: not a stub, placeholder, error page,
    /// "coming soon" page or empty listing.
    pub complete: bool,
    /// How well-formed its writing is, in its own language.
    pub coherence: Coherence,
    /// True when it is a useful directory or index pointing to other content.
    pub hub: bool,
    /// True when it is not safe for work: sexual, pornographic or gory content.
    pub nsfw: bool,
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
            + pts(self.original, 15)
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
            let t = cut(&t.to_lowercase(), MAX_TAG_CHARS);
            if !t.is_empty() && !tags.contains(&t) && tags.len() < MAX_TAGS {
                tags.push(t);
            }
        }
        self.tags = tags;
        self
    }

    /// A stored answer; `None` (logged) for one that no longer parses.
    pub fn parse(json: &str) -> Option<Self> {
        serde_json::from_str(json)
            .inspect_err(|e| tracing::warn!("stored LLM judgment does not parse: {e}"))
            .ok()
    }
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
with your judgment as its arguments.";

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
        let lines = self.0.files.iter().map(|(p, n, _)| format!("{p} ({n} bytes)"));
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
        Ok(Some(Self { client, model }))
    }

    /// Summarize and judge `doc`, with tools reading its `contract`.
    pub async fn judge(&self, doc: &DocText, contract: Arc<Contract>) -> Result<Judgment> {
        let mut tools: Vec<Box<dyn swiftide::chat_completion::Tool>> = vec![
            ListPages(contract.clone()).boxed(),
            ReadPage(contract.clone()).boxed(),
            StopWithArgs::with_parameters_schema(schema_for!(Judgment)).boxed(),
        ];
        if !contract.files.is_empty() {
            tools.push(ListFiles(contract.clone()).boxed());
            tools.push(ReadFile(contract.clone()).boxed());
        }
        let mut agent = Agent::builder()
            .llm(&self.client)
            .system_prompt(SYSTEM)
            .without_default_stop_tool()
            .tools(tools)
            .limit(MAX_STEPS)
            .build()
            .context("building the LLM agent")?;
        tokio::time::timeout(TIMEOUT, agent.query(prompt(doc, &contract)))
            .await
            .context("LLM request timed out")??;
        match agent.stop_reason() {
            Some(StopReason::RequestedByTool(_, Some(args))) => {
                Ok(parse_answer(args)?.clean())
            }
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
            tags: ["Freenet", "freenet", " ", "a-tag-much-longer-than-twenty"]
                .into_iter()
                .map(String::from)
                .chain((0..20).map(|i| format!("t{i}")))
                .collect(),
            readable: true,
            substance: Substance::Rich,
            original: true,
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
            original: false,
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
        assert_eq!(c.description.chars().count(), 1200);
        assert_eq!(c.tags.len(), 10);
        assert_eq!(c.tags[..2], ["freenet", "a-tag-much-longer-th"]);
        let back = Judgment::parse(&serde_json::to_string(&c).unwrap()).unwrap();
        assert_eq!(back, c);
        assert!(Judgment::parse(r#"{"title":"x"}"#).is_none());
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
                ("index.html".into(), "Tulips".into(), "Mein Garten im Herbst.".into()),
                (
                    "about.html".into(),
                    "Über mich".into(),
                    "Ich gärtnere seit 20 Jahren in Graz.".into(),
                ),
            ],
            files: vec![("index.html".into(), 60, b"<h1>Tulpen</h1>".to_vec())],
        });
        let j = llm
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
            .await
            .unwrap();
        println!("{j:#?} score {}", j.score());
        assert!(j.readable && !j.spam);
    }
}
