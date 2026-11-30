//! Shard addressing and verification for `signed-shard-contract` (DESIGN §5).
//!
//! * params: `publisher_vk (32 B) ‖ shard_name`
//! * instance id: Freenet's `blake3(code_hash ‖ params)`
//! * state: `[version u64 BE][signature 64 B][payload]`, the signature covering
//!   `params ‖ version ‖ payload`.
//!
//! States are parsed and checked by the `signed-shard-contract` crate itself
//! (the same code the contract runs); addressing stays here, since the UI only
//! knows the contract's code hash, not its wasm.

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

/// Contract instance id of the shard called `name`.
pub fn instance_id(code_hash: &[u8; 32], vk: &VerifyingKey, name: &str) -> ContractInstanceId {
    *ContractKey::from_params(
        CodeHash::new(*code_hash).encode(),
        Parameters::from(params(vk, name)),
    )
    .expect("base58 of a 32-byte hash decodes")
    .id()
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
        let state = sign(&sk(), "t/3", 1_790_000_000_000, b"payload");
        let v = verify(&sk().verifying_key(), "t/3", &state).unwrap();
        assert_eq!(
            v,
            Verified {
                version: 1_790_000_000_000,
                payload: b"payload"
            }
        );
        // An empty payload is still a valid state.
        let state = sign(&sk(), "manifest", 1, b"");
        assert_eq!(
            verify(&sk().verifying_key(), "manifest", &state)
                .unwrap()
                .payload,
            b""
        );
    }

    #[test]
    fn rejects_tampering_and_misuse() {
        let vk = sk().verifying_key();
        let state = sign(&sk(), "t/3", 5, b"payload");

        let mut payload = state.clone();
        *payload.last_mut().unwrap() ^= 1;
        assert_eq!(verify(&vk, "t/3", &payload), Err(StateError::BadSignature));

        let mut version = state.clone();
        version[7] ^= 1;
        assert_eq!(verify(&vk, "t/3", &version), Err(StateError::BadSignature));

        // A valid shard served under another name (params) is rejected.
        assert_eq!(verify(&vk, "t/4", &state), Err(StateError::BadSignature));

        let other = SigningKey::from_bytes(&[8; 32]).verifying_key();
        assert_eq!(verify(&other, "t/3", &state), Err(StateError::BadSignature));

        let short = verify(&vk, "t/3", &state[..71]).unwrap_err();
        assert!(
            matches!(&short, StateError::Malformed(r) if r.contains("71")),
            "{short}"
        );
    }

    #[test]
    fn instance_id_is_freenets_derivation() {
        let code = ContractCode::from(b"not really wasm".to_vec());
        let hash: [u8; 32] = **code.hash();
        let vk = sk().verifying_key();
        let expected =
            ContractInstanceId::from_params_and_code(Parameters::from(params(&vk, "d/1")), &code);
        assert_eq!(instance_id(&hash, &vk, "d/1"), expected);
        assert_ne!(instance_id(&hash, &vk, "d/2"), expected);
        assert_eq!(&params(&vk, "d/1")[32..], b"d/1");
    }
}
