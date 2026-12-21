use crate::state::slot_manager::SlotManager;
use crate::state::TsDecoder;
use crate::{Session, SessionManager};
use ya_relay_core::NodeId;
use ya_relay_proto::proto::response::Node as NodeInfo;
use ya_relay_proto::proto::Message;

/// Keep address discovery bounded even for sessions with many aliases. Only
/// the owner and the requested alias need to prove ownership of the session key.
pub(super) fn address_info(session: &Session, requested: NodeId) -> NodeInfo {
    let record = session
        .alternative_addresses
        .lock()
        .as_deref()
        .map(Message::encode_to_vec);
    let (Some(record), Some((key, proofs))) = (record, &session.session_key) else {
        return NodeInfo::default();
    };
    let mut node = NodeInfo {
        session_pub_key: key.bytes().to_vec(),
        alternative_addresses: Some(record),
        ..Default::default()
    };
    let alias = if requested == session.node_id {
        None
    } else {
        session.keys.iter().find(|id| id.node_id == requested)
    };
    for identity in session.keys.first().into_iter().chain(alias) {
        node.identities.push(identity.into());
        node.session_key_proofs
            .push(proofs.get(&identity.node_id).cloned().unwrap_or_default());
    }
    node
}

pub struct Decoder<'a, 'b> {
    _session_manager: &'a SessionManager,
    slot_manager: &'b SlotManager,
    ts_decoder: TsDecoder,
}

pub fn decoder<'a, 'b>(
    _session_manager: &'a SessionManager,
    slot_manager: &'b SlotManager,
) -> Decoder<'a, 'b> {
    let ts_decoder = TsDecoder::new();

    Decoder {
        _session_manager,
        slot_manager,
        ts_decoder,
    }
}

impl<'a, 'b> Decoder<'a, 'b> {
    pub fn to_node_info(&self, session: &Session, context: NodeId, pk: bool) -> NodeInfo {
        let (session_pub_key, session_key_proof, session_key_proofs) = if pk {
            if let Some((session_key, proofs)) = &session.session_key {
                let session_pub_key = session_key.bytes().to_vec();
                // `NodeInfo` keeps the default identity first, so the client verifies
                // the session-key proof against that identity even when `context` is
                // one of the node's aliases.
                let session_key_proof = session
                    .keys
                    .first()
                    .and_then(|identity| proofs.get(&identity.node_id))
                    .cloned()
                    .unwrap_or_default();
                let session_key_proofs = session
                    .keys
                    .iter()
                    .map(|identity| proofs.get(&identity.node_id).cloned().unwrap_or_default())
                    .collect();
                (session_pub_key, session_key_proof, session_key_proofs)
            } else {
                Default::default()
            }
        } else {
            Default::default()
        };

        NodeInfo {
            identities: session.keys.iter().map(Into::into).collect::<Vec<_>>(),
            endpoints: session.endpoint().into_iter().collect(),
            seen_ts: self.ts_decoder.decode(&session.ts),
            slot: self.slot_manager.slot(context),
            supported_encryptions: session.supported_encryptions.clone(),
            session_pub_key,
            session_key_proof,
            session_key_proofs,
            alternative_addresses: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use parking_lot::Mutex;
    use ya_relay_core::crypto::SecretKey;
    use ya_relay_core::identity::Identity;
    use ya_relay_core::server_session::SessionId;

    use crate::state::session_manager::AddrStatus;
    use crate::state::slot_manager::SlotManager;
    use crate::state::LastSeen;
    use crate::{Session, SessionManager};

    use super::decoder;

    #[test]
    fn address_lookup_bounds_the_entire_udp_response_even_with_many_aliases() {
        use ya_relay_core::alternative_addresses::{MAX_ADDRESSES, MAX_ENTRIES_BYTES};
        use ya_relay_proto::proto::{
            AlternativeAddress, AlternativeAddresses, Message, Packet, StatusCode,
        };

        let keys: Vec<_> = (1..=16)
            .map(|n| Identity::from(SecretKey::from_raw(&[n; 32]).unwrap().public()))
            .collect();
        let requested = keys.last().unwrap().node_id;
        let proofs = keys.iter().map(|id| (id.node_id, vec![1; 65])).collect();
        let entry = AlternativeAddress {
            network: "x".into(),
            address: vec![1; 57],
        };
        let record = AlternativeAddresses {
            revision: u64::MAX,
            addresses: vec![entry; MAX_ADDRESSES],
            signature: vec![2; 65],
        };
        assert_eq!(record.entries_encoded_len(), MAX_ENTRIES_BYTES);
        let session = Session {
            session_id: SessionId::generate(),
            peer: "127.0.0.1:1234".parse().unwrap(),
            ts: LastSeen::now(),
            node_id: keys[0].node_id,
            keys,
            supported_encryptions: vec!["x".repeat(1024)],
            addr_status: Mutex::new(AddrStatus::Unknown),
            session_key: Some((SecretKey::from_raw(&[17; 32]).unwrap().public(), proofs)),
            alternative_addresses: Mutex::new(Some(Box::new(record))),
        };
        let owner = super::address_info(&session, session.node_id);
        assert_eq!(owner.identities.len(), 1);
        let node = super::address_info(&session, requested);
        assert!(node.alternative_addresses.is_some());
        assert_eq!(node.identities.len(), 2);
        assert_eq!(node.identities[0].node_id, session.node_id.into_array());
        assert_eq!(node.identities[1].node_id, requested.into_array());
        assert_eq!(node.session_key_proofs.len(), 2);
        let packet = Packet::response(u64::MAX, session.session_id.to_vec(), StatusCode::Ok, node);
        assert!(
            packet.encoded_len() <= 1024,
            "encoded {} bytes",
            packet.encoded_len()
        );
    }

    #[test]
    fn alias_lookup_uses_default_identity_session_key_proof() {
        let default_identity = Identity::from(SecretKey::from_raw(&[1; 32]).unwrap().public());
        let alias_identity = Identity::from(SecretKey::from_raw(&[2; 32]).unwrap().public());
        let session_key = SecretKey::from_raw(&[3; 32]).unwrap().public();
        let default_proof = vec![1, 2, 3];
        let alias_proof = vec![4, 5, 6];
        let proofs = HashMap::from([
            (default_identity.node_id, default_proof.clone()),
            (alias_identity.node_id, alias_proof.clone()),
        ]);
        let session = Session {
            session_id: SessionId::generate(),
            peer: "127.0.0.1:1234".parse().unwrap(),
            ts: LastSeen::now(),
            node_id: default_identity.node_id,
            keys: vec![default_identity, alias_identity.clone()],
            supported_encryptions: vec!["Aes256GcmSiv".to_owned()],
            addr_status: Mutex::new(AddrStatus::Unknown),
            session_key: Some((session_key, proofs)),
            alternative_addresses: Default::default(),
        };
        let session_manager = SessionManager::new();
        let slot_manager = SlotManager::new();

        let node = decoder(&session_manager, &slot_manager).to_node_info(
            &session,
            alias_identity.node_id,
            true,
        );

        assert_eq!(node.session_key_proof, default_proof);
        assert_eq!(node.session_key_proofs, vec![default_proof, alias_proof]);
    }
}
