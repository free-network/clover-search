//! Receiving content reports (DESIGN.md §14): each report opened from the inbox is
//! checked (its signature, a Viso reporter's delegation and personhood badge, the
//! reporter's daily cap) and stored as a `reports` row. Nothing is dropped: a report
//! that fails a check is stored as rejected, with the reason.

use std::future::Future;
use std::sync::Mutex;

use anyhow::Result;
use clover_index::report::{MAX_NOTE, Report, Reporter, Target};
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use freenet_stdlib::prelude::{ContractKey, Parameters};
use viso_auth::{Badge, Cert, Credential};

use crate::store::{ReportRow, Store};

/// The reports inbox: sealed-inbox namespace and name.
pub const NAMESPACE: &str = "clover-search";
pub const INBOX: &str = "reports";
/// Code hash of Viso's identity contract (as freewiki uses it).
pub const VISO_IDENTITY_CODE_HASH: &str = "3DWnYfkZE9BZrAjNNpSWcYKk5wJ3bhSHWfrjksfEztkg";
/// Reports per reporter and day: Viso personas with a badge, everyone else.
const PER_DAY_VERIFIED: u32 = 20;
const PER_DAY_UNVERIFIED: u32 = 5;
/// `settings` key of the LLM moderation toggle (`on` / `off`).
pub const LLM_MODERATION: &str = "llm_moderation";

/// The key of `persona`'s Viso identity contract, which holds its badges.
pub fn viso_contract_key(persona: &[u8; 32]) -> Result<ContractKey> {
    let pubkey = VerifyingKey::from_bytes(persona)?;
    let params = viso_core::to_cbor(&viso_core::state::IdentityParamsV1 { version: 1, pubkey })
        .map_err(anyhow::Error::msg)?;
    Ok(ContractKey::from_params(
        VISO_IDENTITY_CODE_HASH,
        Parameters::from(params),
    )?)
}

/// The personhood badges in `persona`'s Viso identity state that its key signed.
pub fn badges(persona: &[u8; 32], state: &[u8]) -> Vec<Badge> {
    use viso_core::state::{IdentityStateV1, check_slot};
    let (Ok(state), Ok(pk)) = (
        viso_core::from_cbor::<IdentityStateV1>(state),
        VerifyingKey::from_bytes(persona),
    ) else {
        return Vec::new();
    };
    if state.destroyed.is_some() {
        return Vec::new();
    }
    let slot = |name: &str| {
        state
            .slots
            .get(name)
            .filter(|s| check_slot(s, name, &pk).is_ok() && !s.bytes.is_empty())
            .map(|s| s.bytes.clone())
    };
    [
        slot("poh:github").map(Badge::Poh),
        slot("poh:google").map(Badge::Poh),
        slot("ghostkey").map(Badge::Ghostkey),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// Check report `id` as opened from the inbox (`opened`: its plaintext, or why it did
/// not open) and store it. `app_path` is the clover UI's (`/v1/contract/web/<id>/`),
/// which Viso delegations name; `persona_state` fetches a persona's Viso identity
/// state. Returns the stored row (`None` if `id` was stored before).
pub async fn receive<F, Fut>(
    store: &Mutex<Store>,
    id: &str,
    opened: Result<Vec<u8>, String>,
    now: i64,
    app_path: &str,
    persona_state: F,
) -> Result<Option<ReportRow>>
where
    F: FnOnce([u8; 32]) -> Fut,
    Fut: Future<Output = Result<Vec<u8>>>,
{
    let row = check(store, id, opened, now, app_path, persona_state).await?;
    let new = store.lock().expect("not poisoned").insert_report(&row)?;
    Ok(new.then_some(row))
}

async fn check<F, Fut>(
    store: &Mutex<Store>,
    id: &str,
    opened: Result<Vec<u8>, String>,
    now: i64,
    app_path: &str,
    persona_state: F,
) -> Result<ReportRow>
where
    F: FnOnce([u8; 32]) -> Fut,
    Fut: Future<Output = Result<Vec<u8>>>,
{
    let mut row = ReportRow {
        id: id.into(),
        received_at: now,
        status: "pending".into(),
        ..Default::default()
    };
    let refuse = |mut row: ReportRow, reason: String| {
        row.status = "rejected".into();
        row.decided_at = Some(now);
        row.decided_by = Some("check".into());
        row.reason = Some(reason);
        row
    };
    let report = match opened.and_then(|b| Report::decode(&b)) {
        Ok(r) => r,
        Err(e) => return Ok(refuse(row, e)),
    };
    let body = &report.body;
    row.kind = Some(body.kind.name().into());
    row.target_contract = Some(body.target.contract.clone());
    row.target_item = body.target.item.clone();
    row.url = Some(body.url.clone());
    row.note = body.note.chars().take(MAX_NOTE).collect();

    let target_ok = Target::parse(&body.target.contract)
        .is_some_and(|t| t.contract == body.target.contract && t.item.is_none());
    if !target_ok {
        return Ok(refuse(row, "the target is not a contract id".into()));
    }
    let Ok(sig) = Signature::from_slice(&report.sig) else {
        return Ok(refuse(row, "malformed signature".into()));
    };
    let message = Report::signed_message(body, &report.reporter);
    let key = |b: &[u8]| -> Option<[u8; 32]> { b.try_into().ok() };

    match &report.reporter {
        Reporter::Anonymous { key: k } => {
            let Some(k) = key(k) else {
                return Ok(refuse(row, "malformed reporter key".into()));
            };
            row.reporter = Some(format!("anon:{}", bs58::encode(k).into_string()));
            let signed =
                VerifyingKey::from_bytes(&k).is_ok_and(|vk| vk.verify(&message, &sig).is_ok());
            if !signed {
                return Ok(refuse(row, "bad signature".into()));
            }
        }
        Reporter::Viso { persona, cert } => {
            let Some(persona) = key(persona) else {
                return Ok(refuse(row, "malformed persona key".into()));
            };
            row.reporter = Some(format!("viso:{}", bs58::encode(persona).into_string()));
            let cert = Cert {
                base: cert.base.clone(),
                challenge: cert.challenge.clone(),
                ts: cert.ts,
                sig: cert.sig.clone(),
            };
            let app_key = match viso_auth::owner_app_key(&persona, app_path, &cert) {
                Ok(k) => k,
                Err(e) => return Ok(refuse(row, format!("Viso delegation: {e}"))),
            };
            if app_key.verify(&message, &sig).is_err() {
                return Ok(refuse(row, "bad signature".into()));
            }
            // Signed by the persona's app key; verified once a badge checks out.
            match persona_state(persona).await {
                Ok(state) => {
                    row.verified = badges(&persona, &state).into_iter().any(|badge| {
                        Credential {
                            persona,
                            cert: cert.clone(),
                            badge,
                        }
                        .check(app_path)
                        .is_ok()
                    });
                    if !row.verified {
                        row.reason =
                            Some("signed by a Viso persona without a personhood badge".into());
                    }
                }
                Err(e) => row.reason = Some(format!("Viso identity not read: {e:#}")),
            }
        }
    }
    let cap = if row.verified {
        PER_DAY_VERIFIED
    } else {
        PER_DAY_UNVERIFIED
    };
    let reporter = row.reporter.clone().unwrap_or_default();
    let filed = store
        .lock()
        .expect("not poisoned")
        .reports_by(&reporter, now - 86_400)?;
    if filed >= cap {
        return Ok(refuse(
            row,
            format!("over the reporter's cap of {cap} a day"),
        ));
    }
    Ok(row)
}

/// The inbox owner's keys, from a `clover-search keygen` secret.
pub fn owner_key(seed: &[u8; 32]) -> sealed_inbox::owner::OwnerKey {
    sealed_inbox::owner::OwnerKey::from_seed(NAMESPACE, seed)
}

/// One round of the admin's poll: open, check and store every report in the inbox
/// (`inbox`: a connection to our node), ask the LLM when moderation is on, then ack
/// them all so they leave the inbox. `node` reads reporters' Viso identities. Returns
/// the reports stored.
pub async fn poll(
    inbox: &mut sealed_inbox::node::Node,
    key: &sealed_inbox::owner::OwnerKey,
    store: &Mutex<Store>,
    node: &crate::node::Node,
    app_path: &str,
    llm: Option<&crate::llm::Llm>,
) -> Result<usize> {
    let reports = inbox.fetch(key, INBOX).await.map_err(anyhow::Error::msg)?;
    let mut handled = Vec::with_capacity(reports.len());
    let mut stored = 0;
    for (id, opened) in reports {
        let hex: String = id.iter().map(|b| format!("{b:02x}")).collect();
        let persona_state = |persona: [u8; 32]| async move {
            let key = viso_contract_key(&persona)?;
            let got = node.get(&key.id().to_string(), false).await?;
            got.map(|f| f.state)
                .ok_or_else(|| anyhow::anyhow!("no Viso identity contract for this persona"))
        };
        let now = crate::crawl::unix_now();
        if let Some(row) = receive(store, &hex, opened, now, app_path, persona_state).await? {
            tracing::info!(id = %hex, kind = ?row.kind, status = %row.status, verified = row.verified, "report received");
            stored += 1;
            let moderate = row.status == "pending"
                && moderation::enabled(&store.lock().expect("not poisoned"))?;
            if let (true, Some(llm)) = (moderate, llm) {
                let answer = match moderation::moderate(llm, &row).await {
                    Ok(v) => serde_json::to_string(&v)?,
                    Err(e) => serde_json::json!({ "error": format!("{e:#}") }).to_string(),
                };
                store
                    .lock()
                    .expect("not poisoned")
                    .set_report_llm(&row.id, &answer)?;
            }
        }
        handled.push(id);
    }
    if !handled.is_empty() {
        inbox
            .ack(key, INBOX, handled)
            .await
            .map_err(anyhow::Error::msg)?;
    }
    Ok(stored)
}

/// LLM moderation of reports (DESIGN.md §14), off by default.
pub mod moderation {
    use super::*;

    pub fn enabled(store: &Store) -> Result<bool> {
        Ok(store.setting(LLM_MODERATION)?.as_deref() == Some("on"))
    }

    pub fn set_enabled(store: &Store, on: bool) -> Result<()> {
        store.set_setting(LLM_MODERATION, if on { "on" } else { "off" })
    }

    /// The model's view of a report: accept, reject, or leave it to the admin.
    #[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
    pub enum Verdict {
        Accept { reason: String },
        Reject { reason: String },
        Undecided { reason: String },
    }

    /// Judge `row` with the LLM. Not built yet: always an error, so every report waits
    /// for the admin. CSAM reports must never send the reported media to the model.
    pub async fn moderate(_llm: &crate::llm::Llm, _row: &ReportRow) -> Result<Verdict> {
        anyhow::bail!("LLM moderation of reports is not implemented yet")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clover_index::report::{Body, Kind};
    use ed25519_dalek::{Signer, SigningKey};
    use serde_bytes::ByteBuf;

    const ID: &str = "GEt5QiY4GqeZXQeFjsH18R9vSnoU5efpqwHBf3HT2jZ5";

    fn body(kind: Kind) -> Body {
        Body {
            kind,
            target: Target {
                contract: ID.into(),
                item: Some("a.html".into()),
            },
            url: format!("freenet:{ID}/a.html"),
            note: "adult images".into(),
            at: 1,
        }
    }

    fn anonymous(sk: &SigningKey, body: Body) -> Vec<u8> {
        let reporter = Reporter::Anonymous {
            key: ByteBuf::from(sk.verifying_key().to_bytes().to_vec()),
        };
        let sig = sk.sign(&Report::signed_message(&body, &reporter));
        Report {
            body,
            reporter,
            sig: ByteBuf::from(sig.to_bytes().to_vec()),
        }
        .encode()
    }

    async fn no_viso(_: [u8; 32]) -> Result<Vec<u8>> {
        anyhow::bail!("no node")
    }

    #[tokio::test]
    async fn anonymous_reports_are_checked_and_capped() {
        let store = Mutex::new(Store::open_in_memory().unwrap());
        let sk = SigningKey::from_bytes(&[3; 32]);
        let r = receive(
            &store,
            "r0",
            Ok(anonymous(&sk, body(Kind::Nsfw))),
            100,
            "/",
            no_viso,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(r.status, "pending");
        assert!(!r.verified && r.reporter.unwrap().starts_with("anon:"));
        assert_eq!(r.target_item.as_deref(), Some("a.html"));
        // Stored once.
        assert!(
            receive(
                &store,
                "r0",
                Ok(anonymous(&sk, body(Kind::Nsfw))),
                100,
                "/",
                no_viso
            )
            .await
            .unwrap()
            .is_none()
        );

        // A tampered report, junk, and one that did not open are rejected with a reason.
        let mut bad = Report::decode(&anonymous(&sk, body(Kind::Nsfw))).unwrap();
        bad.body.kind = Kind::Csam;
        let r = receive(&store, "r1", Ok(bad.encode()), 100, "/", no_viso)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (r.status.as_str(), r.reason.as_deref()),
            ("rejected", Some("bad signature"))
        );
        let r = receive(&store, "r2", Ok(b"junk".to_vec()), 100, "/", no_viso)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(r.status, "rejected");
        let r = receive(&store, "r3", Err("opening: x".into()), 100, "/", no_viso)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(r.reason.as_deref(), Some("opening: x"));

        // Five a day per anonymous key, counting the one rejected for its signature: r0,
        // r1, r4, r5, r6.
        for i in 4..8 {
            let r = receive(
                &store,
                &format!("r{i}"),
                Ok(anonymous(&sk, body(Kind::Nsfw))),
                100,
                "/",
                no_viso,
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(
                r.status,
                if i < 7 { "pending" } else { "rejected" },
                "report {i}"
            );
        }
    }

    #[tokio::test]
    async fn viso_reports_need_a_delegation_for_this_app() {
        let store = Mutex::new(Store::open_in_memory().unwrap());
        let persona = SigningKey::from_bytes(&[5; 32]);
        let body = body(Kind::Csam);
        let reporter = Reporter::Viso {
            persona: ByteBuf::from(persona.verifying_key().to_bytes().to_vec()),
            cert: clover_index::report::VisoCert {
                base: "http://x/".into(),
                challenge: "wd1.00.00".into(),
                ts: 1,
                sig: "00".into(),
            },
        };
        let sig = persona.sign(&Report::signed_message(&body, &reporter));
        let report = Report {
            body,
            reporter,
            sig: ByteBuf::from(sig.to_bytes().to_vec()),
        };
        let r = receive(
            &store,
            "v0",
            Ok(report.encode()),
            100,
            "/v1/contract/web/x/",
            no_viso,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(r.status, "rejected");
        assert!(
            r.reason.unwrap().starts_with("Viso delegation"),
            "{:?}",
            r.reporter
        );
        assert!(r.reporter.unwrap().starts_with("viso:"));
    }

    /// Deploy an inbox under a throwaway key on the local node, push a report the way
    /// the UI does, poll it into the store, and check the ack emptied the inbox.
    #[tokio::test]
    #[ignore = "needs a local Freenet node"]
    async fn live_inbox_round_trip() {
        let url = crate::node::DEFAULT_URL;
        let mut seed = [0u8; 32];
        getrandom::fill(&mut seed).unwrap();
        let key = owner_key(&seed);
        let mut inbox = sealed_inbox::node::Node::connect(url).await.unwrap();
        inbox.deploy(&key, INBOX).await.unwrap();

        let sk = SigningKey::from_bytes(&[9; 32]);
        let address =
            sealed_inbox::Address::parse(NAMESPACE, &key.address(INBOX).encode()).unwrap();
        let mut client = sealed_inbox::node::Node::connect(url).await.unwrap();
        client
            .push(&address, &anonymous(&sk, body(Kind::Nsfw)))
            .await
            .unwrap();

        let store = Mutex::new(Store::open_in_memory().unwrap());
        let reader = crate::node::Node::new(url, 1, std::time::Duration::from_secs(30));
        let mut stored = 0;
        for _ in 0..10 {
            stored += poll(&mut inbox, &key, &store, &reader, "/", None)
                .await
                .unwrap();
            if stored > 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
        assert_eq!(stored, 1);
        let rows = store.lock().unwrap().reports(None, 10).unwrap();
        assert_eq!(
            (rows[0].kind.as_deref(), rows[0].status.as_str()),
            (Some("nsfw"), "pending")
        );
        // Acked: gone from the inbox.
        let mut left = usize::MAX;
        for _ in 0..10 {
            left = inbox.inbox(&key, INBOX).await.unwrap().reports.len();
            if left == 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        assert_eq!(left, 0);
    }

    #[test]
    fn viso_contract_keys_are_derived() {
        let k = viso_contract_key(&SigningKey::from_bytes(&[5; 32]).verifying_key().to_bytes())
            .unwrap();
        assert_eq!(k.code_hash().to_string(), VISO_IDENTITY_CODE_HASH);
        assert!(badges(&[0; 32], b"junk").is_empty());
    }
}
