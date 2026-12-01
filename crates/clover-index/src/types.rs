//! `type:` search (DESIGN §5, §6): the doc types a query can filter by, the parsing
//! of `type:` / `-type:` tokens, the filter applied at rerank, and the synthetic
//! type terms that list all of a type's docs when a query has no words.
//!
//! A doc has two types: its kind ([`DocKind::name`]: `page`, `peep`, `profile`,
//! `room`, `app`) and its source app ([`crate::Manifest::apps`]: `website`,
//! `freebird`, `river`, `asocial`, `delta`, `freenames`, or an app-owned contract's
//! app as an [`app_slug`]). `type:x` keeps docs that have type `x` either way. A doc
//! its source flags as not safe for work also has type [`NSFW`], and a doc that is or
//! shows a media file has its [`Media`] type (`image`, `video`, `audio`, `pdf`).

use crate::format::{DocInputs, DocKind, Manifest, Media};

/// Start of every synthetic type term. U+0001 is not a word character, so the
/// tokenizer (UAX #29 words) never produces it from text, and no text term can
/// collide with a type term.
pub const TYPE_TERM_PREFIX: &str = "\u{1}type:";

/// The synthetic term listing the docs of type `ty`: `"\u{1}type:" + ty`. Its postings
/// (every tier) hold every doc of that type, with `tf` 0; its `df` counts them.
pub fn type_term(ty: &str) -> String {
    format!("{TYPE_TERM_PREFIX}{ty}")
}

/// The type of docs flagged not safe for work ([`DocInputs::nsfw`]).
pub const NSFW: &str = "nsfw";

/// The apps every index lists first in [`Manifest::apps`], in this order.
pub const BUILTIN_APPS: [&str; 9] = [
    "website",
    "freebird",
    "river",
    "asocial",
    "delta",
    "freenames",
    "radica",
    "calliope",
    "pixie",
];

/// The `type:` name of an app-owned contract's app label: ASCII letters and digits
/// lowercased, every run of other chars (spaces, punctuation, non-ASCII) one `-`,
/// none at either end. Empty if the label has no ASCII letter or digit.
pub fn app_slug(label: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for c in label.chars() {
        if c.is_ascii_alphanumeric() {
            if dash && !out.is_empty() {
                out.push('-');
            }
            dash = false;
            out.push(c.to_ascii_lowercase());
        } else {
            dash = true;
        }
    }
    out
}

/// Every type an index knows: the kinds, then its apps (without repeats).
pub fn known_types(manifest: &Manifest) -> Vec<String> {
    let mut out: Vec<String> = DocKind::ALL.iter().map(|k| k.name().to_owned()).collect();
    out.push(NSFW.to_owned());
    out.extend(Media::ALL.iter().map(|m| m.name().to_owned()));
    for a in &manifest.apps {
        if !out.contains(a) {
            out.push(a.clone());
        }
    }
    out
}

/// A query split into its words and its type filters.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedQuery {
    /// The query with every `type:` token replaced by a space, so the trailing-space
    /// rule of prefix search still sees whether the last word was finished.
    pub text: String,
    /// `type:x` values, lowercased, in order, without repeats.
    pub include: Vec<String>,
    /// `-type:x` values, likewise.
    pub exclude: Vec<String>,
}

/// One whitespace-separated token that is a type filter: `(negated, value)`. The key
/// `type:` is matched without regard to case; the value is lowercased.
fn type_token(token: &str) -> Option<(bool, String)> {
    let (negated, rest) = match token.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, token),
    };
    let key = rest.get(..5)?;
    key.eq_ignore_ascii_case("type:")
        .then(|| (negated, rest[5..].to_lowercase()))
}

/// The whitespace-separated tokens of `q` with their byte offsets.
fn tokens(q: &str) -> impl Iterator<Item = (usize, &str)> {
    // Each token is a subslice of `q`, so its offset is exact whatever the separators.
    q.split(char::is_whitespace)
        .filter(|t| !t.is_empty())
        .map(move |t| (t.as_ptr() as usize - q.as_ptr() as usize, t))
}

/// Split `q` into words and `type:` / `-type:` filters (tokens separated by
/// whitespace). A `type:` with no value (still being typed) is dropped without a
/// filter.
pub fn parse_query(q: &str) -> ParsedQuery {
    let mut out = ParsedQuery::default();
    let mut last = 0;
    for (start, t) in tokens(q) {
        let Some((negated, value)) = type_token(t) else {
            continue;
        };
        out.text.push_str(&q[last..start]);
        out.text.push(' ');
        last = start + t.len();
        if value.is_empty() {
            continue;
        }
        let list = if negated {
            &mut out.exclude
        } else {
            &mut out.include
        };
        if !list.contains(&value) {
            list.push(value);
        }
    }
    out.text.push_str(&q[last..]);
    out
}

impl ParsedQuery {
    pub fn has_types(&self) -> bool {
        !self.include.is_empty() || !self.exclude.is_empty()
    }

    pub fn filter(&self) -> TypeFilter {
        TypeFilter {
            include: self.include.clone(),
            exclude: self.exclude.clone(),
        }
    }

    /// The filter values `manifest` doesn't know (see [`known_types`]), in order.
    pub fn unknown_types(&self, manifest: &Manifest) -> Vec<String> {
        let known = known_types(manifest);
        self.include
            .iter()
            .chain(&self.exclude)
            .filter(|t| !known.contains(t))
            .cloned()
            .collect()
    }
}

/// The `type:` filters of a query, applied to each candidate's inline inputs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TypeFilter {
    /// The doc must have one of these types (any doc if empty).
    pub include: Vec<String>,
    /// The doc must have none of these types.
    pub exclude: Vec<String>,
}

impl TypeFilter {
    pub fn is_empty(&self) -> bool {
        self.include.is_empty() && self.exclude.is_empty()
    }

    /// The type terms of the included types (for a query without words).
    pub fn type_terms(&self) -> Vec<String> {
        self.include.iter().map(|t| type_term(t)).collect()
    }

    /// Does a doc with these inputs pass? Its types are its kind, its app (an app
    /// index outside the table counts as no app) and [`NSFW`] if flagged. A type the index doesn't know matches
    /// no doc, so `type:unknown` alone keeps nothing.
    pub fn matches(&self, manifest: &Manifest, f: &DocInputs) -> bool {
        let app = f
            .app
            .and_then(|i| manifest.apps.get(usize::from(i)))
            .map(String::as_str);
        let has = |t: &String| {
            t == f.kind.name()
                || Some(t.as_str()) == app
                || (f.nsfw && t == NSFW)
                || f.media.is_some_and(|m| t == m.name())
        };
        (self.include.is_empty() || self.include.iter().any(has)) && !self.exclude.iter().any(has)
    }
}

/// For autocomplete: when the query's last token is an unfinished type filter (no
/// whitespace after it), `(negated, the value typed so far, lowercased)`.
pub fn type_prefix(q: &str) -> Option<(bool, String)> {
    if q.ends_with(char::is_whitespace) {
        return None;
    }
    let (_, last) = tokens(q).last()?;
    type_token(last)
}

/// `q` with its last token (an unfinished type filter, see [`type_prefix`]) replaced by
/// the complete filter for `ty`, and a space.
pub fn complete_type(q: &str, ty: &str) -> String {
    let (start, t) = tokens(q).last().unwrap_or((q.len(), ""));
    let dash = if t.starts_with('-') { "-" } else { "" };
    format!("{}{dash}type:{ty} ", &q[..start])
}

/// `q` without the filter tokens for `ty` (`-type:` ones if `negated`), for removing a
/// filter chip. Whitespace runs left behind collapse to one space; a trailing space is
/// kept so the last word stays finished.
pub fn remove_type(q: &str, ty: &str, negated: bool) -> String {
    let kept: Vec<&str> = tokens(q)
        .map(|(_, t)| t)
        .filter(|t| type_token(t).is_none_or(|(n, v)| n != negated || v != ty))
        .collect();
    let mut out = kept.join(" ");
    if !out.is_empty() && (q.ends_with(char::is_whitespace) || kept.len() < tokens(q).count()) {
        out.push(' ');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tokenize;

    fn manifest(apps: &[&str]) -> Manifest {
        let mut m = crate::format::tests::manifest();
        m.apps = apps.iter().map(|a| a.to_string()).collect();
        m
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn parses_type_tokens() {
        let p = parse_query("type:peep freenet");
        assert_eq!(p.include, s(&["peep"]));
        assert!(p.exclude.is_empty());
        assert_eq!(tokenize(&p.text), ["freenet"]);

        let p = parse_query("freenet -type:website TYPE:Asocial type:peep type:asocial search");
        assert_eq!(p.include, s(&["asocial", "peep"]));
        assert_eq!(p.exclude, s(&["website"]));
        assert_eq!(tokenize(&p.text), ["freenet", "search"]);

        // Only whole tokens: "mytype:x" and "type" are words.
        let p = parse_query("mytype:x type");
        assert!(!p.has_types());
        assert_eq!(p.text, "mytype:x type");

        // A bare "type:" (still being typed) is dropped.
        let p = parse_query("freenet type:");
        assert!(!p.has_types());
        assert_eq!(crate::query_prefix(&p.text), None);
        assert!(parse_query("").text.is_empty());
    }

    /// The prefix rule sees whether the last *word* was finished.
    #[test]
    fn keeps_the_trailing_space_rule() {
        let pre = |q: &str| crate::query_prefix(&parse_query(q).text);
        assert_eq!(pre("freenet type:peep"), None);
        assert_eq!(pre("type:peep freen").as_deref(), Some("freen"));
        assert_eq!(pre("type:peep\tfreen").as_deref(), Some("freen"));
        assert_eq!(pre("type:peep"), None);
        assert_eq!(pre("größ -type:river ").as_deref(), None);
        assert_eq!(pre("größe  -type:river\u{3000}grö").as_deref(), Some("grö"));
    }

    #[test]
    fn unknown_types_are_listed() {
        let m = manifest(&["website", "freefold"]);
        assert_eq!(
            known_types(&m),
            s(&[
                "page", "peep", "profile", "room", "app", "nsfw", "image", "video", "audio", "pdf",
                "website", "freefold"
            ])
        );
        let p = parse_query("type:peep type:nope -type:freefold -type:zip x");
        assert_eq!(p.unknown_types(&m), s(&["nope", "zip"]));
        assert!(parse_query("type:page").unknown_types(&m).is_empty());
    }

    #[test]
    fn filters_by_kind_or_app() {
        let m = manifest(&["website", "asocial", "freefold"]);
        let f = |kind, app| DocInputs {
            pagerank: 0,
            kind,
            ts: None,
            dl: 1,
            app,
            nsfw: false,
            media: None,
        };
        let peep_asocial = f(DocKind::Peep, Some(1));
        let page_web = f(DocKind::Page, Some(0));
        let app_none = f(DocKind::App, None);
        let app_bad = f(DocKind::App, Some(9));
        let filt = |q: &str| parse_query(q).filter();

        assert!(filt("x").is_empty());
        assert!(filt("x").matches(&m, &peep_asocial));
        assert!(filt("type:peep").matches(&m, &peep_asocial));
        assert!(filt("type:asocial").matches(&m, &peep_asocial));
        assert!(!filt("type:peep").matches(&m, &page_web));
        // Several includes are OR-ed; an exclude wins.
        assert!(filt("type:peep type:website").matches(&m, &page_web));
        assert!(!filt("type:asocial -type:peep").matches(&m, &peep_asocial));
        assert!(filt("-type:peep").matches(&m, &page_web));
        // A type the index doesn't know matches nothing; an excluded unknown, everything.
        assert!(!filt("type:nope").matches(&m, &page_web));
        assert!(filt("-type:nope").matches(&m, &page_web));
        // No app, or an app index outside the table: only the kind counts.
        assert!(filt("type:app").matches(&m, &app_none));
        assert!(!filt("type:freefold").matches(&m, &app_bad));
        // NSFW is a type of flagged docs only.
        let nsfw_peep = DocInputs {
            nsfw: true,
            ..peep_asocial
        };
        assert!(filt("type:nsfw").matches(&m, &nsfw_peep));
        assert!(!filt("type:nsfw").matches(&m, &peep_asocial));
        assert!(!filt("-type:nsfw").matches(&m, &nsfw_peep));
        assert!(filt("-type:nsfw").matches(&m, &peep_asocial));
        let image = DocInputs {
            media: Some(Media::Image),
            ..page_web
        };
        assert!(filt("type:image").matches(&m, &image));
        assert!(!filt("type:image").matches(&m, &page_web));
        assert!(!filt("type:video").matches(&m, &image));
    }

    #[test]
    fn type_terms_never_come_from_text() {
        assert_eq!(type_term("peep"), "\u{1}type:peep");
        for text in [
            "\u{1}type:peep",
            "a\u{1}type:peep b",
            "type:peep",
            "\u{1}\u{1}type",
        ] {
            assert!(
                tokenize(text).iter().all(|t| !t.starts_with('\u{1}')),
                "{text:?} → {:?}",
                tokenize(text)
            );
        }
    }

    #[test]
    fn slugs() {
        assert_eq!(app_slug("Freefold"), "freefold");
        assert_eq!(app_slug("My Cool  App!"), "my-cool-app");
        assert_eq!(app_slug("alice/search"), "alice-search");
        assert_eq!(app_slug("  Größe 2 "), "gr-e-2");
        assert_eq!(app_slug("自由"), "");
    }

    #[test]
    fn autocomplete_helpers() {
        assert_eq!(type_prefix("freenet type:pe"), Some((false, "pe".into())));
        assert_eq!(type_prefix("-Type:"), Some((true, String::new())));
        assert_eq!(type_prefix("type:peep "), None);
        assert_eq!(type_prefix("freenet"), None);
        assert_eq!(type_prefix(""), None);
        assert_eq!(
            complete_type("freenet type:pe", "peep"),
            "freenet type:peep "
        );
        assert_eq!(
            complete_type("x -type:free-f", "free-fold"),
            "x -type:free-fold "
        );
        assert_eq!(complete_type("type:", "room"), "type:room ");
    }

    #[test]
    fn removes_a_filter() {
        assert_eq!(remove_type("type:peep freenet", "peep", false), "freenet ");
        assert_eq!(
            remove_type("freenet -type:peep type:peep", "peep", true),
            "freenet type:peep "
        );
        assert_eq!(remove_type("type:peep", "peep", false), "");
        assert_eq!(remove_type("a type:x b", "y", false), "a type:x b");
    }
}
