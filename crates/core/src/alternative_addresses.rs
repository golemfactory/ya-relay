//! Signed discovery records for transports outside ya-relay.
use crate::challenge;
use crate::crypto::{Crypto, PublicKey};
use crate::server_session::NodeInfo;
use crate::NodeId;
use anyhow::{ensure, Context, Result};
use digest::Digest;
use sha2::Sha256;
use std::convert::TryFrom;
use ya_relay_proto::proto::{response, AlternativeAddress, AlternativeAddresses, Message};

/// Maximum number of entries in one session, across all transports.
pub const MAX_ADDRESSES: usize = 8;
/// Maximum size of a single transport payload, excluding its network name.
pub const MAX_ADDRESS_BYTES: usize = 256;
/// Size of the full encoded list, including names, field tags and lengths.
pub const MAX_ENTRIES_BYTES: usize = 512;

// A u64 revision needs at most 11 bytes including its tag. The signature
// needs one tag and one length byte in addition to the signature itself.
const MAX_RECORD_BYTES: usize = MAX_ENTRIES_BYTES + 11 + 2 + challenge::SIGNATURE_SIZE;

/// Bound the input before prost expands the repeated field. The caller must
/// still verify the signature, session binding and entry limits with `verify`.
pub fn decode(bytes: &[u8]) -> Result<AlternativeAddresses> {
    ensure!(bytes.len() <= MAX_RECORD_BYTES, "address record too large");
    let record = AlternativeAddresses::decode(bytes)?;
    ensure!(
        record.addresses.len() <= MAX_ADDRESSES,
        "too many addresses"
    );
    ensure!(
        record.signature.len() == challenge::SIGNATURE_SIZE,
        "invalid address signature length"
    );
    Ok(record)
}

fn digest(record: &AlternativeAddresses, session_key: &PublicKey) -> Result<[u8; 32]> {
    ensure!(record.revision > 0, "missing address revision");
    ensure!(
        record.addresses.len() <= MAX_ADDRESSES,
        "too many addresses"
    );
    ensure!(
        record.entries_encoded_len() <= MAX_ENTRIES_BYTES,
        "alternative addresses too large"
    );
    let mut hash = Sha256::new();
    hash.update(b"ya-relay/alternative-addresses/v1\0");
    hash.update(session_key.bytes());
    hash.update(record.revision.to_be_bytes());
    for entry in &record.addresses {
        let network = entry.network.as_bytes();
        ensure!(
            (1..=32).contains(&network.len())
                && network[0].is_ascii_lowercase()
                && network.iter().all(|c| c.is_ascii_lowercase()
                    || c.is_ascii_digit()
                    || matches!(c, b'.' | b'-')),
            "invalid network name"
        );
        ensure!(!entry.address.is_empty(), "empty alternative address");
        ensure!(
            entry.address.len() <= MAX_ADDRESS_BYTES,
            "alternative address too large"
        );
        if entry.network == "iroh" {
            ensure!(
                entry.iroh_endpoint_id().is_some(),
                "invalid Iroh endpoint ID length"
            );
        }
        // Explicit lengths make signatures independent of protobuf field order.
        hash.update([network.len() as u8]);
        hash.update(network);
        hash.update((entry.address.len() as u16).to_be_bytes());
        hash.update(&entry.address);
    }
    Ok(hash.finalize().into())
}

pub async fn sign(
    addresses: Vec<AlternativeAddress>,
    revision: u64,
    session_key: &PublicKey,
    signer: &impl Crypto,
) -> Result<AlternativeAddresses> {
    let mut record = AlternativeAddresses {
        revision,
        addresses,
        signature: Vec::new(),
    };
    record.signature = challenge::sign(&digest(&record, session_key)?, signer).await?;
    Ok(record)
}

pub fn verify(record: &AlternativeAddresses, session_key: &PublicKey, owner: NodeId) -> Result<()> {
    let key = challenge::recover(&record.signature, &digest(record, session_key)?)?;
    ensure!(
        NodeId::from(*key.address()) == owner,
        "invalid address signature"
    );
    Ok(())
}

/// Validate the requested identity (including aliases) and the publisher before
/// returning any address. Legacy relays and unpublished nodes have no record.
pub fn from_node(mut node: response::Node, requested: NodeId) -> Result<Vec<AlternativeAddress>> {
    let Some(bytes) = node.alternative_addresses.take() else {
        return Ok(Vec::new());
    };
    let record = decode(&bytes)?;
    ensure!(
        node.identities.len() <= 2,
        "unexpected identities in address response"
    );
    // Only the identities and their proofs are relevant here. An unknown
    // endpoint protocol must not prevent discovery on a different network.
    node.endpoints.clear();
    let info = NodeInfo::try_from(node)?;
    ensure!(
        info.authenticated_identities.contains(&requested),
        "requested node did not authenticate the session key"
    );
    let key = info.session_key.as_ref().context("missing session key")?;
    verify(&record, key, info.default_node_id())?;
    Ok(record.addresses)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::{FallbackCrypto, SessionCrypto};
    use crate::key::generate;

    #[tokio::test]
    async fn lookup_requires_proof_for_the_requested_identity() -> Result<()> {
        use crate::identity::Identity;

        let secret = generate();
        let default = Identity::from(secret.public());
        let alias_secret = generate();
        let alias = Identity::from(alias_secret.public());
        let key = SessionCrypto::generate()?.pub_key();
        let signer = FallbackCrypto::from(secret);
        let proof = challenge::solve::<challenge::ChallengeDigest, _>(
            vec![0; 16],
            0,
            vec![signer.clone(), FallbackCrypto::from(alias_secret)],
            key.clone(),
        )
        .await?;
        let addresses = vec![AlternativeAddress::iroh([9; 32])];
        let mut node = response::Node {
            identities: vec![(&default).into(), (&alias).into()],
            endpoints: vec![ya_relay_proto::proto::Endpoint {
                protocol: 1000,
                ..Default::default()
            }],
            session_pub_key: proof.session_pub_key,
            session_key_proofs: proof.session_sign,
            alternative_addresses: Some(
                sign(addresses.clone(), 1, &key, &signer)
                    .await?
                    .encode_to_vec(),
            ),
            ..Default::default()
        };
        assert_eq!(from_node(node.clone(), alias.node_id)?, addresses);
        assert!(from_node(node.clone(), NodeId::default()).is_err());
        node.session_key_proofs[1].clear();
        assert!(from_node(node.clone(), alias.node_id).is_err());
        assert_eq!(from_node(node, default.node_id)?, addresses);
        Ok(())
    }

    #[tokio::test]
    async fn record_is_bound_to_owner_session_revision_and_contents() -> Result<()> {
        let secret = generate();
        let owner = NodeId::from(*secret.public().address());
        let key = SessionCrypto::generate()?.pub_key();
        let signer = FallbackCrypto::from(secret);
        let mut record = sign(vec![AlternativeAddress::iroh([1; 32])], 1, &key, &signer).await?;
        verify(&record, &key, owner)?;
        assert!(verify(&record, &key, NodeId::default()).is_err());
        assert!(verify(&record, &SessionCrypto::generate()?.pub_key(), owner).is_err());
        record.revision = 2;
        assert!(verify(&record, &key, owner).is_err());
        record.revision = 1;
        record.addresses[0].address[0] ^= 1;
        assert!(verify(&record, &key, owner).is_err());
        record.addresses.clear();
        assert!(verify(&record, &key, owner).is_err());
        Ok(())
    }

    #[test]
    fn exact_count_and_byte_limits_are_inclusive() {
        let key = SessionCrypto::generate().unwrap().pub_key();
        let entry = |len| AlternativeAddress {
            network: "x".into(),
            address: vec![1; len],
        };
        let mut record = AlternativeAddresses {
            revision: u64::MAX,
            addresses: vec![entry(MAX_ADDRESS_BYTES)],
            signature: vec![1; challenge::SIGNATURE_SIZE],
        };
        assert!(digest(&record, &key).is_ok());
        record.addresses[0].address.push(1);
        assert!(digest(&record, &key).is_err());

        record.addresses = vec![entry(57); MAX_ADDRESSES];
        assert_eq!(record.entries_encoded_len(), MAX_ENTRIES_BYTES);
        assert_eq!(record.encoded_len(), MAX_RECORD_BYTES);
        assert!(digest(&record, &key).is_ok());
        assert_eq!(decode(&record.encode_to_vec()).unwrap(), record);
        record.addresses[0].address.push(1);
        assert!(digest(&record, &key).is_err());
        assert!(decode(&record.encode_to_vec()).is_err());

        record.addresses = vec![entry(1); MAX_ADDRESSES + 1];
        assert!(decode(&record.encode_to_vec()).is_err());
        record.addresses = vec![entry(MAX_RECORD_BYTES)];
        assert!(decode(&record.encode_to_vec()).is_err());
    }

    #[test]
    fn invalid_or_oversized_records_are_rejected() {
        let key = SessionCrypto::generate().unwrap().pub_key();
        let entry = |network: &str, len| AlternativeAddress {
            network: network.to_owned(),
            address: vec![0; len],
        };
        let mut record = AlternativeAddresses::default();
        assert!(digest(&record, &key).is_err());
        record.revision = 1;
        assert!(digest(&record, &key).is_ok());
        for invalid in [
            vec![entry("", 1)],
            vec![entry("bad name", 1)],
            vec![entry("iroh", 31)],
            vec![entry("other", 0)],
            vec![entry("other", 512)],
            vec![entry("other", 256); 2],
            vec![entry("other", 1); 9],
        ] {
            record.addresses = invalid;
            assert!(digest(&record, &key).is_err());
        }
    }
}
