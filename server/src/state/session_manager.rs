use std::cmp::Reverse;
use std::collections::hash_map::DefaultHasher;
use std::collections::{BinaryHeap, HashMap};
use std::hash::{Hash, Hasher};
use std::io::{BufRead, Cursor, Write};
use std::net::SocketAddr;
use std::path::Path;
use std::str::FromStr;
use std::sync::atomic::{AtomicI8, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};
use std::{cmp, fs, io, iter, thread};

use anyhow::{anyhow, bail, Context};
use dashmap::DashMap;
use futures::{Stream, StreamExt};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::{sync::broadcast, time};
use tokio_stream::wrappers::{errors::BroadcastStreamRecvError, BroadcastStream};

use ya_relay_core::challenge::Proof;
use ya_relay_core::crypto::PublicKey;
use ya_relay_core::identity::Identity;
use ya_relay_core::server_session::SessionId;
use ya_relay_core::NodeId;
use ya_relay_proto::proto::Protocol::Udp;
use ya_relay_proto::proto::{AlternativeAddresses, Endpoint, Message, StatusCode};

use crate::state::hamming_distance;
use crate::state::last_seen::{Clock, LastSeen};
use crate::state::session_manager::metrics::SessionManagerMetrics;

#[derive(clap::Args)]
#[command(next_help_heading = "Session manager options")]
pub struct SessionManagerConfig {
    #[arg(long, env, value_parser = humantime::parse_duration, default_value = "10s")]
    pub session_cleaner_interval: Duration,
    #[arg(long, env, value_parser = humantime::parse_duration, default_value = "10min")]
    pub session_purge_timeout: Duration,

    #[arg(long, env, default_value = "humming")]
    pub list_mode: ListMode,
}

mod metrics {
    use metrics::{recorder, Counter, Gauge, Histogram, Key};

    static SESSIONS: Key = Key::from_static_name("ya-relay.session");

    static NODES: Key = Key::from_static_name("ya-relay.session.nodes");
    static CREATED: Key = Key::from_static_name("ya-relay.session.created");
    static REMOVED: Key = Key::from_static_name("ya_relay.session.removed");

    static PURGED: Key = Key::from_static_name("ya_relay.session.purged");

    static PROCESSING: Key = Key::from_static_name("ya-relay.session.cleaner.processing-time");

    pub struct SessionManagerMetrics {
        pub created: Counter,
        pub removed: Counter,
        pub purged: Counter,
        pub sessions: Gauge,
        pub nodes: Gauge,
        pub processing: Histogram,
    }

    impl Default for SessionManagerMetrics {
        fn default() -> Self {
            let r = recorder();
            let created = r.register_counter(&CREATED);
            let removed = r.register_counter(&REMOVED);
            let purged = r.register_counter(&PURGED);
            let sessions = r.register_gauge(&SESSIONS);
            let nodes = r.register_gauge(&NODES);
            let processing = r.register_histogram(&PROCESSING);

            Self {
                created,
                removed,
                purged,
                sessions,
                nodes,
                processing,
            }
        }
    }
}

pub type SessionRef = Arc<Session>;

pub type SessionWeakRef = Weak<Session>;

#[cfg_attr(test, derive(Debug))]
pub enum Selector<const N: usize> {
    All,
    Prefix { value: u32, mask: u32 },
    Exact { bytes: [u8; N] },
}

pub type NodeSelector = Selector<20>;

impl<const N: usize> FromStr for Selector<N> {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s == "all" {
            return Ok(Self::All);
        }

        if s.len() == N * 2 {
            let mut it = s.chars();
            let mut bytes = Cursor::new([0u8; N]);

            while let Some(ch) = it.next() {
                let d1 = ch
                    .to_digit(16)
                    .ok_or_else(|| anyhow!("invalid char {ch}"))?;
                let d2 = it
                    .next()
                    .ok_or_else(|| anyhow!("odd number of digits"))?
                    .to_digit(16)
                    .ok_or_else(|| anyhow!("invalid char"))?;

                bytes.write_all(&[(d1 << 4 | d2) as u8])?;
            }

            let bytes = bytes.into_inner();
            return Ok(Self::Exact { bytes });
        }

        let v = u32::from_str_radix(s, 16)?;
        let bits = s.len() * 4;
        let value = v << (32 - bits);
        let mask = u32::MAX << (32 - bits);
        Ok(Selector::Prefix { value, mask })
    }
}

trait PrefixExt {
    fn extract_prefix(&self) -> u32;

    fn exact(&self) -> &[u8];
}

impl PrefixExt for SessionId {
    fn extract_prefix(&self) -> u32 {
        let a = self.to_array();
        u32::from_be_bytes(a[0..4].try_into().unwrap())
    }

    fn exact(&self) -> &[u8] {
        self.as_ref()
    }
}

impl PrefixExt for NodeId {
    fn extract_prefix(&self) -> u32 {
        let a = self.into_array();
        u32::from_be_bytes(a[0..4].try_into().unwrap())
    }

    fn exact(&self) -> &[u8] {
        self.as_ref()
    }
}

impl<const N: usize> Selector<N> {
    fn match_prefix<T: PrefixExt>(&self, v: T) -> bool {
        match self {
            Self::All => true,
            Self::Prefix { value, mask } => (v.extract_prefix() & *mask) == *value,
            Self::Exact { bytes } => bytes.as_ref() == v.exact(),
        }
    }
}

pub struct Session {
    pub session_id: SessionId,
    pub peer: SocketAddr,
    pub ts: LastSeen,
    pub node_id: NodeId,
    pub keys: Vec<Identity>,
    pub supported_encryptions: Vec<String>,
    pub addr_status: Mutex<AddrStatus>,
    pub session_key: Option<(PublicKey, HashMap<NodeId, Vec<u8>>)>,
    pub(crate) alternative_addresses: Mutex<Option<Box<AlternativeAddresses>>>,
}

#[derive(Serialize, Deserialize)]
struct PubKey {
    #[serde(with = "serde_bytes_array")]
    inner: [u8; 64],
}

impl<'a> From<&'a Identity> for PubKey {
    fn from(value: &'a Identity) -> Self {
        let inner = *value.public_key.bytes();
        Self { inner }
    }
}

impl From<PublicKey> for PubKey {
    fn from(value: PublicKey) -> Self {
        let inner = *value.bytes();
        Self { inner }
    }
}

impl PubKey {
    fn decode(&self) -> Identity {
        let public_key = PublicKey::from_slice(&self.inner).unwrap();
        let node_id = NodeId::from(*public_key.address());
        Identity {
            node_id,
            public_key,
        }
    }
}

mod serde_bytes_array {
    use core::convert::TryInto;
    use std::borrow::Cow;

    use serde::de::Error;
    use serde::{Deserializer, Serializer};

    /// This just specializes [`serde_bytes::serialize`] to `<T = [u8]>`.
    pub(crate) fn serialize<S>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serde_bytes::serialize(bytes, serializer)
    }

    /// This takes the result of [`serde_bytes::deserialize`] from `[u8]` to `[u8; N]`.
    pub(crate) fn deserialize<'de, D, const N: usize>(deserializer: D) -> Result<[u8; N], D::Error>
    where
        D: Deserializer<'de>,
    {
        let slice: Cow<'_, [u8]> = serde_bytes::deserialize(deserializer)?;
        let array: [u8; N] = slice.as_ref().try_into().map_err(|_| {
            let expected = format!("[u8; {}]", N);
            D::Error::invalid_length(slice.len(), &expected.as_str())
        })?;
        Ok(array)
    }
}

#[derive(Serialize, Deserialize)]
struct SessionDataOld {
    session_id: SessionId,
    peer: SocketAddr,
    session_key: Option<PubKey>,
    keys: Vec<PubKey>,
    supported_encryptions: Vec<String>,
    addr_valid: bool,
    flags: u64,
}

// MessagePack encodes these fields by position. Keep the v2 prefix intact
// and append the signed record as a single optional protobuf byte string.
#[derive(Serialize, Deserialize)]
struct SessionDataV3 {
    session_id: SessionId,
    peer: SocketAddr,
    session_key: Option<(PubKey, HashMap<NodeId, Vec<u8>>)>,
    keys: Vec<PubKey>,
    supported_encryptions: Vec<String>,
    addr_valid: bool,
    flags: u64,
    #[serde(default)]
    alternative_addresses: Option<serde_bytes::ByteBuf>,
}

impl Session {
    /// UDP retries may arrive after an update or a withdrawal. Keep the revision
    /// even when the list is empty, and never replace it with an older one.
    pub(crate) fn update_addresses(&self, bytes: &[u8]) -> Result<u64, StatusCode> {
        use ya_relay_core::alternative_addresses;
        let (key, _) = self.session_key.as_ref().ok_or(StatusCode::BadRequest)?;
        let record = alternative_addresses::decode(bytes).map_err(|_| StatusCode::BadRequest)?;
        alternative_addresses::verify(&record, key, self.node_id)
            .map_err(|_| StatusCode::BadRequest)?;

        let mut current = self.alternative_addresses.lock();
        if let Some(previous) = current.as_deref() {
            if record.revision < previous.revision
                || (record.revision == previous.revision && &record != previous)
            {
                return Err(StatusCode::Conflict);
            }
            if &record == previous {
                return Ok(record.revision);
            }
        }
        let revision = record.revision;
        *current = Some(Box::new(record));
        Ok(revision)
    }

    pub fn endpoint(&self) -> Option<Endpoint> {
        match &*self.addr_status.lock() {
            AddrStatus::Valid(_) => Some(Endpoint {
                protocol: Udp.into(),
                address: self.peer.ip().to_string(),
                port: self.peer.port().into(),
            }),
            _ => None,
        }
    }
}

pub enum AddrStatus {
    Unknown,
    Pending(Instant),
    Valid(Instant),
    Invalid(Instant),
}

impl AddrStatus {
    pub fn is_pending(&self) -> bool {
        matches!(self, AddrStatus::Unknown | AddrStatus::Pending(_))
    }

    #[inline]
    pub fn is_valid(&self) -> bool {
        matches!(self, AddrStatus::Valid(_))
    }

    pub fn set_valid(&mut self, valid: bool) {
        *self = if valid {
            AddrStatus::Valid(Instant::now())
        } else {
            AddrStatus::Invalid(Instant::now())
        }
    }

    pub fn age(&self) -> Duration {
        match self {
            AddrStatus::Valid(v) => v.elapsed(),
            AddrStatus::Invalid(v) => v.elapsed(),
            _ => Duration::default(),
        }
    }
}

type NodeSessionSet = Arc<Mutex<Vec<SessionWeakRef>>>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NodeEvent {
    New(NodeId),
    Lost(NodeId),
    Lag(u64),
}

pub struct SessionManager {
    sessions: [Mutex<HashMap<SessionId, SessionRef>>; 16],
    node_sessions: DashMap<NodeId, NodeSessionSet>,
    flagged_nodes: DashMap<NodeId, Flag>,
    mode: AtomicI8,
    metrics: SessionManagerMetrics,
    node_events: broadcast::Sender<NodeEvent>,
}

#[derive(Serialize, Deserialize, Clone, Copy)]
#[repr(i8)]
pub enum ListMode {
    Humming = 0,
    Split = 1,
}

impl FromStr for ListMode {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s {
            "humming" => Self::Humming,
            "split" => Self::Split,
            _ => bail!("invalid list mode: '{s}'"),
        })
    }
}

#[derive(Clone, Copy)]
pub enum Flag {
    Default,
    Trust,
    UnTrust,
}

impl SessionManager {
    pub fn new() -> Arc<Self> {
        let sessions: [Mutex<HashMap<SessionId, SessionRef>>; 16] = Default::default();
        let node_sessions = Default::default();
        let metrics = Default::default();
        let mode = AtomicI8::new(0);
        let flagged_nodes = Default::default();
        let (node_events, _) = broadcast::channel(128);

        assert_eq!(sessions.len(), 0x10);

        Arc::new(Self {
            sessions,
            node_sessions,
            metrics,
            flagged_nodes,
            mode,
            node_events,
        })
    }

    #[inline]
    pub fn set_mode(&self, mode: ListMode) {
        self.mode.store(mode as i8, Ordering::Relaxed);
    }

    pub fn mode(&self) -> ListMode {
        match self.mode.load(Ordering::Relaxed) {
            1 => ListMode::Split,
            _ => ListMode::Humming,
        }
    }

    pub fn num_sessions(&self) -> usize {
        self.sessions.iter().map(|s| s.lock().len()).sum()
    }

    pub fn num_nodes(&self) -> usize {
        self.node_sessions.len()
    }

    pub fn events(&self) -> impl Stream<Item = NodeEvent> {
        BroadcastStream::new(self.node_events.subscribe()).map(|event| {
            event.unwrap_or_else(|BroadcastStreamRecvError::Lagged(n)| NodeEvent::Lag(n))
        })
    }

    pub fn nodes_for(
        &self,
        selector: NodeSelector,
        limit: usize,
    ) -> HashMap<NodeId, Vec<SessionWeakRef>> {
        if let Selector::Exact { bytes } = &selector {
            let node_id = NodeId::from(*bytes);
            self.node_sessions
                .get(&node_id)
                .iter()
                .map(|e| (*e.key(), e.value().lock().clone()))
                .collect()
        } else {
            self.node_sessions
                .iter()
                .filter(|e| selector.match_prefix(*e.key()))
                .map(|e| (*e.key(), e.value().lock().clone()))
                .take(limit)
                .collect()
        }
    }

    pub fn flagged_nodes(&self) -> HashMap<NodeId, Flag> {
        self.flagged_nodes
            .iter()
            .map(|r| (*r.key(), *r.value()))
            .collect()
    }

    pub fn flag_node(&self, node_id: NodeId, flag: Flag) -> bool {
        match flag {
            Flag::Default => self.flagged_nodes.remove(&node_id).is_some(),
            _ => self.flagged_nodes.insert(node_id, flag).is_some(),
        }
    }

    pub fn start_cleanup_processor(
        self: &Arc<Self>,
        &SessionManagerConfig {
            session_cleaner_interval,
            session_purge_timeout,
            ..
        }: &SessionManagerConfig,
    ) {
        let g_nodes = self.metrics.nodes.clone();
        let g_sessions = self.metrics.sessions.clone();

        let this = Arc::downgrade(self);
        log::info!("start {:?}", thread::current().id());
        tokio::spawn(async move {
            log::info!("spawn {:?}", thread::current().id());
            loop {
                let start = Instant::now();
                log::debug!("clean wait");
                time::sleep(session_cleaner_interval).await;
                log::debug!("clean start {:?}", session_purge_timeout);
                let clock = Clock::now();
                let sm = match this.upgrade() {
                    Some(sm) => sm,
                    None => break,
                };
                //log::debug!("total = {}", sm.sessions.iter().map(|shard| shard.lock().len()).sum::<usize>());

                let mut total_clean = 0;
                let mut total_size = 0;
                for slot in &sm.sessions {
                    let mut g = slot.lock();
                    let start_size = g.len();
                    g.retain(|_session_id, session_ref| {
                        let age = clock.age(&session_ref.ts);

                        age <= session_purge_timeout
                    });
                    //fence(Ordering::AcqRel);
                    let end_size = g.len();
                    total_size += end_size;
                    let removed = start_size - end_size;
                    drop(g);

                    total_clean += removed;
                    if removed > 0 {
                        sm.metrics.purged.increment(removed as u64);
                        sm.metrics.removed.increment(removed as u64);
                        log::debug!("session clean {removed} removed from shard");
                    }
                }
                log::debug!("clean end: {total_clean}/{}", total_size + total_clean);
                g_sessions.set(total_size as f64);
                sm.clean_node_sessions();
                g_nodes.set(sm.node_sessions.len() as f64);
                sm.metrics.processing.record(start.elapsed());
            }
        });
    }

    pub fn neighbours(&self, base_node_id: NodeId, count: usize) -> Vec<SessionRef> {
        #[derive(PartialEq, Eq)]
        struct Distance {
            distance: Reverse<u32>,
            id: NodeId,
        }

        impl PartialOrd for Distance {
            fn partial_cmp(&self, other: &Self) -> Option<cmp::Ordering> {
                Some(self.cmp(other))
            }
        }

        impl Ord for Distance {
            fn cmp(&self, other: &Self) -> cmp::Ordering {
                let lhr: (Reverse<u32>, &[u8]) = (self.distance, self.id.as_ref());
                let rhr: (Reverse<u32>, &[u8]) = (other.distance, other.id.as_ref());

                lhr.cmp(&rhr)
            }
        }

        let select_public = if self.mode.load(Ordering::Relaxed) == 1 {
            !self
                .node_session(base_node_id)
                .map(|s| s.addr_status.lock().is_valid())
                .unwrap_or_default()
        } else {
            false
        };

        let mut h = self
            .node_sessions
            .iter()
            .filter_map(|entry| {
                let id = *entry.key();
                let distance = Reverse(hamming_distance(base_node_id, id));
                if select_public {
                    let is_valid = entry
                        .value()
                        .lock()
                        .iter()
                        .filter_map(|ws| ws.upgrade())
                        .any(|s| s.addr_status.lock().is_valid());
                    if !is_valid {
                        return None;
                    }
                }
                Some(Distance { distance, id })
            })
            .collect::<BinaryHeap<_>>();

        iter::from_fn(|| h.pop())
            .filter_map(|d| {
                self.node_sessions.get(&d.id).and_then(|entry| {
                    entry
                        .value()
                        .lock()
                        .iter()
                        .filter_map(Weak::upgrade)
                        .next_back()
                })
            })
            .skip(1)
            .take(count)
            .collect()
    }

    pub fn link_session(&self, node_id: NodeId, session: &SessionRef) {
        let session_w = Arc::downgrade(session);
        let entry = self.node_sessions.entry(node_id).or_default();
        let mut g = entry.lock();
        g.retain(|s| s.upgrade().is_some());
        let is_new_node = g.is_empty();
        g.push(session_w);
        if is_new_node {
            let _ = self.node_events.send(NodeEvent::New(node_id));
        }
    }

    pub fn link_sessions(&self, session: &SessionRef) {
        let session_w = Arc::downgrade(session);
        for id in &session.keys {
            let entry = self.node_sessions.entry(id.node_id).or_default();
            let mut g = entry.lock();
            g.retain(|s| s.strong_count() > 0);
            let is_new_node = g.is_empty();
            if g.iter().all(|s| !Weak::ptr_eq(s, &session_w)) {
                g.push(session_w.clone());
                if is_new_node {
                    let _ = self.node_events.send(NodeEvent::New(id.node_id));
                }
            }
        }
    }

    pub fn node_session(&self, node_id: NodeId) -> Option<SessionRef> {
        if let Some(refs) = self.node_sessions.get_mut(&node_id) {
            let mut g = refs.value().lock();
            while let Some(session_wref) = g.last() {
                if let Some(session_ref) = session_wref.upgrade() {
                    return Some(session_ref);
                }
                g.pop();
            }
        }
        None
    }

    fn clean_node_sessions(&self) {
        let node_events = &self.node_events;
        self.node_sessions.retain(|&node_id, sessions| {
            let mut g = sessions.lock();
            g.retain(|s| s.upgrade().is_some());
            if g.is_empty() {
                let _ = node_events.send(NodeEvent::Lost(node_id));
                false
            } else {
                true
            }
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_session(
        &self,
        clock: &Clock,
        session_id: SessionId,
        peer: SocketAddr,
        node_id: NodeId,
        keys: Vec<Identity>,
        supported_encryptions: Vec<String>,
        session_key: Option<(PublicKey, HashMap<NodeId, Proof>)>,
    ) -> Result<SessionRef, SessionRef> {
        let mut sessions = self.session_slot(&session_id).lock();
        let vacant = match sessions.entry(session_id) {
            std::collections::hash_map::Entry::Occupied(entry) => return Err(entry.get().clone()),
            std::collections::hash_map::Entry::Vacant(entry) => entry,
        };
        let addr_status = Mutex::new(AddrStatus::Unknown);
        let ts = clock.last_seen();
        let session_ref = Arc::new(Session {
            session_id,
            peer,
            ts,
            node_id,
            keys,
            supported_encryptions,
            addr_status,
            session_key,
            alternative_addresses: Default::default(),
        });

        vacant.insert(session_ref.clone());
        drop(sessions);
        self.metrics.created.increment(1);
        Ok(session_ref)
    }

    #[cfg(test)]
    fn add_dummy_session(&self) -> SessionRef {
        let session_id = SessionId::generate();
        let ts = LastSeen::now();
        let peer = "127.0.0.1:40".parse().unwrap();
        let session_ref = Arc::new(Session {
            session_id,
            peer,
            ts,
            node_id: Default::default(),
            keys: vec![],
            supported_encryptions: vec![],
            addr_status: Mutex::new(AddrStatus::Unknown),
            session_key: None,
            alternative_addresses: Default::default(),
        });
        self.session_slot(&session_id)
            .lock()
            .insert(session_id, session_ref.clone());
        session_ref
    }

    #[cfg(test)]
    fn add_est_session(&self, node_id: NodeId) -> SessionRef {
        let session_id = SessionId::generate();
        let ts = LastSeen::now();
        let peer = "127.0.0.1:40".parse().unwrap();
        let session_ref = Arc::new(Session {
            session_id,
            peer,
            ts,
            node_id,
            keys: Default::default(),
            supported_encryptions: Default::default(),
            addr_status: Mutex::new(AddrStatus::Unknown),
            session_key: None,
            alternative_addresses: Default::default(),
        });
        self.session_slot(&session_id)
            .lock()
            .insert(session_id, session_ref.clone());
        session_ref
    }

    pub fn session(&self, session_id: &SessionId) -> Option<SessionRef> {
        self.session_slot(session_id)
            .lock()
            .get(session_id)
            .cloned()
    }

    pub fn with_session<Out, F: FnOnce(&Session) -> Out>(
        &self,
        session_id: &SessionId,
        f: F,
    ) -> Option<Out> {
        self.session(session_id).map(|session_ref| f(&session_ref))
    }

    pub fn remove_session(&self, session: &SessionId) -> Option<SessionRef> {
        let prev = self.session_slot(session).lock().remove(session);
        if prev.is_some() {
            self.metrics.removed.increment(1);
        }
        prev
    }

    /// Remove a session only when the datagram came from its registered endpoint.
    /// Check and removal share the shard lock so a replacement cannot be removed.
    pub fn remove_session_from(&self, session: &SessionId, peer: SocketAddr) -> Option<SessionRef> {
        let mut sessions = self.session_slot(session).lock();
        if sessions.get(session)?.peer != peer {
            return None;
        }
        let removed = sessions.remove(session);
        if removed.is_some() {
            self.metrics.removed.increment(1);
        }
        removed
    }

    fn session_slot(&self, session: &SessionId) -> &Mutex<HashMap<SessionId, SessionRef>> {
        let mut s = DefaultHasher::new();
        session.hash(&mut s);
        let idx = (s.finish() & 0xf) as usize;
        &self.sessions[idx]
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        let mut f = io::BufWriter::new(
            fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(path)?,
        );

        self.write_sessions(&mut f)?;
        f.flush()?;
        Ok(())
    }

    fn write_sessions(&self, mut f: impl Write) -> anyhow::Result<()> {
        for shard in &self.sessions {
            for s in shard.lock().values() {
                let session_data = SessionDataV3 {
                    session_id: s.session_id,
                    peer: s.peer,
                    session_key: s
                        .session_key
                        .clone()
                        .map(|(pk, proofs)| (pk.into(), proofs)),
                    flags: 0,
                    supported_encryptions: s.supported_encryptions.clone(),
                    keys: s.keys.iter().map(Into::into).collect(),
                    addr_valid: s.addr_status.lock().is_valid(),
                    // A signed withdrawal still carries the latest accepted revision.
                    alternative_addresses: s
                        .alternative_addresses
                        .lock()
                        .as_deref()
                        .map(|record| serde_bytes::ByteBuf::from(record.encode_to_vec())),
                };
                rmp_serde::encode::write(&mut f, &session_data)?;
            }
        }
        Ok(())
    }

    pub fn load_old(path: &Path) -> anyhow::Result<Arc<Self>> {
        let mut f = io::BufReader::new(fs::OpenOptions::new().read(true).open(path)?);

        let me = Self::new();

        while has_data(&mut f)? {
            let node_info: SessionDataOld =
                rmp_serde::decode::from_read(&mut f).context("decoding state")?;
            let addr_status = if node_info.addr_valid {
                AddrStatus::Valid(Instant::now())
            } else {
                AddrStatus::Invalid(Instant::now())
            };
            let keys: Vec<_> = node_info.keys.iter().map(PubKey::decode).collect();

            let session = Arc::new(Session {
                session_id: node_info.session_id,
                peer: node_info.peer,
                ts: LastSeen::now(),
                node_id: keys.first().ok_or_else(|| anyhow!("invalid data"))?.node_id,
                keys,
                supported_encryptions: node_info.supported_encryptions,
                addr_status: Mutex::new(addr_status),
                alternative_addresses: Default::default(),
                session_key: None,
            });
            me.session_slot(&session.session_id)
                .lock()
                .insert(session.session_id, session.clone());
            me.link_sessions(&session);
        }

        Ok(me)
    }

    pub(crate) const SNAPSHOT_FILE: &'static str = "sessions_v3.state";

    // Only fall back when a file is absent. A damaged snapshot must not
    // resurrect stale sessions from an older file.
    pub(crate) fn load_from_dir(dir: &Path) -> anyhow::Result<Option<Arc<Self>>> {
        for name in [Self::SNAPSHOT_FILE, "sessions_v2.state", "sessions.state"] {
            let path = dir.join(name);
            if path.try_exists()? {
                let manager = if name == "sessions.state" {
                    Self::load_old(&path)?
                } else {
                    Self::read_sessions(io::BufReader::new(fs::File::open(&path)?))?
                };
                log::info!("Loaded {} sessions from {name}", manager.num_sessions());
                return Ok(Some(manager));
            }
        }
        Ok(None)
    }

    /// Read the preferred snapshot in a state directory or an explicit v2/v3 file.
    pub fn load(path: &Path) -> anyhow::Result<Arc<Self>> {
        if path.is_dir() {
            return Self::load_from_dir(path)?.context("no session snapshot in directory");
        }
        Self::read_sessions(io::BufReader::new(fs::File::open(path)?))
    }

    fn read_sessions(mut f: impl BufRead) -> anyhow::Result<Arc<Self>> {
        let me = Self::new();

        while has_data(&mut f)? {
            let node_info: SessionDataV3 =
                rmp_serde::decode::from_read(&mut f).context("decoding state")?;
            let addr_status = if node_info.addr_valid {
                AddrStatus::Valid(Instant::now())
            } else {
                AddrStatus::Invalid(Instant::now())
            };
            let keys: Vec<_> = node_info.keys.iter().map(PubKey::decode).collect();

            let session = Arc::new(Session {
                session_id: node_info.session_id,
                peer: node_info.peer,
                ts: LastSeen::now(),
                node_id: keys.first().ok_or_else(|| anyhow!("invalid data"))?.node_id,
                keys,
                supported_encryptions: node_info.supported_encryptions,
                addr_status: Mutex::new(addr_status),
                alternative_addresses: Default::default(),
                session_key: node_info
                    .session_key
                    .map(|(pk, nl)| (pk.decode().public_key, nl)),
            });
            if let Some(record) = node_info.alternative_addresses {
                // Validate as on registration. An invalid record must force this
                // client to reconnect instead of silently losing its revision.
                if session.update_addresses(&record).is_err() {
                    log::warn!("Skipping restored session with invalid alternative addresses");
                    continue;
                }
            }
            me.session_slot(&session.session_id)
                .lock()
                .insert(session.session_id, session.clone());
            me.link_sessions(&session);
        }

        Ok(me)
    }
}

fn has_data<R: BufRead>(r: &mut R) -> io::Result<bool> {
    Ok(!r.fill_buf()?.is_empty())
}

#[cfg(test)]
mod tests {
    use rand::{thread_rng, Rng};

    use ya_relay_core::NodeId;

    use super::*;

    // Frozen MessagePack layout used by sessions_v2.state.
    #[derive(Serialize)]
    struct SessionDataV2 {
        session_id: SessionId,
        peer: SocketAddr,
        session_key: Option<(PubKey, HashMap<NodeId, Vec<u8>>)>,
        keys: Vec<PubKey>,
        supported_encryptions: Vec<String>,
        addr_valid: bool,
        flags: u64,
    }

    fn gen_node_id() -> NodeId {
        thread_rng().gen::<[u8; 20]>().into()
    }

    #[tokio::test]
    async fn address_updates_are_idempotent_and_cannot_undo_a_withdrawal() {
        use ya_relay_core::alternative_addresses::sign;
        use ya_relay_core::crypto::{FallbackCrypto, SessionCrypto};
        use ya_relay_proto::proto::{AlternativeAddress, Message};

        let secret = ya_relay_core::key::generate();
        let owner = Identity::from(secret.public());
        let signer = FallbackCrypto::from(secret);
        let key = SessionCrypto::generate().unwrap().pub_key();
        let first = sign(vec![AlternativeAddress::iroh([1; 32])], 1, &key, &signer)
            .await
            .unwrap();
        let conflicting = sign(vec![], 1, &key, &signer).await.unwrap();
        let clear = sign(vec![], 2, &key, &signer).await.unwrap();
        let manager = SessionManager::new();
        let session = manager
            .new_session(
                &Clock::now(),
                SessionId::generate(),
                "127.0.0.1:1234".parse().unwrap(),
                owner.node_id,
                vec![owner],
                vec![],
                Some((key, HashMap::new())),
            )
            .ok()
            .unwrap();
        let encoded = first.encode_to_vec();
        assert_eq!(session.update_addresses(&encoded), Ok(1));
        assert_eq!(session.update_addresses(&encoded), Ok(1));
        assert_eq!(
            session.update_addresses(&conflicting.encode_to_vec()),
            Err(StatusCode::Conflict)
        );
        let mut invalid = clear.clone();
        invalid.signature.clear();
        assert_eq!(
            session.update_addresses(&invalid.encode_to_vec()),
            Err(StatusCode::BadRequest)
        );
        assert_eq!(
            session.update_addresses(&[0; 1024]),
            Err(StatusCode::BadRequest)
        );
        assert_eq!(
            session.alternative_addresses.lock().as_deref(),
            Some(&first)
        );
        assert_eq!(session.update_addresses(&clear.encode_to_vec()), Ok(2));

        let mut bytes = Vec::new();
        manager.write_sessions(&mut bytes).unwrap();
        let restored = SessionManager::read_sessions(bytes.as_slice()).unwrap();
        let session = restored.session(&session.session_id).unwrap();
        assert_eq!(
            session.alternative_addresses.lock().as_deref(),
            Some(&clear)
        );
        assert_eq!(session.update_addresses(&clear.encode_to_vec()), Ok(2));
        assert_eq!(
            session.update_addresses(&encoded),
            Err(StatusCode::Conflict)
        );
        assert_eq!(
            session.alternative_addresses.lock().as_deref(),
            Some(&clear)
        );
    }

    #[test]
    fn repeated_registration_reuses_the_existing_session_slot() {
        let manager = SessionManager::new();
        let original = manager.add_dummy_session();
        for _ in 0..10_000 {
            let existing = manager
                .new_session(
                    &Clock::now(),
                    original.session_id,
                    original.peer,
                    original.node_id,
                    original.keys.clone(),
                    Vec::new(),
                    None,
                )
                .err()
                .expect("duplicate registration must reuse the existing slot");
            assert!(Arc::ptr_eq(&original, &existing));
        }
        assert_eq!(
            manager
                .sessions
                .iter()
                .map(|shard| shard.lock().len())
                .sum::<usize>(),
            1
        );
    }

    #[tokio::test]
    async fn test_node_events() {
        let sm = SessionManager::new();
        let mut events = Box::pin(sm.events());
        let node_id = gen_node_id();
        let session1 = sm.add_dummy_session();

        sm.link_session(node_id, &session1);
        assert_eq!(events.next().await, Some(NodeEvent::New(node_id)));

        let session2 = sm.add_dummy_session();
        sm.link_session(node_id, &session2);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), events.next())
                .await
                .is_err()
        );

        let session1_id = session1.session_id;
        let session2_id = session2.session_id;
        drop(sm.remove_session(&session1_id));
        drop(sm.remove_session(&session2_id));
        drop((session1, session2));
        sm.clean_node_sessions();

        assert_eq!(events.next().await, Some(NodeEvent::Lost(node_id)));
    }

    #[test_log::test]
    fn test_clean_sessions() {
        let sm = SessionManager::new();

        let n1: NodeId = gen_node_id();
        let n2: NodeId = gen_node_id();
        let n3: NodeId = gen_node_id();
        let n4: NodeId = gen_node_id();
        let (s1, s2, s3) = (
            sm.add_dummy_session(),
            sm.add_dummy_session(),
            sm.add_dummy_session(),
        );
        sm.link_session(n1, &s1);
        sm.link_session(n2, &s2);
        sm.link_session(n3, &s3);
        sm.link_session(n4, &s3);
        let session_id_1 = s1.session_id;
        drop((s1, s2, s3));
        assert_eq!(sm.node_sessions.len(), 4);
        sm.clean_node_sessions();
        assert_eq!(sm.node_sessions.len(), 4);
        assert!(sm.node_session(n1).is_some());
        assert!(sm.node_session(n2).is_some());
        assert!(sm.node_session(n3).is_some());
        assert!(Arc::ptr_eq(
            &sm.node_session(n3).unwrap(),
            &sm.node_session(n4).unwrap()
        ));
        sm.remove_session(&session_id_1);
        assert!(sm.node_session(n1).is_none());
        let session_id_3 = sm.node_session(n4).unwrap();
        sm.remove_session(&session_id_3.session_id);
        drop(session_id_3);
        assert!(sm.node_session(n3).is_none());
        assert!(sm.node_session(n4).is_none());
        sm.clean_node_sessions();
        assert_eq!(sm.node_sessions.len(), 1);
    }

    #[test_log::test]
    fn test_neighbours() {
        let sm = SessionManager::new();
        let mut ids = Vec::new();
        for _ in 0..100 {
            let n = gen_node_id();
            let s = sm.add_est_session(n);
            ids.push(n);
            sm.link_session(n, &s);
        }
        let base = *ids.first().unwrap();
        let neighbours = sm.neighbours(base, 10);
        let v1 = neighbours
            .into_iter()
            .map(|s| hamming_distance(base, s.node_id))
            .collect::<Vec<_>>();
        let mut v2 = ids
            .into_iter()
            .map(|id| hamming_distance(base, id))
            .collect::<Vec<_>>();
        v2.sort();
        assert_eq!(v1, &v2[1..=10]);
    }

    #[test]
    fn v2_snapshots_restore_sessions_without_addresses() -> anyhow::Result<()> {
        let mut bytes = vec![];
        let owner = Identity::from(ya_relay_core::key::generate().public());
        let alias = Identity::from(ya_relay_core::key::generate().public());
        let session_id = SessionId::generate();
        let data = SessionDataV2 {
            session_id,
            peer: "127.0.0.1:40".parse()?,
            session_key: Some((PubKey::from(&owner), HashMap::new())),
            keys: vec![PubKey::from(&owner), PubKey::from(&alias)],
            supported_encryptions: vec!["Aes256GcmSiv".to_owned()],
            addr_valid: true,
            flags: 0,
        };
        rmp_serde::encode::write(&mut bytes, &data)?;
        let second = SessionId::generate();
        rmp_serde::encode::write(
            &mut bytes,
            &SessionDataV2 {
                session_id: second,
                session_key: None,
                ..data
            },
        )?;

        let restored = SessionManager::read_sessions(bytes.as_slice())?;
        assert_eq!(restored.num_sessions(), 2);
        let session = restored.session(&session_id).unwrap();
        assert_eq!(session.node_id, owner.node_id);
        assert!(session.session_key.is_some());
        assert!(session.addr_status.lock().is_valid());
        assert!(session.alternative_addresses.lock().is_none());
        assert!(restored.session(&second).unwrap().session_key.is_none());
        assert!(restored.node_session(alias.node_id).is_some());
        Ok(())
    }

    #[tokio::test]
    async fn restore_skips_a_record_bound_to_another_session_key() -> anyhow::Result<()> {
        use ya_relay_core::alternative_addresses::sign;
        use ya_relay_core::crypto::{FallbackCrypto, SessionCrypto};

        let secret = ya_relay_core::key::generate();
        let owner = Identity::from(secret.public());
        let signer = FallbackCrypto::from(secret);
        let original_key = SessionCrypto::generate()?.pub_key();
        let record = sign(vec![], 3, &original_key, &signer).await?;
        let mut bytes = vec![];
        let mut data = SessionDataV3 {
            session_id: SessionId::generate(),
            peer: "127.0.0.1:40".parse()?,
            session_key: Some((SessionCrypto::generate()?.pub_key().into(), HashMap::new())),
            keys: vec![PubKey::from(&owner)],
            supported_encryptions: vec![],
            addr_valid: false,
            flags: 0,
            alternative_addresses: Some(record.encode_to_vec().into()),
        };
        let invalid = data.session_id;
        rmp_serde::encode::write(&mut bytes, &data)?;
        data.session_id = SessionId::generate();
        data.alternative_addresses = None;
        rmp_serde::encode::write(&mut bytes, &data)?;

        let restored = SessionManager::read_sessions(bytes.as_slice())?;
        assert!(restored.session(&invalid).is_none());
        assert_eq!(restored.num_sessions(), 1);
        assert_eq!(
            restored.node_session(owner.node_id).unwrap().session_id,
            data.session_id
        );
        Ok(())
    }

    #[test]
    fn test_selector() {
        type NodeSelector = Selector<20>;
        let exact_str = "889ff52ece3d5368051f4f8216650a7843f8926b";
        let bytes: [u8; 20] = hex::FromHex::from_hex(exact_str).unwrap();
        let exact: NodeSelector = exact_str.parse().unwrap();
        assert!(matches!(
            exact,
            Selector::Exact { bytes: actual } if actual == bytes
        ));

        let prefix: NodeSelector = exact_str[..5].parse().unwrap();
        let node_id = NodeId::from(bytes);
        assert!(matches!(
            prefix,
            Selector::Prefix {
                mask: 0xfffff000,
                value: 0x889ff000
            }
        ));
        assert!(prefix.match_prefix(node_id));
        assert!(exact.match_prefix(node_id));
    }
}
