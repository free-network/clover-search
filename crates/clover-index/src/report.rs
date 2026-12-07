//! Content reports (DESIGN §14): what the UI seals into the reports inbox and the
//! admin opens. CBOR; the reporter's key signs [`SIGNING_DOMAIN`] and the CBOR of the
//! body and the reporter.

use serde::{Deserialize, Serialize};
use serde_bytes::ByteBuf;

pub const SIGNING_DOMAIN: &[u8] = b"clover-search/report-v1";
/// Longest note a reporter may add, in characters.
pub const MAX_NOTE: usize = 2000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// Should be flagged NSFW.
    Nsfw,
    /// Child sexual abuse material.
    Csam,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Nsfw => "nsfw",
            Kind::Csam => "csam",
        }
    }
}

/// What is reported: a whole contract, or one doc of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    pub contract: String,
    /// The doc's item key; `None` for the whole contract.
    pub item: Option<String>,
}

impl Target {
    /// The target of a link: `freenet:<id>[/item]`, `…/v1/contract/web/<id>/[item]`
    /// (any host), or a bare `<id>[/item]`. Query and fragment are dropped.
    pub fn parse(link: &str) -> Option<Self> {
        let link = link.trim();
        let rest = if let Some(r) = link.strip_prefix("freenet:") {
            r.trim_start_matches('/')
        } else if let Some(i) = link
            .find("/v1/contract/web/")
            .or_else(|| link.find("/v2/contract/web/"))
        {
            &link[i + "/v1/contract/web/".len()..]
        } else {
            link
        };
        let rest = rest.split(['?', '#']).next().unwrap_or_default();
        let (contract, item) = rest.split_once('/').unwrap_or((rest, ""));
        let id_like = (32..=44).contains(&contract.len())
            && contract
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() && !b"0OIl".contains(&b));
        id_like.then(|| Target {
            contract: contract.to_owned(),
            item: (!item.is_empty()).then(|| item.to_owned()),
        })
    }
}

/// What the reporter says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Body {
    pub kind: Kind,
    pub target: Target,
    /// The link as the reporter gave it.
    pub url: String,
    pub note: String,
    /// Unix seconds, by the reporter's clock.
    pub at: u64,
}

/// A Viso `wd1.` app-key delegation, as Viso's sign-in callback returns it
/// (`viso_auth::Cert`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisoCert {
    pub base: String,
    pub challenge: String,
    pub ts: u64,
    pub sig: String,
}

/// Who reports. The signing key is the Viso app key the certificate names, or the
/// anonymous key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reporter {
    /// A Viso persona; its badge is read from its Viso identity contract.
    Viso { persona: ByteBuf, cert: VisoCert },
    /// A key the UI made; unverified.
    Anonymous { key: ByteBuf },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub body: Body,
    pub reporter: Reporter,
    /// Ed25519 over [`Report::signed_message`].
    pub sig: ByteBuf,
}

impl Report {
    /// What the reporter's key signs.
    pub fn signed_message(body: &Body, reporter: &Reporter) -> Vec<u8> {
        let mut m = SIGNING_DOMAIN.to_vec();
        ciborium::into_writer(&(body, reporter), &mut m).expect("CBOR into a Vec");
        m
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        ciborium::into_writer(self, &mut out).expect("CBOR into a Vec");
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        ciborium::from_reader(bytes).map_err(|e| format!("not a report: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "GEt5QiY4GqeZXQeFjsH18R9vSnoU5efpqwHBf3HT2jZ5";

    #[test]
    fn targets_from_links() {
        let t = |s: &str| Target::parse(s);
        let whole = Some(Target {
            contract: ID.into(),
            item: None,
        });
        assert_eq!(t(&format!("freenet:{ID}")), whole);
        assert_eq!(t(&format!("freenet:{ID}/")), whole);
        assert_eq!(t(ID), whole);
        let page = Some(Target {
            contract: ID.into(),
            item: Some("a/b.html".into()),
        });
        assert_eq!(t(&format!("freenet:{ID}/a/b.html#x")), page);
        assert_eq!(
            t(&format!(
                "http://127.0.0.1:7509/v1/contract/web/{ID}/a/b.html?__sandbox=1"
            )),
            page
        );
        assert_eq!(t("https://example.com/x"), None);
        assert_eq!(t("freenet:notanid/x"), None);
    }

    #[test]
    fn round_trip_and_message() {
        let body = Body {
            kind: Kind::Nsfw,
            target: Target {
                contract: ID.into(),
                item: None,
            },
            url: format!("freenet:{ID}"),
            note: "n".into(),
            at: 1,
        };
        let reporter = Reporter::Anonymous {
            key: ByteBuf::from(vec![1; 32]),
        };
        let r = Report {
            body: body.clone(),
            reporter: reporter.clone(),
            sig: ByteBuf::from(vec![2; 64]),
        };
        assert_eq!(Report::decode(&r.encode()).unwrap(), r);
        let m = Report::signed_message(&body, &reporter);
        assert!(m.starts_with(SIGNING_DOMAIN));
        let other = Body {
            kind: Kind::Csam,
            ..body
        };
        assert_ne!(Report::signed_message(&other, &reporter), m);
        assert!(Report::decode(b"junk").is_err());
    }
}
