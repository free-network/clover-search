//! Content reports (DESIGN §14), the parts that need no browser: the report a searcher
//! signs, the anonymous key, and Viso's sign-in (as freewiki's, DESIGN §3 there). The
//! UI only carries Viso's answer; the admin checks the delegation and the badge, so
//! `viso-core` (AGPL, another freenet-stdlib) stays out of the UI.

use clover_index::report::{Body, Kind, MAX_NOTE, Report, Reporter, Target, VisoCert};
use ed25519_dalek::{Signer, SigningKey};
use serde::{Deserialize, Serialize};
use serde_bytes::ByteBuf;

/// The Viso site's contract (Viso's docs; as freewiki).
pub const VISO_SITE: &str = "GzHy3jnEtj26EoGqMsBpoawcY378hK9kp91rTcNYiAac";
/// How far Viso's answer may be from our clock, in ms.
const MAX_SKEW_MS: u64 = 10 * 60 * 1000;

/// A sign-in under way, kept on the node across the trip through Viso.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Pending {
    pub challenge: String,
    #[serde(with = "hex32")]
    pub app_secret: [u8; 32],
    pub base: String,
    /// The link the report dialog had when the user left, to reopen it on return.
    #[serde(default)]
    pub link: String,
}

/// A Viso persona signed in to this UI: the app key Viso delegated to, and the proof.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Viso {
    #[serde(with = "hex32")]
    pub persona: [u8; 32],
    #[serde(with = "hex32")]
    pub app_secret: [u8; 32],
    pub cert: VisoCert,
}

impl Viso {
    /// The persona as people see it in Viso's links: the start of its key.
    pub fn short(&self) -> String {
        hex(&self.persona[..4])
    }
}

/// Viso's challenge for app key `app`: `wd1.<app key hex>.<nonce hex>`.
pub fn challenge(app: &SigningKey, nonce: &[u8; 16]) -> String {
    format!("wd1.{}.{}", hex(app.verifying_key().as_bytes()), hex(nonce))
}

/// Where "Sign in with Viso" goes: Viso's connect page on the node at `origin`, sent
/// back to `base` (this UI's URL) with the answer in the query.
pub fn sign_in_url(origin: &str, challenge: &str, base: &str) -> String {
    format!(
        "{origin}/v1/contract/web/{VISO_SITE}/?connect=v1&challenge={challenge}&return={}",
        url_encode(base)
    )
}

/// Viso's answer (`?viso=ok&pk&sig&challenge&ts`, read with `param`) to `pending`, at
/// `now_ms`: the persona, if it answers this sign-in and is fresh.
pub fn finish_sign_in(
    pending: &Pending,
    param: impl Fn(&str) -> Option<String>,
    now_ms: u64,
) -> Result<Viso, String> {
    let field = |k: &str| param(k).ok_or(format!("Viso's answer lacks {k}"));
    let challenge = field("challenge")?;
    if challenge != pending.challenge {
        return Err("Viso answered another sign-in".into());
    }
    let ts: u64 = field("ts")?
        .parse()
        .map_err(|_| "Viso's answer has a bad ts")?;
    if now_ms.abs_diff(ts) > MAX_SKEW_MS {
        return Err("Viso's answer is stale (is your clock right?)".into());
    }
    let persona = unhex(&field("pk")?)
        .and_then(|b| b.try_into().ok())
        .ok_or("Viso's answer has a bad persona key")?;
    Ok(Viso {
        persona,
        app_secret: pending.app_secret,
        cert: VisoCert {
            base: pending.base.clone(),
            challenge,
            ts,
            sig: field("sig")?,
        },
    })
}

/// Who signs a report.
pub enum ReportSigner<'a> {
    Viso(&'a Viso),
    /// The anonymous key's secret.
    Anonymous(&'a [u8; 32]),
}

/// What the reporter says about `link`, at `at` (Unix seconds).
pub fn body(kind: Kind, link: &str, note: &str, at: u64) -> Result<Body, String> {
    let target = Target::parse(link).ok_or(
        "That is not a Freenet link: give a freenet: link, a node link \
         (…/v1/contract/web/<id>/…) or a contract id.",
    )?;
    if note.chars().count() > MAX_NOTE {
        return Err(format!("The note is longer than {MAX_NOTE} characters."));
    }
    Ok(Body {
        kind,
        target,
        url: link.trim().to_owned(),
        note: note.trim().to_owned(),
        at,
    })
}

/// `body` signed by `signer`.
pub fn sign(body: Body, signer: ReportSigner) -> Report {
    let (key, reporter) = match signer {
        ReportSigner::Viso(v) => (
            SigningKey::from_bytes(&v.app_secret),
            Reporter::Viso {
                persona: ByteBuf::from(v.persona.to_vec()),
                cert: v.cert.clone(),
            },
        ),
        ReportSigner::Anonymous(secret) => {
            let key = SigningKey::from_bytes(secret);
            let reporter = Reporter::Anonymous {
                key: ByteBuf::from(key.verifying_key().to_bytes().to_vec()),
            };
            (key, reporter)
        }
    };
    let sig = key.sign(&Report::signed_message(&body, &reporter));
    Report {
        body,
        reporter,
        sig: ByteBuf::from(sig.to_bytes().to_vec()),
    }
}

/// A short fingerprint of the anonymous key (its public half), to tell keys apart.
pub fn fingerprint(secret: &[u8; 32]) -> String {
    hex(&SigningKey::from_bytes(secret).verifying_key().as_bytes()[..4])
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn unhex(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

/// As JavaScript's `encodeURIComponent`.
fn url_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'~'
            | b'*'
            | b'\''
            | b'('
            | b')' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Keys as hex in the settings' JSON.
mod hex32 {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(k: &[u8; 32], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&super::hex(k))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; 32], D::Error> {
        let s = String::deserialize(d)?;
        super::unhex(&s)
            .and_then(|b| b.try_into().ok())
            .ok_or_else(|| serde::de::Error::custom("not 32 bytes of hex"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signature, Verifier, VerifyingKey};

    const ID: &str = "GEt5QiY4GqeZXQeFjsH18R9vSnoU5efpqwHBf3HT2jZ5";

    fn check(r: &Report, key: &VerifyingKey) {
        let sig = Signature::from_slice(&r.sig).unwrap();
        key.verify(&Report::signed_message(&r.body, &r.reporter), &sig)
            .unwrap();
        assert_eq!(&Report::decode(&r.encode()).unwrap(), r);
    }

    #[test]
    fn anonymous_report_verifies() {
        let secret = [7; 32];
        let link = format!("http://127.0.0.1:7509/v1/contract/web/{ID}/a.html?x=1");
        let b = body(Kind::Csam, &link, " see ", 5).unwrap();
        assert_eq!(b.target.item.as_deref(), Some("a.html"));
        assert_eq!(b.note, "see");
        let r = sign(b, ReportSigner::Anonymous(&secret));
        let vk = SigningKey::from_bytes(&secret).verifying_key();
        let Reporter::Anonymous { key } = &r.reporter else {
            panic!("anonymous")
        };
        assert_eq!(key.as_slice(), vk.as_bytes());
        check(&r, &vk);
        assert_eq!(fingerprint(&secret).len(), 8);
    }

    #[test]
    fn viso_report_is_signed_by_the_app_key() {
        let app = SigningKey::from_bytes(&[3; 32]);
        let pending = Pending {
            challenge: challenge(&app, &[9; 16]),
            app_secret: app.to_bytes(),
            base: format!("http://127.0.0.1:7509/v1/contract/web/{ID}/"),
            link: String::new(),
        };
        let now = 1_800_000_000_000;
        let q = |k: &str| {
            Some(match k {
                "challenge" => pending.challenge.clone(),
                "ts" => (now - 1000).to_string(),
                "pk" => hex(&[4; 32]),
                "sig" => "s".into(),
                _ => return None,
            })
        };
        let viso = finish_sign_in(&pending, q, now).unwrap();
        assert_eq!(viso.persona, [4; 32]);
        assert_eq!(viso.cert.base, pending.base);
        let r = sign(
            body(Kind::Nsfw, &format!("freenet:{ID}"), "", 1).unwrap(),
            ReportSigner::Viso(&viso),
        );
        assert!(
            matches!(&r.reporter, Reporter::Viso { persona, .. } if persona.as_slice() == [4; 32])
        );
        check(&r, &app.verifying_key());

        // Stored as JSON and read back.
        let json = serde_json::to_string(&viso).unwrap();
        assert_eq!(serde_json::from_str::<Viso>(&json).unwrap(), viso);
        assert_eq!(
            serde_json::from_str::<Pending>(&serde_json::to_string(&pending).unwrap()).unwrap(),
            pending
        );
    }

    #[test]
    fn sign_in_answers_are_checked() {
        let app = SigningKey::from_bytes(&[3; 32]);
        let c = challenge(&app, &[0xab; 16]);
        assert!(c.starts_with(&format!("wd1.{}.", hex(app.verifying_key().as_bytes()))));
        assert!(c.ends_with(&"ab".repeat(16)));
        let pending = Pending {
            challenge: c.clone(),
            app_secret: [3; 32],
            base: "b".into(),
            link: String::new(),
        };
        let now = 1_000_000_000;
        let answer = |challenge: &str, ts: u64, pk: &str| {
            let (challenge, pk) = (challenge.to_owned(), pk.to_owned());
            finish_sign_in(
                &pending,
                move |k| match k {
                    "challenge" => Some(challenge.clone()),
                    "ts" => Some(ts.to_string()),
                    "pk" => Some(pk.clone()),
                    "sig" => Some("s".into()),
                    _ => None,
                },
                now,
            )
        };
        let pk = hex(&[1; 32]);
        assert!(answer(&c, now + MAX_SKEW_MS, &pk).is_ok());
        assert!(
            answer("wd1.other", now, &pk)
                .unwrap_err()
                .contains("another")
        );
        assert!(
            answer(&c, now - MAX_SKEW_MS - 1, &pk)
                .unwrap_err()
                .contains("stale")
        );
        assert!(answer(&c, now, "abc").unwrap_err().contains("persona"));
        assert!(finish_sign_in(&pending, |_| None, now).is_err());
    }

    #[test]
    fn links_and_notes() {
        assert!(body(Kind::Nsfw, "https://example.com/", "", 0).is_err());
        let long = "x".repeat(MAX_NOTE + 1);
        assert!(body(Kind::Nsfw, ID, &long, 0).unwrap_err().contains("note"));
        assert!(body(Kind::Nsfw, ID, &long[1..], 0).is_ok());
        assert_eq!(
            sign_in_url(
                "http://n:7509",
                "wd1.a.b",
                "http://n:7509/v1/contract/web/X/"
            ),
            format!(
                "http://n:7509/v1/contract/web/{VISO_SITE}/?connect=v1&challenge=wd1.a.b\
                 &return=http%3A%2F%2Fn%3A7509%2Fv1%2Fcontract%2Fweb%2FX%2F"
            )
        );
        assert_eq!(unhex("0aFf"), Some(vec![10, 255]));
        assert_eq!(unhex("0"), None);
        assert_eq!(unhex("zz"), None);
    }
}
