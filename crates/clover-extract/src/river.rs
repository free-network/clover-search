//! River (<https://github.com/freenet/river>) chat rooms.
//!
//! Only a **public** room's name and description are indexed. Messages, member
//! records, nicknames and everything else in the room state are never read: the
//! state is decoded into a struct holding only the room configuration, so the
//! rest is skipped by the CBOR decoder without being kept. Private rooms yield
//! nothing.
//!
//! A room's contract id is derived from its owner's verifying key and the room
//! contract's code hash (`river-core`'s derivation). The current code hash comes
//! from River's signed pointer record for `river.room-contract`; previous
//! generations come from `river-core`'s legacy registry. Owner keys are found in
//! River room links (`?room=<owner key>`) and invite codes in other content.
//!
//! Wire types: `river-core` (LGPL-3.0). Pointer records: `freenet-migrate`
//! (LGPL-3.0).

use std::collections::HashSet;
use std::sync::LazyLock;

use anyhow::{Context, Result, anyhow, bail};
use ed25519_dalek::VerifyingKey;
use freenet_migrate::Step;
use freenet_migrate::pointer::{PointerFloor, PointerOutcome, PointerResolver};
use regex::Regex;
use river_core::room_state::configuration::AuthorizedConfigurationV1;
use river_core::room_state::member::{AuthorizedMember, MemberId};
use river_core::room_state::privacy::{PrivacyMode, SealedBytes};
use serde::Deserialize;
use serde::de::IgnoredAny;

use super::freenames::parse_name_link;
use super::links::LinkSet;
use super::{Doc, DocKind, Extracted};

/// River's author verifying key (base58), the trust anchor for its pointer
/// records. From River's `FREENET.md` (`river:v1:vk:<this>`).
pub const RIVER_AUTHOR_VK: &str = "9Ebskq4y7NvJpTQTrF1FAxU8g6bR4Rhe4TRikXba55EJ";
/// The pointer `app_id` naming River's room contract.
pub const ROOM_POINTER_APP_ID: &[u8] = b"river.room-contract";
/// The fixed address of the `river.room-contract` pointer record (GET this).
pub const ROOM_POINTER_ID: &str = "Ai4VLoC2jGdhpcB2UU8VPo3efUoxjm1Ju9VKXqRC63Az";
/// River's web container: the app a room link opens.
pub const RIVER_WEB_APP: &str = "raAqMhMG7KUpXBU2SxgCQ3Vh4PYjttxdSWd9ftV7RLv";
/// The Official River room's owner key (River `ui/src/short_handle.rs`).
pub const OFFICIAL_ROOM_OWNER: &str = "4uNUKFzZQCnzo4K2ecZ16cMsYEEfoaRS35z6exEsbvm4";

/// Anti-rollback floor known at build time: River's `pointer-records.toml`
/// record for `river.room-contract` (version 17). Records older than this are
/// refused as stale. Not persisted: newer records seen at runtime don't raise it.
const ROOM_POINTER_FLOOR_VERSION: u32 = 17;
const ROOM_POINTER_FLOOR_CODE_HASH: &str =
    "1790925b248875123f8948d29a5abf472a17c143eec1f4f5db1f9dd28c1a0fda";

fn author_vk() -> VerifyingKey {
    let bytes = decode_32(RIVER_AUTHOR_VK).expect("RIVER_AUTHOR_VK is 32 bytes of base58");
    VerifyingKey::from_bytes(&bytes).expect("RIVER_AUTHOR_VK is a valid ed25519 key")
}

fn decode_32(s: &str) -> Option<[u8; 32]> {
    let mut buf = [0u8; 32];
    matches!(bs58::decode(s).onto(&mut buf), Ok(32)).then_some(buf)
}

// ---- code hashes and room ids ----

/// Verifies a `river.room-contract` pointer record (the state at
/// [`ROOM_POINTER_ID`]) against [`RIVER_AUTHOR_VK`] and returns the current room
/// contract code hash, base58. Fails on a bad signature, a withdrawal, a record
/// older than the build-time floor, or an empty state.
pub fn room_code_hash_from_pointer(pointer_state: &[u8]) -> Result<String> {
    let floor_hash: [u8; 32] = hex::decode(ROOM_POINTER_FLOOR_CODE_HASH)
        .expect("floor hash is hex")
        .try_into()
        .expect("floor hash is 32 bytes");
    let floor = PointerFloor::at(ROOM_POINTER_FLOOR_VERSION, floor_hash)
        .map_err(|e| anyhow!("pointer floor: {e}"))?;
    let mut resolver = PointerResolver::new(&author_vk(), ROOM_POINTER_APP_ID, floor)
        .map_err(|e| anyhow!("river pointer: {e}"))?;
    let Step::Get(id) = resolver.next_action() else {
        bail!("river pointer resolver finished before fetching");
    };
    if !resolver.on_response(id, pointer_state) {
        bail!("river pointer resolver refused the response");
    }
    let outcome = resolver
        .take_outcome()
        .context("river pointer resolver produced no outcome")?
        .map_err(|e| anyhow!("river room pointer: {e}"))?;
    match outcome {
        PointerOutcome::Resolved(r) | PointerOutcome::Unchanged(r) => Ok(r.code_hash_b58()),
        other => bail!("river room pointer did not resolve: {other:?}"),
    }
}

/// Code hashes (base58) of every previous room contract generation, newest
/// first, from the registry shipped inside `river-core`
/// (`legacy_room_contracts.toml`, compiled in by its build script).
pub fn legacy_room_code_hashes() -> Vec<String> {
    river_core::migration::LEGACY_ROOM_CONTRACT_CODE_HASHES
        .iter()
        .rev()
        .map(|h| bs58::encode(h).into_string())
        .collect()
}

/// The room contract id (base58) for `owner_vk` under the room contract with
/// `code_hash` (base58), as River derives it: params = CBOR(`ChatRoomParametersV1`).
pub fn room_id(owner_vk: &[u8; 32], code_hash: &str) -> Result<String> {
    let vk = VerifyingKey::from_bytes(owner_vk)
        .map_err(|_| anyhow!("room owner key is not an ed25519 key"))?;
    let hash = decode_32(code_hash)
        .with_context(|| format!("code hash {code_hash:?} is not 32 bytes of base58"))?;
    Ok(river_core::migration::contract_key_for_code_hash(&vk, &hash).encoded_contract_id())
}

/// River's share link for the room owned by `owner_vk`, as the River UI builds it
/// (`ui/src/public_room.rs` `public_room_link`).
pub fn room_link(owner_vk: &[u8; 32]) -> String {
    format!(
        "https://freenet.org/open#{RIVER_WEB_APP}/?room={}",
        bs58::encode(owner_vk).into_string()
    )
}

// ---- room state ----

/// The only part of `ChatRoomStateV1` read; every other field is skipped by the
/// decoder and never held.
#[derive(Deserialize)]
struct RoomHead {
    configuration: AuthorizedConfigurationV1,
}

/// A room's state → one `Room` doc (name and description) if the room is
/// public, nothing if it is private. The configuration's signature must verify
/// against `owner_vk`. Links are taken from the name and description only.
/// The room owner's key, from a room contract's parameters.
pub fn owner_from_params(params: &[u8]) -> Result<[u8; 32]> {
    let p: river_core::room_state::ChatRoomParametersV1 =
        ciborium::from_reader(params).context("decoding River room parameters")?;
    Ok(p.owner.to_bytes())
}

pub fn extract_room(owner_vk: &[u8; 32], room_id: &str, state: &[u8]) -> Result<Extracted> {
    let vk = VerifyingKey::from_bytes(owner_vk)
        .map_err(|_| anyhow!("room owner key is not an ed25519 key"))?;
    let head: RoomHead = ciborium::de::from_reader(state).context("river room state")?;
    head.configuration
        .verify_signature(&vk)
        .map_err(|e| anyhow!("river room {room_id}: configuration not signed by its owner: {e}"))?;
    let config = &head.configuration.configuration;
    if config.privacy_mode == PrivacyMode::Private {
        return Ok(Extracted::default());
    }
    let (Some(name), Some(description)) = (
        public_text(&config.display.name),
        config
            .display
            .description
            .as_ref()
            .map_or(Some(String::new()), public_text),
    ) else {
        // A public room with sealed display metadata: treat it as private.
        return Ok(Extracted::default());
    };

    let mut links = LinkSet::new(room_id);
    links.scan(name.as_bytes());
    links.scan(description.as_bytes());
    let mut ex = links.into_extracted();
    ex.name_links = name_links(&format!("{name}\n{description}"));
    ex.docs.push(Doc {
        item_key: "room".into(),
        kind: DocKind::Room,
        title: name,
        text: description,
        link: room_link(owner_vk),
        author: None,
        ts: None,
        noindex: false,
        nsfw: false,
        preview: None,
        media: None,
        reply_to: None,
        repost_of: None,
        attachments: Vec::new(),
    });
    Ok(ex)
}

fn public_text(b: &SealedBytes) -> Option<String> {
    b.as_public_bytes()
        .map(|v| String::from_utf8_lossy(v).into_owned())
}

static NAME_LINK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)\b(?:fn|freenet):[^\s"'<>()\[\]]+"#).unwrap());

/// FreeNames-style links (`fn:name[/sub]`, `freenet:name[/sub]`) as found.
fn name_links(text: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    NAME_LINK
        .find_iter(text)
        .map(|m| m.as_str().trim_end_matches(['.', ',', ';', ':', '!', '?']))
        .filter(|s| parse_name_link(s).is_some() && seen.insert(s.to_string()))
        .map(str::to_owned)
        .collect()
}

// ---- invites and room links ----

/// The public parts of an invitation (`river-core` `Invitation`). The invitee's
/// signing key and any room secrets are skipped by the decoder, never held.
#[derive(Deserialize)]
struct InviteHead {
    room: VerifyingKey,
    invitee: AuthorizedMember,
    #[allow(dead_code)]
    invitee_signing_key: IgnoredAny,
}

/// `?room=<owner key>` / `&room=<owner key>` in a River room link.
static ROOM_PARAM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[?&]room=([1-9A-HJ-NP-Za-km-z]{32,44})").unwrap());
/// An invite code is base58 of a CBOR `Invitation`, far longer than any key.
static INVITE_CODE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[1-9A-HJ-NP-Za-km-z]{120,}").unwrap());

/// Room owner keys named in `text` by River room links (`?room=<owner key>`) and
/// invite codes or invite links (`?invitation=<code>`), in order of appearance,
/// deduplicated. Short room links (`?room=<16-byte handle>`) need a resolver
/// lookup and are not returned.
pub fn parse_invites(text: &str) -> Vec<[u8; 32]> {
    let mut found: Vec<(usize, [u8; 32])> = Vec::new();
    for cap in ROOM_PARAM.captures_iter(text) {
        let m = cap.get(1).unwrap();
        if text[m.end()..].starts_with(|c: char| c.is_ascii_alphanumeric()) {
            continue;
        }
        if let Some(key) = decode_32(m.as_str()).filter(|k| VerifyingKey::from_bytes(k).is_ok()) {
            found.push((m.start(), key));
        }
    }
    for m in INVITE_CODE.find_iter(text) {
        if let Some(key) = invite_room(m.as_str()) {
            found.push((m.start(), key));
        }
    }
    found.sort_by_key(|(at, _)| *at);
    let mut seen = HashSet::new();
    found
        .into_iter()
        .map(|(_, k)| k)
        .filter(|k| seen.insert(*k))
        .collect()
}

/// The room owner key of an invite code, if it decodes as an invitation whose
/// invitee membership names that room's owner.
fn invite_room(code: &str) -> Option<[u8; 32]> {
    let bytes = bs58::decode(code).into_vec().ok()?;
    let inv: InviteHead = ciborium::de::from_reader(&bytes[..]).ok()?;
    (inv.invitee.member.owner_member_id == MemberId::from(&inv.room)).then(|| inv.room.to_bytes())
}

#[cfg(any(test, feature = "test-util"))]
#[cfg_attr(not(test), allow(dead_code, unused_imports))]
pub mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use freenet_migrate::pointer::pointer_contract_id;
    use river_core::ChatRoomStateV1;
    use river_core::SignedTime;
    use river_core::invitation::Invitation;
    use river_core::room_state::configuration::Configuration;
    use river_core::room_state::member::Member;
    use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfo};
    use river_core::room_state::message::{AuthorizedMessageV1, MessageV1, RoomMessageBody};
    use river_core::room_state::privacy::RoomDisplayMetadata;

    /// `state` field of the `river.room-contract` record in River's `pointer-records.toml`.
    const POINTER_STATE: &str = "000000111790925b248875123f8948d29a5abf472a17c143eec1f4f5db1f9dd28c1a0fda3402048679e8f97a0785bf74ee7f787593fa5f1035ceef48098057ea0b68399326bb47fa17187ad2444af3c5ced3a7eb9dcd615acafbde67f00b11f53165ad00";
    /// The same file's `river.chat-delegate` record: validly signed, wrong app.
    const DELEGATE_POINTER_STATE: &str = "000000103c8b153cfa419e6096620fb5316a6c99eb0229d6290cc8b76fbeedc7e25fdb31c1266da5ea8b11b51592a288f3da31092aad714b9d65e81e5dca5de25b61737d8d970d7c75b6fefb0401c9c6a3f7a8ab8be3246ae651b0b6173ef69a3eb62c02";

    const SECRET_MESSAGE: &str = "zebra-message-text-never-indexed";
    const SECRET_NICK: &str = "quokka-nickname-never-indexed";

    pub fn room_state(
        owner: &SigningKey,
        privacy: PrivacyMode,
        display: RoomDisplayMetadata,
    ) -> Vec<u8> {
        let owner_id = MemberId::from(&owner.verifying_key());
        let config = Configuration {
            owner_member_id: owner_id,
            privacy_mode: privacy,
            display,
            ..Default::default()
        };
        let mut state = ChatRoomStateV1 {
            configuration: AuthorizedConfigurationV1::new(config, owner),
            ..Default::default()
        };
        state
            .member_info
            .member_info
            .push(AuthorizedMemberInfo::new(
                MemberInfo::new_public(owner_id, 1, SECRET_NICK.into()),
                owner,
            ));
        let msg = MessageV1 {
            room_owner: owner_id,
            author: owner_id,
            time: SignedTime::UNIX_EPOCH,
            content: RoomMessageBody::public(format!("{SECRET_MESSAGE} freenet:{RIVER_WEB_APP}")),
        };
        state
            .recent_messages
            .messages
            .push(AuthorizedMessageV1::new(msg, owner));
        let mut out = Vec::new();
        ciborium::ser::into_writer(&state, &mut out).unwrap();
        out
    }

    #[test]
    fn pointer_record_verifies() {
        let id = pointer_contract_id(&author_vk(), ROOM_POINTER_APP_ID).unwrap();
        assert_eq!(id.to_string(), ROOM_POINTER_ID);

        let state = hex::decode(POINTER_STATE).unwrap();
        let hash = room_code_hash_from_pointer(&state).unwrap();
        assert_eq!(
            hex::encode(decode_32(&hash).unwrap()),
            ROOM_POINTER_FLOOR_CODE_HASH
        );

        // Tampered code hash, other app's record, wrong length, empty.
        let mut bad = state.clone();
        bad[10] ^= 1;
        assert!(room_code_hash_from_pointer(&bad).is_err());
        assert!(
            room_code_hash_from_pointer(&hex::decode(DELEGATE_POINTER_STATE).unwrap()).is_err()
        );
        assert!(room_code_hash_from_pointer(&state[1..]).is_err());
        assert!(room_code_hash_from_pointer(&[]).is_err());
    }

    #[test]
    fn room_ids() {
        let owner = decode_32(OFFICIAL_ROOM_OWNER).unwrap();
        let state = hex::decode(POINTER_STATE).unwrap();
        let current = room_code_hash_from_pointer(&state).unwrap();
        let id = room_id(&owner, &current).unwrap();
        assert!(super::super::links::is_contract_id(&id));

        // Same derivation as freenet-stdlib applied to the CBOR params.
        let mut params = Vec::new();
        ciborium::ser::into_writer(
            &river_core::room_state::ChatRoomParametersV1 {
                owner: VerifyingKey::from_bytes(&owner).unwrap(),
            },
            &mut params,
        )
        .unwrap();
        let expect =
            freenet_stdlib::prelude::ContractKey::from_params(current.clone(), params.into())
                .unwrap()
                .encoded_contract_id();
        assert_eq!(id, expect);

        let legacy = legacy_room_code_hashes();
        assert_eq!(legacy.len(), 41);
        assert!(!legacy.contains(&current));
        assert_ne!(room_id(&owner, &legacy[0]).unwrap(), id);
        assert!(room_id(&owner, "xyz").is_err());
    }

    #[test]
    fn public_room_yields_name_and_description_only() {
        let owner = SigningKey::from_bytes(&[3; 32]);
        let vk = owner.verifying_key().to_bytes();
        let desc = "Talk about Freenet. Blog: freenet:CaK7kGohya2cLhoXQTLgBsrjDVLZKszD6ktexjRSaXCf \
                    code https://github.com/freenet/river and fn:scobru/site.";
        let state = room_state(
            &owner,
            PrivacyMode::Public,
            RoomDisplayMetadata::public("Freenet Official".into(), Some(desc.into())),
        );
        let ex = extract_room(&vk, "RoomIdRoomIdRoomIdRoomIdRoomIdRoomId1", &state).unwrap();
        assert_eq!(ex.docs.len(), 1);
        let doc = &ex.docs[0];
        assert_eq!(doc.kind, DocKind::Room);
        assert_eq!(doc.title, "Freenet Official");
        assert_eq!(doc.text, desc);
        assert_eq!(doc.link, room_link(&vk));
        assert!(
            doc.link
                .ends_with(&format!("/?room={}", bs58::encode(vk).into_string()))
        );
        assert!(!doc.noindex);
        assert_eq!(
            ex.discovered,
            vec![super::super::Discovered {
                id: "CaK7kGohya2cLhoXQTLgBsrjDVLZKszD6ktexjRSaXCf".into(),
                candidate: false
            }]
        );
        assert_eq!(ex.code_links, ["https://github.com/freenet/river"]);
        assert_eq!(ex.name_links, ["fn:scobru/site"]);

        let all = serde_json::to_string(&ex).unwrap();
        assert!(!all.contains(SECRET_MESSAGE), "{all}");
        assert!(!all.contains(SECRET_NICK), "{all}");
        // The link in the message is not followed.
        assert!(!all.contains(&format!("\"{RIVER_WEB_APP}\"")), "{all}");

        // A room without description.
        let state = room_state(
            &owner,
            PrivacyMode::Public,
            RoomDisplayMetadata::public("Quiet".into(), None),
        );
        let ex = extract_room(&vk, "x", &state).unwrap();
        assert_eq!(
            (ex.docs[0].title.as_str(), ex.docs[0].text.as_str()),
            ("Quiet", "")
        );
    }

    #[test]
    fn private_room_yields_nothing() {
        let owner = SigningKey::from_bytes(&[4; 32]);
        let vk = owner.verifying_key().to_bytes();
        let sealed = RoomDisplayMetadata::private(vec![1, 2, 3], [0; 12], 3, None, 0);
        let state = room_state(&owner, PrivacyMode::Private, sealed.clone());
        assert_eq!(
            extract_room(&vk, "x", &state).unwrap(),
            Extracted::default()
        );
        // Public mode with sealed metadata, and private mode with plaintext metadata.
        let state = room_state(&owner, PrivacyMode::Public, sealed);
        assert_eq!(
            extract_room(&vk, "x", &state).unwrap(),
            Extracted::default()
        );
        let plain = RoomDisplayMetadata::public("n".into(), Some("d".into()));
        let state = room_state(&owner, PrivacyMode::Private, plain);
        assert_eq!(
            extract_room(&vk, "x", &state).unwrap(),
            Extracted::default()
        );
    }

    #[test]
    fn wrong_owner_or_garbage_fails() {
        let owner = SigningKey::from_bytes(&[5; 32]);
        let other = SigningKey::from_bytes(&[6; 32]).verifying_key().to_bytes();
        let state = room_state(
            &owner,
            PrivacyMode::Public,
            RoomDisplayMetadata::public("n".into(), None),
        );
        assert!(extract_room(&other, "x", &state).is_err());
        assert!(extract_room(&owner.verifying_key().to_bytes(), "x", b"not cbor").is_err());
    }

    #[test]
    fn invites_and_room_links() {
        let owner = SigningKey::from_bytes(&[1; 32]);
        let invitee = SigningKey::from_bytes(&[2; 32]);
        let member = Member {
            owner_member_id: owner.verifying_key().into(),
            invited_by: owner.verifying_key().into(),
            member_vk: invitee.verifying_key(),
        };
        let code = Invitation {
            room: owner.verifying_key(),
            invitee_signing_key: invitee.clone(),
            invitee: AuthorizedMember::new(member, &owner),
            room_secrets: vec![(0, [7; 32])],
        }
        .to_encoded_string()
        .unwrap();
        let room2 = SigningKey::from_bytes(&[9; 32]).verifying_key().to_bytes();
        let official = decode_32(OFFICIAL_ROOM_OWNER).unwrap();
        let text = format!(
            "join https://freenet.org/open#{RIVER_WEB_APP}/?room={} or \
             http://127.0.0.1:7509/v1/contract/web/{RIVER_WEB_APP}/?invitation={code}#x \
             and again: {code}\nalso ?x=1&room={OFFICIAL_ROOM_OWNER}. short ?room=2g4VtYtQsDz5TdcaTUMAjA \
             not a key ?room={}",
            bs58::encode(room2).into_string(),
            bs58::encode([7u8; 31]).into_string(),
        );
        assert_eq!(
            parse_invites(&text),
            vec![room2, owner.verifying_key().to_bytes(), official]
        );
        assert!(parse_invites(&"1".repeat(300)).is_empty());
        assert!(parse_invites("").is_empty());
    }

    /// Live: resolve the pointer through the local node, derive the Official
    /// room's id, GET it and print its name and description (2 GETs).
    /// `cargo test -p clover-crawl river_live -- --ignored --nocapture`
    #[cfg(test)]
    #[tokio::test]
    #[ignore]
    async fn river_live() {
        let node = clover_crawl::node::Node::new(
            clover_crawl::node::DEFAULT_URL,
            1,
            std::time::Duration::from_secs(90),
        );
        let pointer = node
            .get(ROOM_POINTER_ID, false)
            .await
            .unwrap()
            .expect("pointer not found");
        let code_hash = room_code_hash_from_pointer(&pointer.state).unwrap();
        println!("room contract code hash {code_hash}");
        let owner = decode_32(OFFICIAL_ROOM_OWNER).unwrap();
        let id = room_id(&owner, &code_hash).unwrap();
        println!("official room id {id}");
        let room = node
            .get(&id, true)
            .await
            .unwrap()
            .expect("official room not found");
        assert_eq!(
            room.code.as_ref().map(|c| c.hash.as_str()),
            Some(code_hash.as_str())
        );
        let ex = extract_room(&owner, &id, &room.state).unwrap();
        for d in &ex.docs {
            println!(
                "name: {}\ndescription: {}\nlink: {}",
                d.title, d.text, d.link
            );
        }
        println!(
            "discovered {:?}\ncode links {:?}\nname links {:?}",
            ex.discovered, ex.code_links, ex.name_links
        );
        assert_eq!(ex.docs.len(), 1);
    }
}
