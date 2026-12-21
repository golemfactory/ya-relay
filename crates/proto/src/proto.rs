use anyhow::anyhow;
use std::convert::TryFrom;
use std::mem::size_of;
use std::net::{IpAddr, SocketAddr};
use std::str::FromStr;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering::SeqCst;

use bytes::BytesMut;
use prost::encoding::{decode_key, encode_key, WireType};

use crate::codec::DecodeError;

use crate::proto::request::{Kind, Session};
pub use prost::Message;
pub use ya_relay_util::Payload;

include!(concat!(env!("OUT_DIR"), "/ya_relay_proto.rs"));

pub const FORWARD_SLOT_ID: SlotId = 0;
pub const FORWARD_TAG: u32 = 1;
pub const MAX_TAG_SIZE: usize = 5;
pub const SESSION_ID_SIZE: usize = 16;
pub const KEY_SIZE: usize = 1;
pub const UNRELIABLE_FLAG: u16 = 0x01;
pub const ENCRYPTED_FLAG: u16 = 0x02;
pub const ENCRYPTION_SYNC_FLAG: u16 = 0x04;

static REQUEST_ID: AtomicU64 = AtomicU64::new(0);

pub type RequestId = u64;
pub type SlotId = u32;

impl AlternativeAddresses {
    /// Wire size of the complete repeated field, including each tag and length.
    pub fn entries_encoded_len(&self) -> usize {
        prost::encoding::message::encoded_len_repeated(2, &self.addresses)
    }
}

impl AlternativeAddress {
    /// An Iroh endpoint ID in its raw 32-byte representation.
    pub fn iroh(endpoint_id: [u8; 32]) -> Self {
        Self {
            network: "iroh".into(),
            address: endpoint_id.to_vec(),
        }
    }

    /// The caller must parse the public key with Iroh before dialing it.
    pub fn iroh_endpoint_id(&self) -> Option<[u8; 32]> {
        if self.network == "iroh" {
            <[u8; 32]>::try_from(self.address.as_slice()).ok()
        } else {
            None
        }
    }
}

pub fn is_direct_message(slot: SlotId) -> bool {
    slot == FORWARD_SLOT_ID
}

#[derive(Clone, Default, PartialEq)]
#[repr(C)]
pub struct Forward {
    pub session_id: [u8; SESSION_ID_SIZE],
    pub slot: u32,
    pub flags: u16,
    pub payload: Payload,
}

impl Forward {
    #[inline]
    pub const fn header_size() -> usize {
        KEY_SIZE + SESSION_ID_SIZE + size_of::<u32>() + size_of::<u16>()
    }

    pub fn new(
        session_id: impl Into<[u8; SESSION_ID_SIZE]>,
        slot: u32,
        payload: impl Into<Payload>,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            slot,
            flags: 0,
            payload: payload.into(),
        }
    }

    pub fn unreliable(
        session_id: impl Into<[u8; SESSION_ID_SIZE]>,
        slot: u32,
        payload: impl Into<Payload>,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            slot,
            flags: UNRELIABLE_FLAG,
            payload: payload.into(),
        }
    }

    #[inline]
    pub fn is_reliable(&self) -> bool {
        self.flags & UNRELIABLE_FLAG != UNRELIABLE_FLAG
    }

    pub fn is_encrypted(&self) -> bool {
        self.flags & ENCRYPTED_FLAG == ENCRYPTED_FLAG
    }

    pub fn set_encrypted(&mut self) {
        self.flags |= ENCRYPTED_FLAG
    }

    pub fn is_encryption_sync(&self) -> bool {
        self.flags & ENCRYPTION_SYNC_FLAG == ENCRYPTION_SYNC_FLAG
    }

    pub fn set_encryption_sync(&mut self) {
        self.flags |= ENCRYPTION_SYNC_FLAG
    }

    #[inline]
    pub fn encoded_len(&self) -> usize {
        Self::header_size() + self.payload.len()
    }

    pub fn encode(self, buf: &mut BytesMut) {
        encode_key(FORWARD_TAG, WireType::LengthDelimited, buf);
        buf.extend_from_slice(&self.session_id);
        buf.extend_from_slice(&self.slot.to_be_bytes());
        buf.extend_from_slice(&self.flags.to_be_bytes());
        buf.extend_from_slice(self.payload.as_ref());
    }

    pub fn decode(mut buf: BytesMut) -> Result<Self, DecodeError> {
        if buf.len() < Self::header_size() {
            return Err(DecodeError::PacketTooShort);
        }

        let (tag, _) = decode_key(&mut buf).map_err(|_| DecodeError::PacketFormatInvalid)?;
        if tag != FORWARD_TAG {
            return Err(DecodeError::PacketFormatInvalid);
        }

        let mut session_id = [0u8; SESSION_ID_SIZE];
        session_id.copy_from_slice(&buf.split_to(SESSION_ID_SIZE));

        let slot = buf.split_to(4);
        let slot = u32::from_be_bytes([slot[0], slot[1], slot[2], slot[3]]);
        let flags = buf.split_to(2);
        let flags = u16::from_be_bytes([flags[0], flags[1]]);

        Ok(Forward {
            session_id,
            slot,
            flags,
            payload: buf.into(),
        })
    }
}

impl std::fmt::Debug for Forward {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Forward( ")?;
        write!(f, "session_id: {:2x?}, ", self.session_id)?;
        write!(
            f,
            "slot: {}, flags: {:016b}, payload: ({} B) ",
            self.slot,
            self.flags,
            self.payload.len()
        )?;
        write_payload_fmt(f, &self.payload)?;
        write!(f, " )")
    }
}

/// Implements Display for important parts of Request and prints the rest as Debug.
/// You can extend this implementation according to your needs to make logs more
/// readable.
impl std::fmt::Display for Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Request ( ")?;
        write!(f, "request_id: {}, ", self.request_id)?;
        match &self.kind {
            None => write!(f, "kind: None")?,
            Some(kind) => write!(f, "kind: {kind}")?,
        }
        write!(f, " )")
    }
}

impl std::fmt::Display for Kind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self {
            Kind::Session(session) => write!(f, "{session}")?,
            kind => write!(f, "{kind:?}")?,
        }
        Ok(())
    }
}

impl std::fmt::Display for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let challenge_req = match &self.challenge_req {
            None => "None".to_string(),
            Some(challenge_req) => format!("{}", challenge_req),
        };

        let challenge_resp = match &self.challenge_resp {
            None => "None".to_string(),
            Some(challenge_resp) => format!("{}", challenge_resp),
        };

        write!(f, "Session {{ ")?;
        write!(f, "challenge_req: {}, ", challenge_req)?;
        write!(f, "challenge_resp: {}, ", challenge_resp)?;
        write!(
            f,
            "supported_encryptions: {:?}, ",
            self.supported_encryptions
        )?;
        write!(
            f,
            "identities: [ {}",
            self.identities
                .iter()
                .map(|id| format!("{id}, "))
                .collect::<String>()
                .trim_end_matches(", ")
        )?;

        write!(f, "] }}")
    }
}

impl std::fmt::Display for ChallengeRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ChallengeRequest {{ ")?;
        write!(f, "version: {:2x?}, ", self.version)?;
        write!(
            f,
            "version: {}, difficulty: {}, kind: {}, caps: {}, challenge: {}",
            self.version,
            self.difficulty,
            self.kind,
            self.caps,
            hex::encode(&self.challenge)
        )?;
        write!(f, " }}")
    }
}

impl std::fmt::Display for ChallengeResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ChallengeResponse {{ ")?;
        write!(f, "solution: {}, ", hex::encode(&self.solution))?;
        write!(
            f,
            "signatures: [ {} ]",
            hex::encode(
                self.signatures
                    .iter()
                    .map(|sig| format!("{}, ", hex::encode(sig)))
                    .collect::<String>()
                    .trim_end_matches(", ")
            )
        )?;
        write!(f, " }}")
    }
}

impl std::fmt::Display for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Identity {{ ")?;
        write!(f, "public_key: {}", hex::encode(&self.public_key))?;
        write!(f, ", node_id: {}", hex::encode(&self.node_id))?;
        write!(f, " }}")
    }
}

fn write_payload_fmt(f: &mut std::fmt::Formatter<'_>, buf: impl AsRef<[u8]>) -> std::fmt::Result {
    let buf = buf.as_ref();
    if buf.len() > 16 {
        let idx = 8.min(buf.len() / 2);
        write!(f, "{:02x?}..{:02x?}", &buf[..idx], &buf[buf.len() - idx..])
    } else {
        write!(f, "{buf:02x?}")
    }
}

impl Packet {
    pub fn request(session_id: Vec<u8>, kind: impl Into<request::Kind>) -> Self {
        Packet {
            session_id,
            kind: Some(packet::Kind::Request(Request::from(kind))),
        }
    }

    pub fn response(
        request_id: RequestId,
        session_id: Vec<u8>,
        code: impl Into<i32>,
        kind: impl Into<response::Kind>,
    ) -> Self {
        Packet {
            session_id,
            kind: Some(packet::Kind::Response(Response {
                request_id,
                code: code.into(),
                kind: Some(kind.into()),
            })),
        }
    }

    pub fn error(request_id: RequestId, session_id: Vec<u8>, code: impl Into<i32>) -> Self {
        Packet {
            session_id,
            kind: Some(packet::Kind::Response(Response {
                request_id,
                code: code.into(),
                // Probably we should send here packet response type matching request that we got.
                // We send at least anything, because client doesn't handle errors with None here.
                kind: Some(response::Kind::Pong(response::Pong {})),
            })),
        }
    }

    pub fn control(session_id: Vec<u8>, kind: impl Into<control::Kind>) -> Self {
        Packet {
            session_id,
            kind: Some(packet::Kind::Control(Control {
                kind: Some(kind.into()),
            })),
        }
    }
}

impl<T> From<T> for Request
where
    T: Into<request::Kind>,
{
    fn from(t: T) -> Self {
        Request {
            request_id: REQUEST_ID.fetch_add(1, SeqCst),
            kind: Some(t.into()),
        }
    }
}

impl TryFrom<Endpoint> for SocketAddr {
    type Error = anyhow::Error;

    fn try_from(endpoint: Endpoint) -> anyhow::Result<Self> {
        let ip = IpAddr::from_str(&endpoint.address)
            .map_err(|e| anyhow!("Unable to parse IP address. Error: {}", e))?;

        Ok(SocketAddr::new(ip, endpoint.port as u16))
    }
}

macro_rules! impl_convert_kind {
    ($module:ident, $ident:ident) => {
        impl From<$crate::proto::$module::$ident> for $crate::proto::$module::Kind {
            fn from(item: $crate::proto::$module::$ident) -> Self {
                $crate::proto::$module::Kind::$ident(item)
            }
        }

        impl std::convert::TryInto<$crate::proto::$module::$ident>
            for $crate::proto::$module::Kind
        {
            type Error = ();

            fn try_into(self) -> Result<$crate::proto::$module::$ident, Self::Error> {
                match self {
                    $crate::proto::$module::Kind::$ident(kind) => Ok(kind),
                    _ => Err(()),
                }
            }
        }
    };
}

impl_convert_kind!(request, Session);
impl_convert_kind!(request, Register);
impl_convert_kind!(request, Node);
impl_convert_kind!(request, Slot);
impl_convert_kind!(request, Neighbours);
impl_convert_kind!(request, ReverseConnection);
impl_convert_kind!(request, Ping);

impl_convert_kind!(response, Session);
impl_convert_kind!(response, Register);
impl_convert_kind!(response, Node);
impl_convert_kind!(response, Neighbours);
impl_convert_kind!(response, ReverseConnection);
impl_convert_kind!(response, Pong);

impl_convert_kind!(control, ReverseConnection);
impl_convert_kind!(control, PauseForwarding);
impl_convert_kind!(control, ResumeForwarding);
impl_convert_kind!(control, StopForwarding);
impl_convert_kind!(control, Disconnected);

#[cfg(test)]
mod tests {
    use bytes::BytesMut;

    use super::{Forward, Payload, ENCRYPTION_SYNC_FLAG};

    #[test]
    fn legacy_register_and_node_messages_ignore_alternative_addresses() {
        use super::{
            request, response, AlternativeAddress, AlternativeAddresses, Endpoint, Message,
        };

        // Field 1 was the entire Register message in both directions in 0.3.1.
        #[derive(Clone, PartialEq, Message)]
        struct LegacyRegister {
            #[prost(message, repeated, tag = "1")]
            endpoints: Vec<Endpoint>,
        }
        #[derive(Clone, PartialEq, Message)]
        struct LegacyNodeRequest {
            #[prost(bytes, tag = "1")]
            node_id: Vec<u8>,
            #[prost(bool, tag = "2")]
            public_key: bool,
        }

        let register = request::Register {
            endpoints: vec![Endpoint {
                address: "127.0.0.1".into(),
                port: 7477,
                protocol: 17,
            }],
            alternative_addresses: Some(
                AlternativeAddresses {
                    revision: 1,
                    addresses: vec![AlternativeAddress::iroh([7; 32])],
                    signature: vec![1; 65],
                }
                .encode_to_vec(),
            ),
        };
        let old = LegacyRegister::decode(register.encode_to_vec().as_slice()).unwrap();
        assert_eq!(old.endpoints, register.endpoints);
        let bytes = old.encode_to_vec();
        let reply = response::Register::decode(bytes.as_slice()).unwrap();
        assert_eq!(reply.alternative_addresses_revision, 0);
        assert_eq!(reply.encode_to_vec(), bytes);
        assert!(request::Register::decode(bytes.as_slice())
            .unwrap()
            .alternative_addresses
            .is_none());

        let lookup = request::Node {
            node_id: vec![4; 20],
            public_key: true,
            alternative_addresses_only: true,
        };
        let old = LegacyNodeRequest::decode(lookup.encode_to_vec().as_slice()).unwrap();
        assert_eq!(old.node_id, lookup.node_id);
        assert!(old.public_key);
        let plain = request::Node::decode(old.encode_to_vec().as_slice()).unwrap();
        assert!(!plain.alternative_addresses_only);
        assert_eq!(plain.encode_to_vec(), old.encode_to_vec());
    }

    #[test]
    fn encryption_sync_flag_round_trip() {
        let mut forward = Forward::new([1; 16], 42, Payload::default());
        assert!(!forward.is_encryption_sync());

        forward.set_encryption_sync();

        let mut encoded = BytesMut::new();
        forward.encode(&mut encoded);
        let decoded = Forward::decode(encoded).unwrap();

        assert!(decoded.is_encryption_sync());
        assert_eq!(decoded.flags & ENCRYPTION_SYNC_FLAG, ENCRYPTION_SYNC_FLAG);
        assert!(!decoded.is_encrypted());
    }
}
