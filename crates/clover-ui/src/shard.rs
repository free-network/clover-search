//! Contract addressing and verification (DESIGN §5, §12).
//!
//! * The manifest is a `signed-shard-contract` instance: params `publisher_vk ‖
//!   "manifest"`, state `[version u64 BE][signature 64 B][payload]`, the signature over
//!   `params ‖ version ‖ payload`; checked by the crate itself.
//! * Every other chunk is a `chunk-contract` instance: params `blake3(state) ‖ kind`,
//!   checked by hashing the state.
//!
//! Instance ids are Freenet's `blake3(code_hash ‖ params)`; the UI knows only the code
//! hashes, not the wasm.

use clover_index::{ChunkHash, ChunkKind};
use ed25519_dalek::VerifyingKey;
use freenet_stdlib::prelude::{CodeHash, ContractInstanceId, ContractKey, Parameters};
use signed_shard_contract::ShardState;

/// Contract parameters of the shard called `name`.
pub fn params(vk: &VerifyingKey, name: &str) -> Vec<u8> {
    let mut p = Vec::with_capacity(32 + name.len());
    p.extend_from_slice(vk.as_bytes());
    p.extend_from_slice(name.as_bytes());
    p
}

fn instance(code_hash: &[u8; 32], params: Vec<u8>) -> ContractInstanceId {
    *ContractKey::from_params(CodeHash::new(*code_hash).encode(), Parameters::from(params))
        .expect("base58 of a 32-byte hash decodes")
        .id()
}

/// Contract instance id of the shard called `name`.
pub fn instance_id(code_hash: &[u8; 32], vk: &VerifyingKey, name: &str) -> ContractInstanceId {
    instance(code_hash, params(vk, name))
}

/// Contract parameters of a chunk: its content hash and kind byte.
pub fn chunk_params(hash: &ChunkHash, kind: ChunkKind) -> Vec<u8> {
    let mut p = hash.0.to_vec();
    p.push(kind.byte());
    p
}

/// Contract instance id of a chunk.
pub fn chunk_instance_id(
    code_hash: &[u8; 32],
    hash: &ChunkHash,
    kind: ChunkKind,
) -> ContractInstanceId {
    instance(code_hash, chunk_params(hash, kind))
}

#[derive(Debug, PartialEq, Eq)]
pub enum StateError {
    /// Not a well-formed state (too short for the header, payload too large).
    Malformed(String),
    BadSignature,
}

impl std::fmt::Display for StateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Malformed(reason) => f.write_str(reason),
            Self::BadSignature => {
                f.write_str("signature does not verify against the publisher key")
            }
        }
    }
}

/// A shard state whose signature checked out.
#[derive(Debug, PartialEq, Eq)]
pub struct Verified<'a> {
    pub version: u64,
    pub payload: &'a [u8],
}

/// Strip the header from the state of shard `name` and verify its signature.
pub fn verify<'a>(
    vk: &VerifyingKey,
    name: &str,
    state: &'a [u8],
) -> Result<Verified<'a>, StateError> {
    let parsed = ShardState::parse(state).map_err(|e| StateError::Malformed(e.to_string()))?;
    parsed
        .verify(&params(vk, name), vk)
        .map_err(|_| StateError::BadSignature)?;
    Ok(Verified {
        version: parsed.version,
        payload: parsed.payload,
    })
}

/// The publisher side of [`verify`], for tests.
#[cfg(test)]
pub fn sign(sk: &ed25519_dalek::SigningKey, name: &str, version: u64, payload: &[u8]) -> Vec<u8> {
    use ed25519_dalek::Signer;
    let mut msg = params(&sk.verifying_key(), name);
    msg.extend_from_slice(&version.to_be_bytes());
    msg.extend_from_slice(payload);
    let sig = sk.sign(&msg);
    let mut state = version.to_be_bytes().to_vec();
    state.extend_from_slice(&sig.to_bytes());
    state.extend_from_slice(payload);
    state
}

#[cfg(test)]
mod tests {
    use ed25519_dalek::SigningKey;
    use freenet_stdlib::prelude::ContractCode;

    use super::*;

    fn sk() -> SigningKey {
        SigningKey::from_bytes(&[7; 32])
    }

    #[test]
    fn verifies_and_strips_header() {
        let state = sign(&sk(), "manifest", 1_790_000_000_000, b"payload");
        let v = verify(&sk().verifying_key(), "manifest", &state).unwrap();
        assert_eq!(
            v,
            Verified {
                version: 1_790_000_000_000,
                payload: b"payload"
            }
        );
    }

    #[test]
    fn rejects_tampering_and_misuse() {
        let vk = sk().verifying_key();
        let state = sign(&sk(), "manifest", 5, b"payload");
        let mut payload = state.clone();
        *payload.last_mut().unwrap() ^= 1;
        assert_eq!(
            verify(&vk, "manifest", &payload),
            Err(StateError::BadSignature)
        );
        assert_eq!(verify(&vk, "other", &state), Err(StateError::BadSignature));
        let other = SigningKey::from_bytes(&[8; 32]).verifying_key();
        assert_eq!(
            verify(&other, "manifest", &state),
            Err(StateError::BadSignature)
        );
        assert!(matches!(
            verify(&vk, "manifest", &state[..71]),
            Err(StateError::Malformed(_))
        ));
    }

    #[test]
    fn instance_ids_are_freenets_derivation() {
        let code = ContractCode::from(b"not really wasm".to_vec());
        let hash: [u8; 32] = **code.hash();
        let vk = sk().verifying_key();
        let expected = ContractInstanceId::from_params_and_code(
            Parameters::from(params(&vk, "manifest")),
            &code,
        );
        assert_eq!(instance_id(&hash, &vk, "manifest"), expected);
        // Chunks: chunk-contract's params, hash ‖ kind.
        let h = ChunkHash::of(b"x");
        let expected = ContractInstanceId::from_params_and_code(
            Parameters::from(chunk_params(&h, ChunkKind::Tier)),
            &code,
        );
        assert_eq!(chunk_instance_id(&hash, &h, ChunkKind::Tier), expected);
        assert_ne!(chunk_instance_id(&hash, &h, ChunkKind::Head), expected);
        assert_eq!(chunk_params(&h, ChunkKind::Tier).len(), 33);
    }
}
