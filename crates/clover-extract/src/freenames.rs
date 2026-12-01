//! FreeNames (<https://github.com/scobru/freenames>): a registry of short global names → persona,
//! and per-persona zones of records → contract id. Neither carries docs; the registry discovers the
//! zones of name owners, and zones discover their record targets and label them as aliases.
//!
//! Constants, key derivation and the resolution rule follow FreeNames' `docs/integration.md`.
//! The state types below are trimmed copies of `registry/src/lib.rs` and `zone/src/lib.rs`
//! (FreeNames, MIT licensed, © scobru), keeping only the fields we read.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, bail};
use freenet_stdlib::prelude::{ContractKey, Parameters};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::{Alias, Discovered, Extracted};

/// The FreeNames web app.
pub const SITE_ID: &str = "CDC7PTxNxfaNnJ3RJs8UrNHTScpT2NTujhvUiwirVejE";
/// FreeNames' app path; part of every registry/zone parameter set.
pub const APP_PATH: &str = "/v1/contract/web/CDC7PTxNxfaNnJ3RJs8UrNHTScpT2NTujhvUiwirVejE/";
/// The registry admin's ed25519 public key (hex).
pub const REGISTRY_ADMIN: &str = "4498bd4c2ab992afa152bc9b968e246cf70dc4fa5a670b23c33e73b8516ce9f3";
/// BLAKE3 of `registry.wasm`.
pub const REGISTRY_CODE_HASH: &str =
    "79eba61ac4e4020f5b7823fd0f88db508909a82753e9bb3a8d1e91c37cb40476";
/// BLAKE3 of `zone.wasm`.
pub const ZONE_CODE_HASH: &str = "115ee6ed3d24f999d6765cfa1bdae0d75b41c80062dbb3274f4db84bc7510d15";

/// The zone root record: what the bare name resolves to.
const ROOT: &str = "@";

// ---- state types (trimmed from FreeNames, MIT) ----

#[derive(Deserialize)]
struct Claim {
    nonce: u64,
}

#[derive(Deserialize)]
struct Pins {
    map: BTreeMap<String, String>, // name -> owner pubkey hex, "" = reserved
}

#[derive(Deserialize)]
struct RegState {
    claims: BTreeMap<String, BTreeMap<String, Claim>>, // name -> owner -> claim
    pins: Pins,
}

#[derive(Deserialize)]
struct Record {
    target: String, // contract instance id (base58), empty = removed
}

#[derive(Deserialize)]
struct Zone {
    records: BTreeMap<String, Record>,
}

// ---- contract ids ----

/// Instance id as Freenet derives it: BLAKE3(code_hash ‖ key(32 bytes) ‖ APP_PATH), base58.
fn instance_id(code_hash_hex: &str, key_hex: &str) -> anyhow::Result<String> {
    if !is_persona(key_hex) {
        bail!("not a 64-hex key: {key_hex:?}");
    }
    let code = hex::decode(code_hash_hex).context("code hash")?;
    let mut params = hex::decode(key_hex).context("key")?;
    params.extend_from_slice(APP_PATH.as_bytes());
    let key = ContractKey::from_params(bs58::encode(code).into_string(), Parameters::from(params))
        .context("code hash")?;
    Ok(key.encoded_contract_id())
}

pub fn registry_id() -> String {
    instance_id(REGISTRY_CODE_HASH, REGISTRY_ADMIN).expect("constants are valid")
}

pub fn zone_id(persona_hex: &str) -> anyhow::Result<String> {
    instance_id(ZONE_CODE_HASH, persona_hex)
}

// ---- validation (same rules as FreeNames) ----

fn is_persona(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Lowercase ASCII letters, digits and inner hyphens, 1 to 63 long.
fn valid_name(n: &str) -> bool {
    (1..=63).contains(&n.len())
        && n.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !n.starts_with('-')
        && !n.ends_with('-')
}

/// FreeNames' zone target check (alphanumeric, at most 64 long).
fn is_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

// ---- registry ----

/// Claim proof hash: lower is stronger.
fn strength(name: &str, owner: &str, nonce: u64) -> [u8; 32] {
    Sha256::digest(format!("fnc1|{REGISTRY_ADMIN}|{name}|{owner}|{nonce}").as_bytes()).into()
}

/// Owner of `name`: the admin's pin if any ("" = reserved, no owner), else the strongest claim.
fn owner_of<'a>(s: &'a RegState, name: &str) -> Option<&'a str> {
    if let Some(o) = s.pins.map.get(name) {
        return (!o.is_empty()).then_some(o.as_str());
    }
    s.claims
        .get(name)?
        .iter()
        .min_by_key(|(o, c)| strength(name, o, c.nonce))
        .map(|(o, _)| o.as_str())
}

/// Registry state → the zones of every name owner, plus `(name, owner persona hex)` sorted by name.
pub fn extract_registry(state: &[u8]) -> anyhow::Result<(Extracted, Vec<(String, String)>)> {
    let s: RegState = serde_json::from_slice(state).context("freenames registry state")?;
    let names: BTreeSet<&str> = s
        .claims
        .keys()
        .chain(s.pins.map.keys())
        .map(String::as_str)
        .collect();
    let owned: Vec<(String, String)> = names
        .into_iter()
        .filter_map(|n| owner_of(&s, n).map(|o| (n.to_owned(), o.to_owned())))
        .collect();
    let owners: BTreeSet<&str> = owned.iter().map(|(_, o)| o.as_str()).collect();
    let mut ex = Extracted::default();
    for o in owners {
        ex.discovered.push(Discovered {
            id: zone_id(o).with_context(|| format!("owner of a name: {o:?}"))?,
            candidate: false,
        });
    }
    Ok((ex, owned))
}

// ---- zone ----

/// Zone state → every live record target, aliased `<label>/<record>` (`<label>` for the root `@`).
///
/// Record signatures are not verified: the node only stores states that pass the zone contract's
/// validation, and we only use records to label and discover contracts, never to trust them.
pub fn extract_zone(state: &[u8], label: &str) -> anyhow::Result<Extracted> {
    let z: Zone = serde_json::from_slice(state).context("freenames zone state")?;
    let mut ex = Extracted::default();
    for (name, r) in &z.records {
        if !is_id(&r.target) || (name != ROOT && !valid_name(name)) {
            continue; // tombstone (empty target) or malformed
        }
        let alias = if name == ROOT {
            label.to_owned()
        } else {
            format!("{label}/{name}")
        };
        let d = Discovered {
            id: r.target.clone(),
            candidate: false,
        };
        if !ex.discovered.contains(&d) {
            ex.discovered.push(d);
        }
        ex.aliases.push(Alias {
            target: r.target.clone(),
            name: alias,
        });
    }
    Ok(ex)
}

// ---- name links ----

/// Parse `fn:name[/sub]`, `freenet:name[/sub]` or `freenet://name[/sub]` into `(first, sub)`,
/// `sub` defaulting to `@`. `first` is a FreeNames name or a 64-hex persona key; anything else
/// (notably a base58 contract id) is `None`. Further path segments, `?query` and `#fragment` are ignored.
pub fn parse_name_link(s: &str) -> Option<(String, String)> {
    let s = s.trim();
    let lower = s.to_ascii_lowercase();
    let rest = if lower.starts_with("fn:") {
        &s[3..]
    } else if lower.starts_with("freenet:") {
        let r = &s[8..];
        r.strip_prefix("//").unwrap_or(r)
    } else {
        return None;
    };
    let path = &rest[..rest.find(['?', '#']).unwrap_or(rest.len())];
    let mut segs = path.split('/').filter(|p| !p.is_empty());
    let first = segs.next()?;
    // Names of 32+ characters are rejected so they can never be confused with contract ids.
    if !(is_persona(first) || (valid_name(first) && first.len() < 32)) {
        return None;
    }
    let sub = segs
        .next()
        .map_or_else(|| ROOT.to_owned(), str::to_ascii_lowercase);
    if sub != ROOT && !valid_name(&sub) {
        return None;
    }
    Some((first.to_owned(), sub))
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const C: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

    fn claim(nonce: u64) -> serde_json::Value {
        serde_json::json!({ "nonce": nonce, "sig": "00", "cert": { "unused": true } })
    }

    fn hex32(h: [u8; 32]) -> String {
        hex::encode(h)
    }

    #[test]
    fn freenames_registry() {
        // Real formula, independently: sha256("fnc1|<admin>|<name>|<owner>|<nonce>").
        let sha = |name: &str, o: &str, n: u64| {
            hex32(Sha256::digest(format!("fnc1|{REGISTRY_ADMIN}|{name}|{o}|{n}")).into())
        };
        assert!(sha("alice", B, 1) < sha("alice", A, 0)); // 02c08b… < 66c4df…
        assert!(sha("bob", A, 2) < sha("bob", B, 0)); // 0df879… < 9e55ba…
        let state = serde_json::json!({
            "claims": {
                "alice": { A: claim(0), B: claim(1) },
                "bob": { A: claim(2), B: claim(0) },
                "pinned": { A: claim(0) },
                "reserved": { B: claim(0) },
            },
            "pins": { "ts": 1, "sig": "00", "map": { "pinned": C, "reserved": "", "onlypin": C } },
        });
        let (ex, owned) = extract_registry(state.to_string().as_bytes()).unwrap();
        let owned: Vec<(&str, &str)> = owned
            .iter()
            .map(|(n, o)| (n.as_str(), o.as_str()))
            .collect();
        assert_eq!(
            owned,
            [("alice", B), ("bob", A), ("onlypin", C), ("pinned", C)]
        );
        let mut want: Vec<String> = [A, B, C].iter().map(|o| zone_id(o).unwrap()).collect();
        let mut got: Vec<String> = ex.discovered.iter().map(|d| d.id.clone()).collect();
        want.sort();
        got.sort();
        assert_eq!(got, want);
        assert!(ex.docs.is_empty() && ex.aliases.is_empty());
        assert!(extract_registry(b"not json").is_err());
    }

    #[test]
    fn freenames_zone() {
        let rec = |t: &str| serde_json::json!({ "target": t, "ts": 1, "sig": "00", "cert": {} });
        let state = serde_json::json!({ "records": {
            "@": rec("6s9q7nSCmPrHY85RfPjQpdHo7WTFabDCTtsJAzHXfuLN"),
            "freetunes": rec("GzHy3jnEtj26EoGqMsBpoawcY378hK9kp91rTcNYiAac"),
            "gone": rec(""),
            "bad": rec("not/an id"),
        }});
        let ex = extract_zone(state.to_string().as_bytes(), "scobru").unwrap();
        let ids: Vec<&str> = ex.discovered.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "6s9q7nSCmPrHY85RfPjQpdHo7WTFabDCTtsJAzHXfuLN",
                "GzHy3jnEtj26EoGqMsBpoawcY378hK9kp91rTcNYiAac"
            ]
        );
        let names: Vec<&str> = ex.aliases.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["scobru", "scobru/freetunes"]);
        assert_eq!(
            ex.aliases[1].target,
            "GzHy3jnEtj26EoGqMsBpoawcY378hK9kp91rTcNYiAac"
        );
        assert!(extract_zone(b"{}", "x").is_err());
    }

    #[test]
    fn freenames_parse_name_link() {
        let p = |s: &str| parse_name_link(s).map(|(a, b)| format!("{a} {b}"));
        assert_eq!(p("fn:scobru").as_deref(), Some("scobru @"));
        assert_eq!(
            p("fn:scobru/freetunes").as_deref(),
            Some("scobru freetunes")
        );
        assert_eq!(p("FN:scobru/@").as_deref(), Some("scobru @"));
        assert_eq!(
            p("freenet:scobru/fh/album/1#intro").as_deref(),
            Some("scobru fh")
        );
        assert_eq!(p("freenet://scobru/fh?x=1").as_deref(), Some("scobru fh"));
        assert_eq!(p("freenet:scobru").as_deref(), Some("scobru @"));
        assert_eq!(p(&format!("freenet:{A}/site")), Some(format!("{A} site")));
        assert_eq!(
            p("freenet:6s9q7nSCmPrHY85RfPjQpdHo7WTFabDCTtsJAzHXfuLN"),
            None
        );
        assert_eq!(
            p("freenet:6s9q7nscmprhy85rfpjqpdho7wtfabdcttsjazhxfuln"),
            None
        ); // 32+ chars
        assert_eq!(p("fn:Scobru"), None);
        assert_eq!(p("fn:-bad"), None);
        assert_eq!(p("fn:ok/Bad_sub"), None);
        assert_eq!(p("fn:"), None);
        assert_eq!(p("scobru/freetunes"), None);
        assert_eq!(p("https://scobru"), None);
    }

    #[test]
    fn freenames_ids() {
        let r = registry_id();
        assert_eq!(r, registry_id());
        assert!((43..=44).contains(&r.len()), "{r}");
        // Independent derivation: blake3(code_hash ‖ admin ‖ APP_PATH), base58.
        let mut h = blake3::Hasher::new();
        h.update(&hex::decode(REGISTRY_CODE_HASH).unwrap());
        h.update(&hex::decode(REGISTRY_ADMIN).unwrap());
        h.update(APP_PATH.as_bytes());
        assert_eq!(r, bs58::encode(h.finalize().as_bytes()).into_string());
        // Goldens confirmed against the live network (2026-11-30): the registry GET returned a
        // valid registry state, and scobru's zone holds `freenames -> SITE_ID`.
        assert_eq!(r, "HhGmKLAhGSpwUx46eTDnjxiAvaWtMSfMDQek8hwSUpnT");
        assert_eq!(
            zone_id("464b576da4cc5bcf31febd41a863ac251d04024c19f1786b24ca6620a0cce53b").unwrap(),
            "F4zpNx9RLFhVudnmsYqZahj69a5SUWMfBXg3SXt5cJUL"
        );
        assert_eq!(zone_id(A).unwrap(), zone_id(A).unwrap());
        assert_ne!(zone_id(A).unwrap(), zone_id(B).unwrap());
        assert_ne!(zone_id(REGISTRY_ADMIN).unwrap(), r);
        assert!(zone_id("abc").is_err());
        assert!(zone_id(&A.to_uppercase()).is_err());
    }

    /// Live: GET the registry from the local node and extract it.
    /// `cargo test -p clover-crawl freenames_live -- --ignored --nocapture`
    #[tokio::test]
    #[ignore]
    async fn freenames_live() {
        use freenet_stdlib::client_api::{
            ClientRequest, ContractRequest, ContractResponse, HostResponse, WebApi,
        };
        use freenet_stdlib::prelude::ContractInstanceId;
        let url = "ws://127.0.0.1:7509/v1/contract/command?encodingProtocol=native";
        let (ws, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        let mut api = WebApi::start(ws);
        let get = |key| {
            ClientRequest::ContractOp(ContractRequest::Get {
                key,
                return_contract_code: false,
                subscribe: false,
                blocking_subscribe: false,
            })
        };
        let mut fetch = async |id: String| {
            api.send(get(ContractInstanceId::try_from(id).unwrap()))
                .await
                .unwrap();
            loop {
                match tokio::time::timeout(std::time::Duration::from_secs(60), api.recv())
                    .await
                    .unwrap()
                    .unwrap()
                {
                    HostResponse::ContractResponse(ContractResponse::GetResponse {
                        state, ..
                    }) => {
                        break state.as_ref().to_vec();
                    }
                    other => eprintln!("ignoring {other:?}"),
                }
            }
        };
        let (ex, owned) = extract_registry(&fetch(registry_id()).await).unwrap();
        println!(
            "registry {} : {} names, {} zones",
            registry_id(),
            owned.len(),
            ex.discovered.len()
        );
        for (n, o) in &owned {
            let zone = extract_zone(&fetch(zone_id(o).unwrap()).await, n).unwrap();
            println!("  {n} -> {o} (zone {})", zone_id(o).unwrap());
            for a in &zone.aliases {
                println!("    {} -> {}", a.name, a.target);
            }
        }
    }
}
