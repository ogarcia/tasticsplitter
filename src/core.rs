use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use crate::proto::{self as pb, from_radio, mesh_packet, to_radio};
use anyhow::Result;
use prost::Message;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::time::{Duration, Instant};

use crate::backend::{self, RadioIo};
use crate::frontend::tcp::{ClientEvent, ClientId, TcpFrontend};
use crate::outbox::{Outbox, Outgoing};
use crate::store::{NewMessage, Retention, Store};
use crate::traffic::{Origin, Traffic};

/// want_config nonces with a meaning of their own: only the config (no
/// other nodes), or only the node database.
const NONCE_ONLY_CONFIG: u32 = 69420;
const NONCE_ONLY_NODES: u32 = 69421;

/// First delay before reconnecting to the radio; see `Backoff`.
const RECONNECT_MIN: Duration = Duration::from_secs(5);
/// A session that stayed up this long resets the reconnection backoff.
const STABLE_SESSION: Duration = Duration::from_secs(60);
/// A want_config stream that takes longer than this is considered lost.
/// A healthy node answers in under a second, but a struggling one has been
/// seen to take a full minute: giving up just before it answers would only
/// start the wait over.
const SYNC_TIMEOUT: Duration = Duration::from_secs(120);
/// The official clients send one every five minutes; on serial the
/// firmware drops the API session when it hears nothing for a while.
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(300);
/// How long the originator of a packet is remembered, for its queue
/// status, routing ACK and any response (traceroute, admin, ...).
const PENDING_TTL: Duration = Duration::from_secs(600);
/// Admin commands to the local node are applied after the radio queues
/// them; give it a moment before reading the config back.
const ADMIN_RESYNC_DELAY: Duration = Duration::from_secs(3);
/// The firmware reboots on its own a few seconds after most settings
/// changes (AdminModule), and when told to: a radio lost this soon after
/// either is rebooting, not taken by another client.
const REBOOT_WINDOW: Duration = Duration::from_secs(30);
/// A text the radio queued is echoed to the other clients this long after,
/// unless a NAK refuses it meanwhile: the firmware's rate limit answers
/// with a QueueStatus that says queued and a RATE_LIMIT_EXCEEDED NAK right
/// behind it.
const ECHO_GRACE: Duration = Duration::from_secs(1);
const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(24 * 3600);
const TICK: Duration = Duration::from_secs(1);
/// How often the panel's hourly figures are written to the database.
#[cfg(feature = "panel")]
const HOURS_SAVE_INTERVAL: Duration = Duration::from_secs(300);

#[derive(Debug, Clone)]
pub enum Backend {
    Serial { path: String, baud: u32 },
    Tcp { host: String, port: u16 },
}

impl std::fmt::Display for Backend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Backend::Serial { path, baud } => write!(f, "serial {path}@{baud}"),
            Backend::Tcp { host, port } => write!(f, "tcp {host}:{port}"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CoreConfig {
    pub backend: Backend,
    pub frontend_host: String,
    pub frontend_ports: Vec<u16>,
    pub data_dir: PathBuf,
    pub retention: Retention,
    /// Re-read the radio's config and node database this often (0 = only
    /// when something changes it).
    pub resync_minutes: u32,
    /// Ceiling of the reconnection backoff.
    pub reconnect_max: Duration,
}

/// A client connection. It only gets traffic once it has finished its
/// own want_config, like a client of the radio itself.
struct Client {
    tx: mpsc::UnboundedSender<Vec<u8>>,
    port: u16,
    ready: bool,
    peer: SocketAddr,
    /// Unix time it connected at.
    connected_at: i64,
}

/// What the panel asks the core. The core answers from its own loop, so
/// the panel sees exactly what the core sees, and nothing is kept up to
/// date for it while nobody asks. Without the panel nobody ever does.
#[cfg_attr(not(feature = "panel"), allow(dead_code))]
pub enum Query {
    Radio(oneshot::Sender<RadioView>),
    Connections(oneshot::Sender<Vec<ConnectionView>>),
    /// Each with whether the radio said it keeps it when last read.
    Nodes(oneshot::Sender<Vec<(pb::NodeInfo, bool)>>),
    /// Something to do, answered once it is under way.
    Command(Command, oneshot::Sender<Result<(), CommandError>>),
    /// The packet log, newest first.
    #[cfg(feature = "panel")]
    Packets(
        crate::traffic::Filter,
        oneshot::Sender<Vec<crate::traffic::Packet>>,
    ),
    /// One packet of the log, by its place in it.
    #[cfg(feature = "panel")]
    Packet(u64, oneshot::Sender<Option<crate::traffic::Packet>>),
    #[cfg(feature = "panel")]
    Stats(oneshot::Sender<crate::traffic::Stats>),
    #[cfg(feature = "panel")]
    Health(oneshot::Sender<crate::traffic::Health>),
    /// This hour's figures and the last one's, as they are now, for the
    /// database.
    #[cfg(feature = "panel")]
    Hours(oneshot::Sender<Vec<crate::store::HourRow>>),
    /// The radio's configuration as cached: every part of it, as it came.
    #[cfg(feature = "panel")]
    Config(oneshot::Sender<RadioConfig>),
    /// A node: as in the node database, if it is, and what was heard of it.
    #[cfg(feature = "panel")]
    Node(
        u32,
        oneshot::Sender<(Option<pb::NodeInfo>, crate::traffic::NodeTraffic)>,
    ),
}

/// The radio's configuration as the core caches it.
#[cfg(feature = "panel")]
#[derive(Default)]
pub struct RadioConfig {
    /// Its own node's user: names, model, role, public key.
    pub owner: Option<pb::User>,
    /// The parts of its want_config answer that are not nodes, in order.
    pub items: Vec<from_radio::PayloadVariant>,
}

/// What the panel may ask the radio to do: nothing that goes on the air.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(feature = "panel"), allow(dead_code))]
pub enum Command {
    /// Read its configuration and node database again.
    Resync,
    /// Set its clock to the splitter's.
    SetTime,
    /// Reboot it; the splitter reconnects on its own.
    Reboot,
    /// Remove a node from its node database.
    RemoveNode(u32),
    /// Empty its node database, favourites kept.
    ResetNodeDb,
}

/// Why a command was not done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(feature = "panel"), allow(dead_code))]
pub enum CommandError {
    /// There is no radio session to do it in.
    RadioDown,
    /// The node is not in its node database.
    UnknownNode,
    /// The node is the radio itself.
    OwnNode,
}

/// How long the radio waits before rebooting when the panel asks.
const REBOOT_DELAY_SECS: i32 = 2;

/// What changed, for the panel's live view: it asks again for what it
/// shows of it. Nobody listens without the panel, and then sending costs
/// nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(feature = "panel"), allow(dead_code))]
pub enum Event {
    /// Its state, configuration, TX queue or waiting packets.
    Radio,
    /// An app connected, finished its handshake or left.
    Clients,
    /// The node database.
    Nodes,
    /// A text message was stored, with this id.
    Message(i64),
    /// A packet went into the log, at this place.
    Packet(u64),
}

/// Events a slow panel may fall behind by before it is told to read
/// everything again.
const EVENTS_BACKLOG: usize = 256;

/// Where the core is with the radio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(feature = "panel"), allow(dead_code))]
pub enum RadioState {
    Connecting,
    /// Connected, reading its configuration for the first time.
    Syncing,
    /// Connected and its configuration cached: clients are served.
    Up,
    /// Lost or never reached; waiting to try again.
    Waiting,
}

/// The radio as the core sees it.
#[cfg_attr(not(feature = "panel"), allow(dead_code))]
pub struct RadioView {
    pub backend: String,
    pub state: RadioState,
    /// Why the last connection attempt failed, while waiting.
    pub last_error: Option<String>,
    /// Unix time of the next attempt, while waiting.
    pub next_attempt: Option<i64>,
    /// Unix time the current session got its configuration at.
    pub up_since: Option<i64>,
    /// Reading its configuration right now.
    pub syncing: bool,
    /// Times the radio was lost since the start.
    pub losses: u32,
    /// The radio's clock, as its last packets said: when, and how far
    /// ahead of the splitter's, `None` if it has no time.
    pub clock: Option<(i64, Option<i64>)>,
    pub my_node_num: Option<u32>,
    pub long_name: Option<String>,
    pub short_name: Option<String>,
    pub firmware: Option<String>,
    pub hw_model: Option<String>,
    pub nodes: usize,
    /// The radio's TX queue as it last reported it.
    pub queue_free: u32,
    pub queue_max: u32,
    /// Client packets waiting for the radio to take them.
    pub waiting: usize,
    pub channels: Vec<ChannelView>,
    /// Region and modem preset, as the firmware names them.
    pub region: Option<String>,
    pub preset: Option<String>,
}

/// A channel of the radio.
#[cfg_attr(not(feature = "panel"), allow(dead_code))]
pub struct ChannelView {
    pub index: u32,
    pub name: String,
    pub primary: bool,
    pub encryption: Encryption,
    /// Sends what it hears on it to MQTT.
    pub uplink: bool,
    /// Puts what MQTT has on it on the air.
    pub downlink: bool,
}

/// How a channel is encrypted; its key is never told.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(feature = "panel"), allow(dead_code))]
pub enum Encryption {
    None,
    /// The well known default key: anybody reads it.
    Default,
    /// One of the well known keys derived from the default one.
    Simple,
    /// A key of its own.
    Key,
}

/// A modem preset's name; by number if newer than the protobufs here.
fn preset_name(preset: i32) -> String {
    pb::config::lo_ra_config::ModemPreset::try_from(preset).map_or_else(
        |_| format!("PRESET_{preset}"),
        |p| p.as_str_name().to_owned(),
    )
}

/// A LoRa region's name; by number if newer than the protobufs here.
fn region_name(region: i32) -> String {
    pb::config::lo_ra_config::RegionCode::try_from(region).map_or_else(
        |_| format!("REGION_{region}"),
        |r| r.as_str_name().to_owned(),
    )
}

/// `LONG_FAST` as the apps write it: `LongFast`.
fn camel(name: &str) -> String {
    name.split('_')
        .map(|w| {
            let mut c = w.chars();
            match c.next() {
                Some(first) => first
                    .to_uppercase()
                    .chain(c.flat_map(char::to_lowercase))
                    .collect(),
                None => String::new(),
            }
        })
        .collect()
}

/// A live client connection.
#[cfg_attr(not(feature = "panel"), allow(dead_code))]
pub struct ConnectionView {
    pub id: u64,
    pub port: u16,
    pub peer: SocketAddr,
    pub connected_at: i64,
    /// Finished its want_config, so it gets traffic.
    pub ready: bool,
}

/// A packet a client sent, keyed by its packet id.
struct Pending {
    client_id: ClientId,
    port: u16,
    sent_at: Instant,
    /// Text packet to echo to the other clients once the radio queues it.
    echo: Option<pb::MeshPacket>,
    /// When to echo it: the radio queued it; see `ECHO_GRACE`.
    echo_at: Option<Instant>,
    /// Admin command that changes the local node: its config must be read
    /// again.
    local_admin: bool,
}

/// One entry of the want_config stream, in the order the radio sent it.
#[derive(Clone)]
enum Item {
    /// A node; its current FromRadio lives in `ConfigCache::nodes`.
    Node(u32),
    Other(Vec<u8>),
}

/// The radio's answer to want_config, served to every client.
#[derive(Clone, Default)]
struct ConfigCache {
    my_node_num: u32,
    items: Vec<Item>,
    nodes: HashMap<u32, Vec<u8>>,
    /// Nodes added from packets heard since the radio's node database was
    /// last read: the radio has not said it keeps them. It may never have
    /// taken them, or have dropped them when full.
    unconfirmed: HashSet<u32>,
}

impl ConfigCache {
    fn push(&mut self, frame: Vec<u8>, msg: &pb::FromRadio) {
        match &msg.payload_variant {
            Some(from_radio::PayloadVariant::MyInfo(info)) => {
                self.my_node_num = info.my_node_num;
                self.items.push(Item::Other(frame));
            }
            Some(from_radio::PayloadVariant::NodeInfo(node)) => {
                if self.nodes.insert(node.num, frame).is_none() {
                    self.items.push(Item::Node(node.num));
                }
            }
            _ => self.items.push(Item::Other(frame)),
        }
    }

    /// The local node's user (long and short name), if it is known.
    fn owner(&self) -> Option<pb::User> {
        let frame = self.nodes.get(&self.my_node_num)?;
        match pb::FromRadio::decode(frame.as_slice())
            .ok()?
            .payload_variant
        {
            Some(from_radio::PayloadVariant::NodeInfo(node)) => node.user,
            _ => None,
        }
    }

    /// The radio's metadata (firmware, hardware), if it sent it.
    /// The configuration parts of the stream, decoded.
    fn config(&self) -> impl Iterator<Item = from_radio::PayloadVariant> + '_ {
        self.items.iter().filter_map(|item| match item {
            Item::Other(frame) => {
                pb::FromRadio::decode(frame.as_slice())
                    .ok()?
                    .payload_variant
            }
            Item::Node(_) => None,
        })
    }

    fn lora(&self) -> Option<pb::config::LoRaConfig> {
        self.config().find_map(|v| match v {
            from_radio::PayloadVariant::Config(pb::Config {
                payload_variant: Some(pb::config::PayloadVariant::Lora(lora)),
            }) => Some(lora),
            _ => None,
        })
    }

    /// Its channels in use, named as the apps name them: one with no name
    /// takes the modem preset's (`LongFast`).
    #[cfg_attr(not(feature = "panel"), allow(dead_code))]
    fn channels(&self) -> Vec<ChannelView> {
        let lora = self.lora().unwrap_or_default();
        let preset = if lora.use_preset {
            camel(&preset_name(lora.modem_preset))
        } else {
            "Custom".to_owned()
        };
        self.config()
            .filter_map(|v| match v {
                from_radio::PayloadVariant::Channel(c) => Some(c),
                _ => None,
            })
            .filter(|c| c.role != pb::channel::Role::Disabled as i32)
            .map(|c| {
                let settings = c.settings.unwrap_or_default();
                ChannelView {
                    index: c.index.max(0) as u32,
                    name: if settings.name.is_empty() {
                        preset.clone()
                    } else {
                        settings.name
                    },
                    primary: c.role == pb::channel::Role::Primary as i32,
                    encryption: match settings.psk.as_slice() {
                        [] | [0] => Encryption::None,
                        [1] => Encryption::Default,
                        [_] => Encryption::Simple,
                        _ => Encryption::Key,
                    },
                    uplink: settings.uplink_enabled,
                    downlink: settings.downlink_enabled,
                }
            })
            .collect()
    }

    fn metadata(&self) -> Option<pb::DeviceMetadata> {
        self.items.iter().find_map(|item| match item {
            Item::Other(frame) => match pb::FromRadio::decode(frame.as_slice())
                .ok()?
                .payload_variant
            {
                Some(from_radio::PayloadVariant::Metadata(m)) => Some(m),
                _ => None,
            },
            Item::Node(_) => None,
        })
    }

    /// The stream for a client's want_config, ending with its nonce. Like
    /// the firmware, ONLY_CONFIG leaves out every node but our own and
    /// ONLY_NODES sends nothing but nodes (not even my_info).
    fn stream_for(&self, nonce: u32) -> Vec<Vec<u8>> {
        let mut out = Vec::with_capacity(self.items.len() + 1);
        for item in &self.items {
            match item {
                Item::Node(num) => {
                    let own = *num == self.my_node_num;
                    if nonce == NONCE_ONLY_CONFIG && !own {
                        continue;
                    }
                    if let Some(frame) = self.nodes.get(num) {
                        out.push(frame.clone());
                    }
                }
                Item::Other(frame) => {
                    if nonce != NONCE_ONLY_NODES {
                        out.push(frame.clone());
                    }
                }
            }
        }
        out.push(encode_from_radio(
            from_radio::PayloadVariant::ConfigCompleteId(nonce),
        ));
        out
    }

    /// Fold what a packet tells about its sender into the node database,
    /// as the firmware does, so clients connecting later don't get stale
    /// last-heard times, positions or names. Packets older than what the
    /// node already has (the radio's history replay) are ignored.
    fn update_from_packet(&mut self, p: &pb::MeshPacket) {
        if p.from == 0 {
            return;
        }
        let mut node = self
            .nodes
            .get(&p.from)
            .and_then(|frame| pb::FromRadio::decode(frame.as_slice()).ok())
            .and_then(|msg| match msg.payload_variant {
                Some(from_radio::PayloadVariant::NodeInfo(node)) => Some(node),
                _ => None,
            })
            .unwrap_or_else(|| pb::NodeInfo {
                num: p.from,
                ..Default::default()
            });
        if rx_time(p) != 0 && rx_time(p) < node.last_heard {
            return;
        }

        if p.from != self.my_node_num {
            if rx_time(p) != 0 {
                node.last_heard = rx_time(p);
            }
            node.snr = p.rx_snr;
            node.via_mqtt = p.via_mqtt;
            if p.hop_start != 0 && p.hop_start >= p.hop_limit {
                node.hops_away = Some(p.hop_start - p.hop_limit);
            }
        }

        if let Some(mesh_packet::PayloadVariant::Decoded(data)) = &p.payload_variant {
            let payload = data.payload.as_slice();
            match pb::PortNum::try_from(data.portnum) {
                Ok(pb::PortNum::NodeinfoApp) => {
                    if let Ok(user) = pb::User::decode(payload) {
                        node.user = Some(user);
                    }
                }
                Ok(pb::PortNum::PositionApp) => {
                    if let Ok(position) = pb::Position::decode(payload)
                        && (position.latitude_i.is_some() || position.longitude_i.is_some())
                    {
                        node.position = Some(position);
                    }
                }
                Ok(pb::PortNum::TelemetryApp) => {
                    if let Ok(pb::Telemetry {
                        variant: Some(pb::telemetry::Variant::DeviceMetrics(metrics)),
                        ..
                    }) = pb::Telemetry::decode(payload)
                    {
                        node.device_metrics = Some(metrics);
                    }
                }
                _ => {}
            }
        }

        let num = node.num;
        let frame = encode_from_radio(from_radio::PayloadVariant::NodeInfo(node));
        if self.nodes.insert(num, frame).is_none() {
            self.unconfirmed.insert(num);
            // New nodes go after the last known one, like in the radio.
            let at = self
                .items
                .iter()
                .rposition(|item| matches!(item, Item::Node(_)))
                .map_or(self.items.len(), |i| i + 1);
            self.items.insert(at, Item::Node(num));
        }
    }
}

/// Packet kinds the firmware keeps the last one of, per node, and replays
/// to a client after every full want_config.
const HISTORY_PORTS: [pb::PortNum; 4] = [
    pb::PortNum::PositionApp,
    pb::PortNum::NodeinfoApp,
    pb::PortNum::TelemetryApp,
    pb::PortNum::NodeStatusApp,
];

/// The radio's clock, as the rx_time it stamps on each packet it hands
/// over says: Meshtastic has no command to read it. Late packets (those it
/// kept while nobody was connected) are stamped earlier than they arrive,
/// so the most ahead of the last few is the one to believe.
#[derive(Debug, Default)]
struct ClockReads {
    /// Splitter time each of the last live packets arrived at, and how far
    /// its rx_time was ahead of it.
    seen: VecDeque<(i64, i64)>,
    /// Splitter time of the last packet stamped 0: the radio has no time
    /// it trusts.
    unset_at: Option<i64>,
    /// What is kept is from before the clock was set or the radio read
    /// again: the next packet starts afresh.
    stale: bool,
}

impl ClockReads {
    /// How long a packet's word on the clock is kept, in seconds.
    const KEEP: i64 = 600;
    const MOST: usize = 64;

    fn note(&mut self, rx_time: u32, now: i64) {
        if std::mem::take(&mut self.stale) {
            self.seen.clear();
        }
        if rx_time == 0 {
            self.seen.clear();
            self.unset_at = Some(now);
            return;
        }
        self.unset_at = None;
        self.seen.push_back((now, i64::from(rx_time) - now));
        while self.seen.len() > Self::MOST
            || self
                .seen
                .front()
                .is_some_and(|(at, _)| now - at > Self::KEEP)
        {
            self.seen.pop_front();
        }
    }

    /// When it was last told, and how far ahead of the splitter's the
    /// radio's clock is; `None` ahead when it has no time.
    fn read(&self) -> Option<(i64, Option<i64>)> {
        if let Some(at) = self.unset_at {
            return Some((at, None));
        }
        let at = self.seen.back()?.0;
        Some((at, self.seen.iter().map(|(_, ahead)| *ahead).max()))
    }
}

/// When the radio got a packet, 0 if it does not say.
fn rx_time(p: &pb::MeshPacket) -> u32 {
    p.rx_time.unwrap_or(0)
}

/// Whether a packet is part of the history replay that follows a want_config.
/// Firmware 2.8 builds it from its node database, not from stored packets:
/// rx_time is the node's last_heard and the id a hash of node, last_heard and
/// kind (makeReplayPacketId in the firmware's PhoneAPI.cpp). So the same data
/// comes back with a new id and rx_time whenever the node was heard since.
fn is_firmware_replay(p: &pb::MeshPacket) -> bool {
    let Some(mesh_packet::PayloadVariant::Decoded(data)) = &p.payload_variant else {
        return false;
    };
    let kind = match pb::PortNum::try_from(data.portnum) {
        Ok(pb::PortNum::PositionApp | pb::PortNum::NodeStatusApp) => data.portnum as u32,
        // The Telemetry oneof tag of the metrics carried.
        Ok(pb::PortNum::TelemetryApp) => match pb::Telemetry::decode(data.payload.as_slice()) {
            Ok(pb::Telemetry {
                variant: Some(pb::telemetry::Variant::DeviceMetrics(_)),
                ..
            }) => 2,
            Ok(pb::Telemetry {
                variant: Some(pb::telemetry::Variant::EnvironmentMetrics(_)),
                ..
            }) => 3,
            _ => return false,
        },
        _ => return false,
    };
    const K: u32 = 2_654_435_761;
    let id = p
        .from
        .wrapping_mul(K)
        .wrapping_add(rx_time(p))
        .wrapping_mul(K)
        .wrapping_add(kind);
    p.id == id.max(1)
}

/// Sender, port and, for telemetry, which metrics it carries: the firmware
/// keeps device, environment, power... metrics of a node apart.
type HistoryKey = (
    u32,
    i32,
    Option<std::mem::Discriminant<pb::telemetry::Variant>>,
);

struct HistoryEntry {
    id: u32,
    rx_time: u32,
    /// Arrival order, for entries with the same rx_time: a replay gives all
    /// of a node's data its last_heard.
    seq: u64,
    frame: Vec<u8>,
}

/// Our copy of the radio's packet history. Seeded by the replay that
/// follows our own want_config and kept current by live traffic, so each
/// client gets after its want_config what the radio would have sent it.
#[derive(Default)]
struct History {
    entries: HashMap<HistoryKey, HistoryEntry>,
    next_seq: u64,
}

impl History {
    fn key(p: &pb::MeshPacket) -> Option<HistoryKey> {
        let Some(mesh_packet::PayloadVariant::Decoded(data)) = &p.payload_variant else {
            return None;
        };
        let port = pb::PortNum::try_from(data.portnum).ok()?;
        if p.from == 0 || !HISTORY_PORTS.contains(&port) {
            return None;
        }
        let metrics = (port == pb::PortNum::TelemetryApp)
            .then(|| pb::Telemetry::decode(data.payload.as_slice()).ok()?.variant)
            .flatten()
            .map(|v| std::mem::discriminant(&v));
        Some((p.from, data.portnum, metrics))
    }

    /// Record a packet from the radio. Returns false when it is one we
    /// already hold, or older: the radio replaying its history after one
    /// of our resyncs, which clients must not get again.
    fn record(&mut self, p: &pb::MeshPacket, frame: &[u8]) -> bool {
        let Some(key) = Self::key(p) else {
            return true;
        };
        if let Some(entry) = self.entries.get(&key)
            && (entry.id == p.id || (rx_time(p) != 0 && rx_time(p) < entry.rx_time))
        {
            return false;
        }
        self.next_seq += 1;
        self.entries.insert(
            key,
            HistoryEntry {
                id: p.id,
                rx_time: rx_time(p),
                seq: self.next_seq,
                frame: frame.to_vec(),
            },
        );
        true
    }

    /// Drop what we hold of nodes the radio no longer has (removed by a
    /// client or purged by the firmware), as its own replay would. Entries
    /// newer than `since` came after the node list and are kept.
    fn retain_nodes(&mut self, nodes: &HashMap<u32, Vec<u8>>, since: u64) {
        self.entries
            .retain(|&(from, ..), e| e.seq > since || nodes.contains_key(&from));
    }

    /// The history as the radio sends it, oldest first.
    fn frames(&self) -> Vec<Vec<u8>> {
        let mut entries: Vec<&HistoryEntry> = self.entries.values().collect();
        entries.sort_by_key(|e| (e.rx_time, e.seq));
        entries.into_iter().map(|e| e.frame.clone()).collect()
    }
}

/// A want_config of our own in progress.
struct Sync {
    nonce: u32,
    started_at: Instant,
    /// History entries recorded up to here predate the node list.
    history_seq: u64,
    cache: ConfigCache,
}

enum SessionEnd {
    RadioLost,
    Shutdown,
}

/// Delay before the next connection to the radio. It doubles on every
/// failure up to `max`, and only goes back to the minimum after a session
/// that stayed up. The firmware serves only the newest TCP connection, so
/// when somebody connects to the node directly, quick retries would kick
/// them out every few seconds; backing off leaves them the node for longer
/// and longer, while a reboot of the node is still recovered in seconds.
struct Backoff {
    next: Duration,
    max: Duration,
}

impl Backoff {
    fn new(max: Duration) -> Self {
        Self {
            next: RECONNECT_MIN.min(max),
            max,
        }
    }

    fn next_delay(&mut self) -> Duration {
        let delay = self.next;
        self.next = (self.next * 2).min(self.max);
        delay
    }

    fn reset(&mut self) {
        self.next = RECONNECT_MIN.min(self.max);
    }
}

pub struct Core {
    config: CoreConfig,
    store: Arc<Store>,
    shutdown_rx: watch::Receiver<bool>,
    radio_up_tx: watch::Sender<bool>,
    event_rx: mpsc::UnboundedReceiver<ClientEvent>,
    clients: HashMap<ClientId, Client>,
    pending: HashMap<u32, Pending>,
    /// Client packets waiting for the radio to take them.
    outbox: Outbox,
    cache: Option<ConfigCache>,
    history: History,
    sync: Option<Sync>,
    /// Pending re-read of the radio's config, and why.
    resync_at: Option<(Instant, &'static str)>,
    /// When the radio was last given something it reboots after, and what.
    reboot_expected: Option<(Instant, &'static str)>,
    /// When the current radio session got its configuration.
    up_since: Option<Instant>,
    /// Times the radio was lost since the start.
    losses: u32,
    /// The radio's clock, as its packets say.
    clock: ClockReads,
    state: RadioState,
    last_error: Option<String>,
    next_attempt: Option<i64>,
    query_tx: mpsc::UnboundedSender<Query>,
    query_rx: mpsc::UnboundedReceiver<Query>,
    events: broadcast::Sender<Event>,
    /// What went through, for the panel; nothing without it.
    traffic: Traffic,
}

impl Core {
    pub async fn new(config: CoreConfig, shutdown_rx: watch::Receiver<bool>) -> Result<Self> {
        let store = Arc::new(Store::open(config.data_dir.join("state.db")).await?);

        let (radio_up_tx, radio_up_rx) = watch::channel(false);
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let (query_tx, query_rx) = mpsc::unbounded_channel();
        let bind_addrs = config
            .frontend_ports
            .iter()
            .map(|port| format!("{}:{port}", config.frontend_host))
            .collect();
        let mut frontend = TcpFrontend::new(bind_addrs, event_tx, radio_up_rx, shutdown_rx.clone());
        tokio::spawn(async move {
            if let Err(e) = frontend.run().await {
                tracing::error!(error = %e, "TCP frontend failed");
            }
        });

        tokio::spawn(maintenance_loop(
            store.clone(),
            config.retention,
            shutdown_rx.clone(),
        ));

        // The panel's figures go on from those kept, and are kept as they go.
        #[allow(unused_mut)]
        let mut traffic = Traffic::new();
        #[cfg(feature = "panel")]
        {
            let day_ago = chrono::Utc::now().timestamp() - 24 * 3600;
            match store.hours(day_ago, 3600, 0).await {
                Ok(rows) => traffic.seed(&rows),
                Err(e) => tracing::warn!(error = %e, "could not read the hourly figures kept"),
            }
            tokio::spawn(hours_loop(
                store.clone(),
                query_tx.clone(),
                shutdown_rx.clone(),
            ));
        }

        Ok(Self {
            config,
            store,
            shutdown_rx,
            radio_up_tx,
            event_rx,
            clients: HashMap::new(),
            pending: HashMap::new(),
            outbox: Outbox::default(),
            cache: None,
            history: History::default(),
            sync: None,
            resync_at: None,
            reboot_expected: None,
            up_since: None,
            losses: 0,
            clock: ClockReads::default(),
            state: RadioState::Connecting,
            last_error: None,
            next_attempt: None,
            query_tx,
            query_rx,
            events: broadcast::channel(EVENTS_BACKLOG).0,
            traffic,
        })
    }

    /// Where to ask the core what it sees.
    #[cfg_attr(not(feature = "panel"), allow(dead_code))]
    pub fn queries(&self) -> mpsc::UnboundedSender<Query> {
        self.query_tx.clone()
    }

    /// Where the core says what changed.
    #[cfg_attr(not(feature = "panel"), allow(dead_code))]
    pub fn events(&self) -> broadcast::Sender<Event> {
        self.events.clone()
    }

    /// The database, for reading what it keeps.
    #[cfg_attr(not(feature = "panel"), allow(dead_code))]
    pub fn store(&self) -> Arc<Store> {
        self.store.clone()
    }

    pub async fn run(&mut self) -> Result<()> {
        let result = self.serve().await;
        #[cfg(feature = "panel")]
        if let Err(e) = self.store.save_hours(&self.traffic.hours_now()).await {
            tracing::warn!(error = %e, "could not keep the hourly figures");
        }
        result
    }

    async fn serve(&mut self) -> Result<()> {
        let mut backoff = Backoff::new(self.config.reconnect_max);
        loop {
            self.set_state(RadioState::Connecting);
            self.next_attempt = None;
            let io = match self.connect_radio().await {
                Ok(io) => io,
                Err(e) => {
                    let delay = backoff.next_delay();
                    self.last_error = Some(format!("{e:#}"));
                    tracing::warn!(
                        radio = %self.config.backend,
                        // Alternate form: the whole cause chain, not just the
                        // outer context ("failed to open serial port").
                        error = format_args!("{e:#}"),
                        retry_in = format_args!("{}s", delay.as_secs()),
                        "radio connection failed"
                    );
                    if self.wait_to_retry(delay).await {
                        return Ok(());
                    }
                    continue;
                }
            };
            tracing::info!(radio = %self.config.backend, "radio connected");
            self.set_state(RadioState::Syncing);
            self.last_error = None;

            let end = self.session(io).await;
            let up_for = self.up_since.take().map(|t| t.elapsed());
            let rebooting = self
                .reboot_expected
                .take()
                .filter(|(at, _)| at.elapsed() < REBOOT_WINDOW)
                .map(|(_, why)| why);

            // The frontend closes every client when the radio goes down;
            // forget what was in flight with this radio.
            self.radio_up_tx.send_replace(false);
            self.pending.clear();
            // The firmware's rate limits are per connection, too.
            self.outbox = Outbox::default();
            // The next radio (maybe another one) replays its own.
            self.history = History::default();
            self.sync = None;
            self.resync_at = None;

            match end {
                SessionEnd::Shutdown => return Ok(()),
                SessionEnd::RadioLost => {
                    self.losses += 1;
                    self.last_error = Some("radio lost".into());
                    if rebooting.is_some() || up_for.is_some_and(|d| d >= STABLE_SESSION) {
                        backoff.reset();
                    }
                    let delay = backoff.next_delay();
                    let retry_in = format_args!("{}s", delay.as_secs());
                    match up_for {
                        _ if let Some(why) = rebooting => tracing::info!(
                            %retry_in,
                            "radio rebooting after {why}, reconnecting"
                        ),
                        Some(d) if d < STABLE_SESSION => tracing::warn!(
                            %retry_in,
                            up_secs = d.as_secs(),
                            "radio lost shortly after connecting; another client may \
                             be using the node directly (it serves only the newest \
                             connection), backing off"
                        ),
                        Some(_) => tracing::warn!(%retry_in, "radio lost, reconnecting"),
                        None => tracing::warn!(%retry_in, "radio did not come up, reconnecting"),
                    }
                    if self.wait_to_retry(delay).await {
                        return Ok(());
                    }
                }
            }
        }
    }

    /// Connect to the radio, answering the panel meanwhile: a TCP connect
    /// to a host that does not answer takes minutes to fail.
    async fn connect_radio(&mut self) -> Result<RadioIo> {
        let backend = self.config.backend.clone();
        let connect = async {
            match &backend {
                Backend::Serial { path, baud } => backend::serial::connect(path, *baud).await,
                Backend::Tcp { host, port } => backend::tcp::connect(host, *port).await,
            }
        };
        tokio::pin!(connect);
        loop {
            tokio::select! {
                result = &mut connect => return result,
                Some(query) = self.query_rx.recv() => self.answer(query, None),
            }
        }
    }

    /// Wait before the next attempt to connect. Returns true on shutdown.
    async fn wait_to_retry(&mut self, delay: Duration) -> bool {
        self.set_state(RadioState::Waiting);
        self.next_attempt = Some(chrono::Utc::now().timestamp() + delay.as_secs() as i64);
        self.wait(delay).await
    }

    /// Sleep while still tracking client events. Returns true on shutdown.
    async fn wait(&mut self, delay: Duration) -> bool {
        let deadline = tokio::time::sleep(delay);
        tokio::pin!(deadline);
        let mut shutdown_rx = self.shutdown_rx.clone();
        loop {
            tokio::select! {
                _ = &mut deadline => return false,
                _ = shutdown_rx.wait_for(|stop| *stop) => return true,
                Some(event) = self.event_rx.recv() => {
                    // No radio: the frontend is closed, only departures
                    // can arrive here.
                    if let ClientEvent::Disconnected { client_id } = event {
                        self.clients.remove(&client_id);
                        self.emit(Event::Clients);
                    }
                }
                Some(query) = self.query_rx.recv() => self.answer(query, None),
            }
        }
    }

    async fn session(&mut self, mut io: RadioIo) -> SessionEnd {
        self.start_sync(&io, "connected");

        let mut shutdown_rx = self.shutdown_rx.clone();
        let mut tick = tokio::time::interval(TICK);
        let mut next_heartbeat = Instant::now() + HEARTBEAT_INTERVAL;
        let resync_every = Duration::from_secs(u64::from(self.config.resync_minutes) * 60);
        let mut next_periodic = (!resync_every.is_zero()).then(|| Instant::now() + resync_every);

        loop {
            let wakeup = self.next_wakeup();
            tokio::select! {
                frame = io.recv_rx.recv() => {
                    let Some(frame) = frame else {
                        return SessionEnd::RadioLost;
                    };
                    self.handle_radio(&io, frame).await;
                }
                Some(event) = self.event_rx.recv() => {
                    self.handle_client_event(&io, event).await;
                }
                Some(query) = self.query_rx.recv() => self.answer(query, Some(&io)),
                _ = sleep_until_some(wakeup) => {
                    self.pump_outbox(&io);
                    self.flush_echoes().await;
                }
                _ = tick.tick() => {
                    let now = Instant::now();
                    self.pending.retain(|_, p| now.duration_since(p.sent_at) < PENDING_TTL);

                    if let Some(sync) = &self.sync
                        && now.duration_since(sync.started_at) > SYNC_TIMEOUT
                    {
                        if self.cache.is_none() || !*self.radio_up_tx.borrow() {
                            tracing::error!("radio did not send its configuration");
                            return SessionEnd::RadioLost;
                        }
                        tracing::warn!("config resync timed out, keeping the previous one");
                        self.sync = None;
                        self.emit(Event::Radio);
                    }

                    if now >= next_heartbeat {
                        send_to_radio(&io, to_radio::PayloadVariant::Heartbeat(pb::Heartbeat::default()));
                        next_heartbeat = now + HEARTBEAT_INTERVAL;
                    }

                    if let Some(at) = next_periodic
                        && now >= at
                    {
                        self.resync_at.get_or_insert((now, "periodic"));
                        next_periodic = Some(now + resync_every);
                    }

                    if let Some((at, reason)) = self.resync_at
                        && now >= at
                        && self.sync.is_none()
                    {
                        self.resync_at = None;
                        self.start_sync(&io, reason);
                    }
                }
                _ = shutdown_rx.wait_for(|stop| *stop) => {
                    tracing::info!("shutdown signal received, stopping");
                    return SessionEnd::Shutdown;
                }
            }
        }
    }

    /// Ask the radio for its configuration and node database. Clients keep
    /// being served the previous copy until the new one is complete.
    fn start_sync(&mut self, io: &RadioIo, reason: &str) {
        let nonce = loop {
            let n: u32 = rand::random();
            if n != 0 && n != NONCE_ONLY_CONFIG && n != NONCE_ONLY_NODES {
                break n;
            }
        };
        tracing::info!(nonce, reason, "requesting configuration from radio");
        self.clock.stale = true;
        self.sync = Some(Sync {
            nonce,
            started_at: Instant::now(),
            history_seq: self.history.next_seq,
            cache: ConfigCache::default(),
        });
        send_to_radio(io, to_radio::PayloadVariant::WantConfigId(nonce));
        self.emit(Event::Radio);
    }

    // --- Radio → clients ---

    async fn handle_radio(&mut self, io: &RadioIo, frame: Vec<u8>) {
        let msg = match pb::FromRadio::decode(frame.as_slice()) {
            Ok(msg) => msg,
            Err(e) => {
                tracing::warn!(error = %e, len = frame.len(), "undecodable FromRadio, relaying as is");
                self.broadcast(None, &frame);
                return;
            }
        };

        use from_radio::PayloadVariant as V;
        match &msg.payload_variant {
            Some(V::ConfigCompleteId(nonce)) => self.finish_sync(*nonce),
            // Parts of a want_config answer: only ours, clients get the
            // cached copy. A newer firmware's unknown variant (None) during
            // our sync is most likely config too.
            Some(
                V::MyInfo(_)
                | V::NodeInfo(_)
                | V::Config(_)
                | V::ModuleConfig(_)
                | V::Channel(_)
                | V::Metadata(_)
                | V::FileInfo(_)
                | V::DeviceuiConfig(_),
            ) => match &mut self.sync {
                Some(sync) => sync.cache.push(frame, &msg),
                None => tracing::debug!("config item outside a sync, dropped"),
            },
            None if self.sync.is_some() => {
                if let Some(sync) = &mut self.sync {
                    sync.cache.push(frame, &msg);
                }
            }
            Some(V::Packet(p)) => self.handle_radio_packet(frame.clone(), p).await,
            Some(V::QueueStatus(q)) => self.handle_queue_status(io, &frame, q).await,
            // Notifications about a packet (duty cycle, traceroute limit...)
            // belong to whoever sent it.
            Some(V::ClientNotification(n)) => match n
                .reply_id
                .and_then(|id| self.pending.get(&id))
                .map(|p| p.client_id)
            {
                Some(client_id) => self.send_to(&client_id, frame),
                None => self.broadcast(None, &frame),
            },
            Some(V::Rebooted(_)) => {
                tracing::warn!("radio rebooted, reading its configuration again");
                self.broadcast(None, &frame);
                self.start_sync(io, "radio rebooted");
            }
            _ => self.broadcast(None, &frame),
        }
    }

    fn finish_sync(&mut self, nonce: u32) {
        let Some(sync) = self.sync.take_if(|s| s.nonce == nonce) else {
            tracing::debug!(nonce, "stale config_complete_id, ignored");
            return;
        };
        let owner = sync.cache.owner().unwrap_or_default();
        tracing::info!(
            my_node = format_args!("!{:08x}", sync.cache.my_node_num),
            name = owner.long_name,
            short_name = owner.short_name,
            nodes = sync.cache.nodes.len(),
            items = sync.cache.items.len(),
            "radio configuration cached"
        );
        let before = self.history.entries.len();
        self.history
            .retain_nodes(&sync.cache.nodes, sync.history_seq);
        if self.history.entries.len() < before {
            tracing::debug!(
                dropped = before - self.history.entries.len(),
                "history of nodes gone from the radio dropped"
            );
        }
        self.cache = Some(sync.cache);
        self.set_state(RadioState::Up);
        self.emit(Event::Radio);
        self.emit(Event::Nodes);
        self.up_since.get_or_insert_with(Instant::now);
        self.radio_up_tx.send_replace(true);
    }

    async fn handle_radio_packet(&mut self, frame: Vec<u8>, p: &pb::MeshPacket) {
        if !self.history.record(p, &frame) {
            tracing::trace!(id = p.id, "history replay of a known packet, dropped");
            return;
        }
        if let Some(cache) = &mut self.cache {
            cache.update_from_packet(p);
            self.emit(Event::Nodes);
        }
        // Clients got the live packet already; a new one gets the history.
        if is_firmware_replay(p) {
            tracing::trace!(id = p.id, "history replay with newer data, kept");
            return;
        }
        let ahead = |c: &ClockReads| c.read().map(|(_, ahead)| ahead);
        let before = ahead(&self.clock);
        self.clock.note(rx_time(p), chrono::Utc::now().timestamp());
        let moved = match (before, ahead(&self.clock)) {
            (Some(Some(was)), Some(Some(now))) => (now - was).abs() > 2,
            (was, now) => was != now,
        };
        if moved {
            self.emit(Event::Radio);
        }
        let my_node_num = self.cache.as_ref().map_or(0, |c| c.my_node_num);
        if let Some(seq) = self.traffic.heard(p, my_node_num) {
            self.emit(Event::Packet(seq));
        }

        let data = match &p.payload_variant {
            Some(mesh_packet::PayloadVariant::Decoded(data)) => Some(data),
            _ => None,
        };

        // ACKs and responses belong to whoever sent the request.
        if let Some(data) = data
            && data.request_id != 0
            && let Some(pending) = self.pending.get_mut(&data.request_id)
        {
            let (client_id, local_admin) = (pending.client_id, pending.local_admin);
            let error = routing_error(data);
            if let Some(error) = error {
                // Refused after all: the other clients must not see it.
                pending.echo = None;
                pending.echo_at = None;
                tracing::debug!(
                    client = %client_id,
                    request_id = format_args!("{:#010x}", data.request_id),
                    error = error.as_str_name(),
                    "radio NAK"
                );
            }
            if local_admin {
                self.schedule_resync(ADMIN_RESYNC_DELAY, "admin change");
                self.reboot_expected = Some((Instant::now(), "a settings change"));
            }
            tracing::debug!(
                client = %client_id,
                request_id = format_args!("{:#010x}", data.request_id),
                portnum = data.portnum,
                "reply routed to its requester"
            );
            self.send_to(&client_id, frame);
            if error == Some(pb::routing::Error::DutyCycleLimit) {
                self.duty_cycle_hit();
            }
            return;
        }

        if let Some(data) = data
            && is_text(data.portnum)
        {
            let text = String::from_utf8_lossy(&data.payload);
            self.store_and_broadcast(None, p, &text, frame).await;
        } else {
            self.broadcast(None, &frame);
        }
    }

    async fn handle_queue_status(&mut self, io: &RadioIo, frame: &[u8], q: &pb::QueueStatus) {
        self.outbox
            .radio_queue_status(q.free, q.maxlen, Instant::now());
        self.emit(Event::Radio);
        let Some(pending) = self.pending.get_mut(&q.mesh_packet_id) else {
            self.broadcast(None, frame);
            // Maybe the word that the radio's full TX queue freed up.
            self.pump_outbox(io);
            return;
        };
        let client_id = pending.client_id;
        let local_admin = pending.local_admin;
        // res is a meshtastic_Routing_Error: 0 means queued.
        if q.res == 0 {
            if pending.echo.is_some() {
                pending.echo_at = Some(Instant::now() + ECHO_GRACE);
            }
        } else {
            pending.echo = None;
        }
        self.send_to(&client_id, frame.to_vec());

        if q.res != 0 {
            tracing::debug!(id = q.mesh_packet_id, res = q.res, "radio refused packet");
            if q.res == pb::routing::Error::DutyCycleLimit as i32 {
                self.duty_cycle_hit();
            }
            return;
        }
        if local_admin {
            self.schedule_resync(ADMIN_RESYNC_DELAY, "admin change");
            self.reboot_expected = Some((Instant::now(), "a settings change"));
        }
        self.pump_outbox(io);
    }

    /// Echo the texts whose grace period is over to the other clients, as
    /// they would have seen them had they come over the air.
    async fn flush_echoes(&mut self) {
        let now = Instant::now();
        let mut due = Vec::new();
        for pending in self.pending.values_mut() {
            if let Some(at) = pending.echo_at.filter(|at| *at <= now) {
                pending.echo_at = None;
                if let Some(p) = pending.echo.take() {
                    due.push((at, pending.client_id, pending.port, p));
                }
            }
        }
        due.sort_by_key(|(at, ..)| *at);
        for (_, client_id, port, mut p) in due {
            let my_node_num = self.cache.as_ref().map_or(0, |c| c.my_node_num);
            if p.from == 0 {
                p.from = my_node_num;
            }
            p.rx_time = Some(chrono::Utc::now().timestamp() as u32);
            let text = match &p.payload_variant {
                Some(mesh_packet::PayloadVariant::Decoded(data)) => {
                    String::from_utf8_lossy(&data.payload).into_owned()
                }
                _ => String::new(),
            };
            let echo_frame = encode_from_radio(from_radio::PayloadVariant::Packet(p.clone()));
            tracing::debug!(id = p.id, "echoing text to the other clients");
            self.store_and_broadcast(Some((client_id, port)), &p, &text, echo_frame)
                .await;
        }
    }

    /// Store a text message and send it to every ready client but its
    /// sender; every client that saw it moves its cursor past it.
    async fn store_and_broadcast(
        &mut self,
        origin: Option<(ClientId, u16)>,
        p: &pb::MeshPacket,
        text: &str,
        frame: Vec<u8>,
    ) {
        let stored = self
            .store
            .insert_message(&NewMessage {
                from_node: p.from,
                to_node: p.to,
                channel: p.channel,
                packet_id: p.id,
                text,
                frame: &frame,
                origin_port: origin.map(|(_, port)| port),
            })
            .await;

        self.broadcast(origin.map(|(id, _)| id), &frame);

        match stored {
            Ok(id) => {
                self.emit(Event::Message(id));
                let mut ports: Vec<u16> = self
                    .clients
                    .values()
                    .filter(|c| c.ready)
                    .map(|c| c.port)
                    .collect();
                ports.sort_unstable();
                ports.dedup();
                for port in ports {
                    if let Err(e) = self.store.advance_client_cursor(port, id).await {
                        tracing::warn!(error = %e, port, "failed to advance client cursor");
                    }
                }
            }
            Err(e) => tracing::warn!(error = %e, "failed to store message"),
        }
    }

    // --- Clients → radio ---

    async fn handle_client_event(&mut self, io: &RadioIo, event: ClientEvent) {
        match event {
            ClientEvent::Connected {
                client_id,
                local_port,
                peer,
                tx,
            } => {
                self.clients.insert(
                    client_id,
                    Client {
                        tx,
                        port: local_port,
                        ready: false,
                        peer,
                        connected_at: chrono::Utc::now().timestamp(),
                    },
                );
                self.emit(Event::Clients);
            }
            ClientEvent::Disconnected { client_id } => {
                self.clients.remove(&client_id);
                self.emit(Event::Clients);
            }
            ClientEvent::Frame { client_id, payload } => {
                self.handle_client_frame(io, client_id, payload).await;
            }
        }
    }

    async fn handle_client_frame(&mut self, io: &RadioIo, client_id: ClientId, payload: Vec<u8>) {
        let msg = match pb::ToRadio::decode(payload.as_slice()) {
            Ok(msg) => msg,
            Err(e) => {
                tracing::warn!(client = %client_id, error = %e, "undecodable ToRadio, relaying as is");
                let _ = io.send_tx.send(payload);
                return;
            }
        };

        use to_radio::PayloadVariant as V;
        match msg.payload_variant {
            Some(V::WantConfigId(nonce)) => self.serve_config(client_id, nonce).await,
            Some(V::Packet(p)) => self.handle_client_packet(io, client_id, payload, p),
            // The proxy keeps the radio session alive on its own.
            Some(V::Heartbeat(_)) => {}
            Some(V::Disconnect(_)) => {
                tracing::info!(client = %client_id, "client said goodbye");
                // Dropping its sender closes the connection.
                self.clients.remove(&client_id);
                self.emit(Event::Clients);
            }
            _ => {
                let _ = io.send_tx.send(payload);
            }
        }
    }

    /// Answer a client's want_config from the cache, then hand it the
    /// messages it missed while away.
    async fn serve_config(&mut self, client_id: ClientId, nonce: u32) {
        let Some(cache) = &self.cache else {
            return;
        };
        let stream = cache.stream_for(nonce);
        let Some(client) = self.clients.get_mut(&client_id) else {
            return;
        };
        tracing::info!(client = %client_id, nonce, frames = stream.len(), "serving cached configuration");
        for frame in stream {
            let _ = client.tx.send(frame);
        }
        if nonce == NONCE_ONLY_CONFIG {
            // The node database comes next, in a second want_config.
            return;
        }
        if nonce != NONCE_ONLY_NODES {
            let history = self.history.frames();
            tracing::debug!(client = %client_id, packets = history.len(), "sending packet history");
            for frame in history {
                let _ = client.tx.send(frame);
            }
        }
        client.ready = true;
        let port = client.port;
        self.emit(Event::Clients);
        self.replay_missed(client_id, port).await;
    }

    async fn replay_missed(&mut self, client_id: ClientId, port: u16) {
        let result: Result<()> = async {
            let head = self.store.message_head().await?;
            let Some(cursor) = self.store.client_cursor(port).await? else {
                // Never seen: starts from now.
                tracing::info!(client = %client_id, port, "new client identity");
                return self.store.advance_client_cursor(port, head).await;
            };
            let missed = self.store.missed_frames(cursor, port).await?;
            if !missed.is_empty() {
                tracing::info!(client = %client_id, port, count = missed.len(), "replaying missed messages");
            }
            for (_, frame) in missed {
                self.send_to(&client_id, frame);
            }
            self.store.advance_client_cursor(port, head).await
        }
        .await;
        if let Err(e) = result {
            tracing::warn!(client = %client_id, error = %e, "failed to replay missed messages");
        }
    }

    fn handle_client_packet(
        &mut self,
        io: &RadioIo,
        client_id: ClientId,
        mut payload: Vec<u8>,
        mut p: pb::MeshPacket,
    ) {
        let Some(port) = self.clients.get(&client_id).map(|c| c.port) else {
            return;
        };

        // Responses are routed by packet id, so every packet needs one.
        if p.id == 0 {
            p.id = loop {
                let id: u32 = rand::random();
                if id != 0 && !self.pending.contains_key(&id) {
                    break id;
                }
            };
            payload = pb::ToRadio {
                payload_variant: Some(to_radio::PayloadVariant::Packet(p.clone())),
            }
            .encode_to_vec();
        }

        let my_node_num = self.cache.as_ref().map_or(0, |c| c.my_node_num);
        let (echo, local_admin) = match &p.payload_variant {
            Some(mesh_packet::PayloadVariant::Decoded(data)) => (
                is_text(data.portnum).then(|| p.clone()),
                data.portnum == pb::PortNum::AdminApp as i32
                    && (p.to == 0 || p.to == my_node_num)
                    && admin_changes_node(&data.payload),
            ),
            _ => (None, false),
        };

        if let Some(previous) = self.pending.insert(
            p.id,
            Pending {
                client_id,
                port,
                sent_at: Instant::now(),
                echo,
                echo_at: None,
                local_admin,
            },
        ) && previous.client_id != client_id
        {
            tracing::warn!(id = p.id, "packet id reused by another client");
        }
        if let Some(seq) = self.traffic.sent(&p, Origin::App { port }, my_node_num) {
            self.emit(Event::Packet(seq));
        }

        tracing::debug!(
            client = %client_id,
            id = format_args!("{:#010x}", p.id),
            to = format_args!("!{:08x}", p.to),
            portnum = portnum_of(&p),
            "packet from client"
        );
        self.outbox.push(Outgoing {
            id: p.id,
            portnum: portnum_of(&p),
            channel: p.channel,
            payload,
            queued_at: Instant::now(),
        });
        self.emit(Event::Radio);
        self.pump_outbox(io);
    }

    /// Hand the radio the client packets it will take now; give up on
    /// those that waited too long.
    fn pump_outbox(&mut self, io: &RadioIo) {
        let now = Instant::now();
        let waiting = self.outbox.len();
        for packet in self.outbox.expired(now) {
            tracing::warn!(
                id = format_args!("{:#010x}", packet.id),
                portnum = packet.portnum,
                "packet waited too long for the radio, dropped"
            );
            self.refuse(&packet, pb::routing::Error::RateLimitExceeded);
        }
        for packet in self.outbox.ready(now) {
            tracing::debug!(
                id = format_args!("{:#010x}", packet.id),
                portnum = packet.portnum,
                waited_ms = now.duration_since(packet.queued_at).as_millis() as u64,
                "packet to radio"
            );
            let _ = io.send_tx.send(packet.payload);
        }
        if self.outbox.len() != waiting {
            self.emit(Event::Radio);
        }
    }

    /// The radio is over its duty cycle: it will refuse everything for
    /// minutes, so refuse what is waiting right away.
    fn duty_cycle_hit(&mut self) {
        let waiting = self.outbox.drain();
        if !waiting.is_empty() {
            tracing::warn!(
                packets = waiting.len(),
                "radio over its duty cycle, refusing waiting packets"
            );
        }
        for packet in waiting {
            self.refuse(&packet, pb::routing::Error::DutyCycleLimit);
        }
    }

    /// Answer a packet that never reached the radio the way the radio
    /// refuses one: a QueueStatus and a routing NAK to its sender.
    fn refuse(&mut self, packet: &Outgoing, error: pb::routing::Error) {
        self.traffic.refused(packet.id, error.as_str_name());
        let Some(pending) = self.pending.remove(&packet.id) else {
            return;
        };
        let (free, maxlen) = self.outbox.radio_queue();
        self.send_to(
            &pending.client_id,
            encode_from_radio(from_radio::PayloadVariant::QueueStatus(pb::QueueStatus {
                res: error as i32,
                free,
                maxlen,
                mesh_packet_id: packet.id,
            })),
        );
        let my_node_num = self.cache.as_ref().map_or(0, |c| c.my_node_num);
        self.send_to(
            &pending.client_id,
            nak_frame(my_node_num, packet.id, packet.channel, error),
        );
    }

    fn next_wakeup(&self) -> Option<Instant> {
        let echo = self.pending.values().filter_map(|p| p.echo_at).min();
        match (self.outbox.next_wakeup(), echo) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    // --- Panel ---

    fn set_state(&mut self, state: RadioState) {
        if self.state != state {
            self.state = state;
            self.emit(Event::Radio);
        }
    }

    /// Tell the panel, if one listens, what changed.
    fn emit(&self, event: Event) {
        let _ = self.events.send(event);
    }

    /// Answer a question of the panel, or do what it asks if there is a
    /// radio session (`io`) to do it in. A panel that gave up waiting is no
    /// concern of the core's.
    fn answer(&mut self, query: Query, io: Option<&RadioIo>) {
        match query {
            Query::Command(command, reply) => {
                let done = match io {
                    Some(io) if self.state == RadioState::Up => self.command(io, command),
                    _ => Err(CommandError::RadioDown),
                };
                match &done {
                    Ok(()) => tracing::info!(?command, "panel command"),
                    Err(e) => tracing::warn!(?command, error = ?e, "panel command refused"),
                }
                let _ = reply.send(done);
            }
            Query::Radio(reply) => {
                let _ = reply.send(self.radio_view());
            }
            #[cfg(feature = "panel")]
            Query::Packets(filter, reply) => {
                let _ = reply.send(self.traffic.packets(&filter));
            }
            #[cfg(feature = "panel")]
            Query::Packet(seq, reply) => {
                let _ = reply.send(self.traffic.packet(seq));
            }
            #[cfg(feature = "panel")]
            Query::Stats(reply) => {
                let _ = reply.send(self.traffic.stats());
            }
            #[cfg(feature = "panel")]
            Query::Health(reply) => {
                let _ = reply.send(self.traffic.health_reports());
            }
            #[cfg(feature = "panel")]
            Query::Hours(reply) => {
                let _ = reply.send(self.traffic.hours_now());
            }
            #[cfg(feature = "panel")]
            Query::Config(reply) => {
                let config = self
                    .cache
                    .as_ref()
                    .map_or_else(RadioConfig::default, |cache| RadioConfig {
                        owner: cache.owner(),
                        items: cache.config().collect(),
                    });
                let _ = reply.send(config);
            }
            #[cfg(feature = "panel")]
            Query::Node(num, reply) => {
                let node = self
                    .cache
                    .as_ref()
                    .and_then(|c| c.nodes.get(&num))
                    .and_then(|frame| pb::FromRadio::decode(frame.as_slice()).ok())
                    .and_then(|msg| match msg.payload_variant {
                        Some(from_radio::PayloadVariant::NodeInfo(node)) => Some(node),
                        _ => None,
                    });
                let _ = reply.send((node, self.traffic.node(num)));
            }
            Query::Connections(reply) => {
                let mut connections: Vec<ConnectionView> = self
                    .clients
                    .iter()
                    .map(|(id, c)| ConnectionView {
                        id: id.get(),
                        port: c.port,
                        peer: c.peer,
                        connected_at: c.connected_at,
                        ready: c.ready,
                    })
                    .collect();
                connections.sort_by_key(|c| c.id);
                let _ = reply.send(connections);
            }
            Query::Nodes(reply) => {
                let nodes = self.cache.as_ref().map_or_else(Vec::new, |cache| {
                    cache
                        .items
                        .iter()
                        .filter_map(|item| match item {
                            Item::Node(num) => cache.nodes.get(num),
                            Item::Other(_) => None,
                        })
                        .filter_map(|frame| pb::FromRadio::decode(frame.as_slice()).ok())
                        .filter_map(|msg| match msg.payload_variant {
                            Some(from_radio::PayloadVariant::NodeInfo(node)) => {
                                let confirmed = !cache.unconfirmed.contains(&node.num);
                                Some((node, confirmed))
                            }
                            _ => None,
                        })
                        .collect()
                });
                let _ = reply.send(nodes);
            }
        }
    }

    fn command(&mut self, io: &RadioIo, command: Command) -> Result<(), CommandError> {
        use pb::admin_message::PayloadVariant as A;
        let my_node_num = self.cache.as_ref().map_or(0, |c| c.my_node_num);
        match command {
            Command::Resync => {
                self.schedule_resync(Duration::ZERO, "asked by the panel");
                return Ok(());
            }
            Command::SetTime => {
                self.clock.stale = true;
                self.send_admin(io, A::SetTimeOnly(chrono::Utc::now().timestamp() as u32))
            }
            Command::Reboot => {
                self.reboot_expected = Some((Instant::now(), "being told to"));
                self.send_admin(io, A::RebootSeconds(REBOOT_DELAY_SECS))
            }
            Command::RemoveNode(num) => {
                if num == my_node_num {
                    return Err(CommandError::OwnNode);
                }
                if !self
                    .cache
                    .as_ref()
                    .is_some_and(|c| c.nodes.contains_key(&num))
                {
                    return Err(CommandError::UnknownNode);
                }
                self.send_admin(io, A::RemoveByNodenum(num));
            }
            Command::ResetNodeDb => {
                self.reboot_expected = Some((Instant::now(), "its node database was emptied"));
                self.send_admin(io, A::NodedbReset(true))
            }
        }
        Ok(())
    }

    /// Send an admin message of the panel's own to the local node, through
    /// the outbox like any app's packet. Its answers go to nobody: no
    /// connection is the panel's.
    fn send_admin(&mut self, io: &RadioIo, admin: pb::admin_message::PayloadVariant) {
        let my_node_num = self.cache.as_ref().map_or(0, |c| c.my_node_num);
        let id = loop {
            let id: u32 = rand::random();
            if id != 0 && !self.pending.contains_key(&id) {
                break id;
            }
        };
        let payload = pb::AdminMessage {
            payload_variant: Some(admin),
            ..Default::default()
        }
        .encode_to_vec();
        let local_admin = admin_changes_node(&payload);
        let packet = pb::MeshPacket {
            to: my_node_num,
            id,
            payload_variant: Some(mesh_packet::PayloadVariant::Decoded(pb::Data {
                portnum: pb::PortNum::AdminApp as i32,
                payload,
                ..Default::default()
            })),
            ..Default::default()
        };
        self.pending.insert(
            id,
            Pending {
                client_id: ClientId::PANEL,
                port: 0,
                sent_at: Instant::now(),
                echo: None,
                echo_at: None,
                local_admin,
            },
        );
        if let Some(seq) = self.traffic.sent(&packet, Origin::Panel, my_node_num) {
            self.emit(Event::Packet(seq));
        }
        self.outbox.push(Outgoing {
            id,
            portnum: pb::PortNum::AdminApp as i32,
            channel: 0,
            payload: pb::ToRadio {
                payload_variant: Some(to_radio::PayloadVariant::Packet(packet)),
            }
            .encode_to_vec(),
            queued_at: Instant::now(),
        });
        self.emit(Event::Radio);
        self.pump_outbox(io);
    }

    fn radio_view(&self) -> RadioView {
        let up = self.state == RadioState::Up;
        let now = chrono::Utc::now().timestamp();
        let owner = self.cache.as_ref().and_then(ConfigCache::owner);
        let metadata = self.cache.as_ref().and_then(ConfigCache::metadata);
        let (queue_free, queue_max) = self.outbox.radio_queue();
        RadioView {
            backend: self.config.backend.to_string(),
            state: self.state,
            last_error: self.last_error.clone(),
            next_attempt: self.next_attempt,
            up_since: self
                .up_since
                .filter(|_| up)
                .map(|t| now - t.elapsed().as_secs() as i64),
            syncing: self.sync.is_some(),
            losses: self.losses,
            clock: self.clock.read(),
            my_node_num: self.cache.as_ref().map(|c| c.my_node_num),
            long_name: owner.as_ref().map(|u| u.long_name.clone()),
            short_name: owner.as_ref().map(|u| u.short_name.clone()),
            firmware: metadata.as_ref().map(|m| m.firmware_version.clone()),
            hw_model: metadata
                .as_ref()
                .and_then(|m| pb::HardwareModel::try_from(m.hw_model).ok())
                .map(|hw| hw.as_str_name().to_owned()),
            nodes: self.cache.as_ref().map_or(0, |c| c.nodes.len()),
            queue_free,
            queue_max,
            waiting: self.outbox.len(),
            channels: self
                .cache
                .as_ref()
                .map_or_else(Vec::new, ConfigCache::channels),
            region: self
                .cache
                .as_ref()
                .and_then(ConfigCache::lora)
                .map(|l| region_name(l.region)),
            preset: self
                .cache
                .as_ref()
                .and_then(ConfigCache::lora)
                .filter(|l| l.use_preset)
                .map(|l| camel(&preset_name(l.modem_preset))),
        }
    }

    // --- Helpers ---

    fn schedule_resync(&mut self, delay: Duration, reason: &'static str) {
        let at = Instant::now() + delay;
        if self.resync_at.is_none_or(|(current, _)| at < current) {
            self.resync_at = Some((at, reason));
        }
    }

    fn send_to(&self, client_id: &ClientId, frame: Vec<u8>) {
        if let Some(client) = self.clients.get(client_id) {
            let _ = client.tx.send(frame);
        }
    }

    /// Send to every client that finished its want_config, except one.
    fn broadcast(&self, except: Option<ClientId>, frame: &[u8]) {
        for (id, client) in &self.clients {
            if client.ready && Some(*id) != except {
                let _ = client.tx.send(frame.to_vec());
            }
        }
    }
}

/// Whether an admin message may change the node's config or node
/// database. Apps send bursts of queries when they connect; reading the
/// whole config back after each of them would be pointless. Anything not
/// known to be harmless counts as a change.
fn admin_changes_node(payload: &[u8]) -> bool {
    use pb::admin_message::PayloadVariant as A;
    !matches!(
        pb::AdminMessage::decode(payload).map(|m| m.payload_variant),
        Ok(Some(
            A::GetChannelRequest(_)
                | A::GetOwnerRequest(_)
                | A::GetConfigRequest(_)
                | A::GetModuleConfigRequest(_)
                | A::GetCannedMessageModuleMessagesRequest(_)
                | A::GetDeviceMetadataRequest(_)
                | A::GetRingtoneRequest(_)
                | A::GetDeviceConnectionStatusRequest(_)
                | A::GetNodeRemoteHardwarePinsRequest(_)
                | A::GetUiConfigRequest(_)
                | A::SetTimeOnly(_)
                | A::SendInputEvent(_)
                | A::KeyVerification(_)
                | A::BeginEditSettings(_)
        ))
    )
}

fn portnum_of(p: &pb::MeshPacket) -> i32 {
    match &p.payload_variant {
        Some(mesh_packet::PayloadVariant::Decoded(data)) => data.portnum,
        _ => -1,
    }
}

/// The error of a routing NAK, if the packet is one.
fn routing_error(data: &pb::Data) -> Option<pb::routing::Error> {
    if data.portnum != pb::PortNum::RoutingApp as i32 {
        return None;
    }
    match pb::Routing::decode(data.payload.as_slice()).ok()?.variant? {
        pb::routing::Variant::ErrorReason(e) => match pb::routing::Error::try_from(e) {
            Ok(pb::routing::Error::None) => None,
            Ok(error) => Some(error),
            // Unknown to us, but an error all the same.
            Err(_) => Some(pb::routing::Error::BadRequest),
        },
        _ => None,
    }
}

/// A routing NAK like the radio sends its client for a refused packet.
fn nak_frame(
    my_node_num: u32,
    request_id: u32,
    channel: u32,
    error: pb::routing::Error,
) -> Vec<u8> {
    let routing = pb::Routing {
        variant: Some(pb::routing::Variant::ErrorReason(error as i32)),
        ..Default::default()
    };
    encode_from_radio(from_radio::PayloadVariant::Packet(pb::MeshPacket {
        from: my_node_num,
        to: my_node_num,
        channel,
        id: rand::random::<u32>().max(1),
        rx_time: Some(chrono::Utc::now().timestamp() as u32),
        priority: pb::mesh_packet::Priority::Ack as i32,
        payload_variant: Some(mesh_packet::PayloadVariant::Decoded(pb::Data {
            portnum: pb::PortNum::RoutingApp as i32,
            payload: routing.encode_to_vec(),
            request_id,
            ..Default::default()
        })),
        ..Default::default()
    }))
}

async fn sleep_until_some(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

fn is_text(portnum: i32) -> bool {
    portnum == pb::PortNum::TextMessageApp as i32
}

fn encode_from_radio(variant: from_radio::PayloadVariant) -> Vec<u8> {
    pb::FromRadio {
        id: 0,
        payload_variant: Some(variant),
    }
    .encode_to_vec()
}

fn send_to_radio(io: &RadioIo, variant: to_radio::PayloadVariant) {
    let msg = pb::ToRadio {
        payload_variant: Some(variant),
    };
    let _ = io.send_tx.send(msg.encode_to_vec());
}

/// Purge the database at startup and once a day.
async fn maintenance_loop(
    store: Arc<Store>,
    retention: Retention,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    loop {
        match store.maintain(&retention).await {
            Ok(stats) => tracing::info!(
                messages = stats.messages,
                clients = stats.clients,
                hours = stats.hours,
                "database maintenance done"
            ),
            Err(e) => tracing::warn!(error = %e, "database maintenance failed"),
        }
        tokio::select! {
            _ = tokio::time::sleep(MAINTENANCE_INTERVAL) => {}
            _ = shutdown_rx.wait_for(|stop| *stop) => return,
        }
    }
}

/// Write the panel's hourly figures every few minutes, so a restart loses
/// only the last ones; the core writes them once more as it stops.
#[cfg(feature = "panel")]
async fn hours_loop(
    store: Arc<Store>,
    queries: mpsc::UnboundedSender<Query>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            _ = tokio::time::sleep(HOURS_SAVE_INTERVAL) => {}
            _ = shutdown_rx.wait_for(|stop| *stop) => return,
        }
        let (reply, answer) = oneshot::channel();
        if queries.send(Query::Hours(reply)).is_err() {
            return;
        }
        let Ok(hours) = answer.await else {
            continue;
        };
        if let Err(e) = store.save_hours(&hours).await {
            tracing::warn!(error = %e, "could not keep the hourly figures");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node_frame(num: u32, name: &str) -> (Vec<u8>, pb::FromRadio) {
        let msg = pb::FromRadio {
            id: 0,
            payload_variant: Some(from_radio::PayloadVariant::NodeInfo(pb::NodeInfo {
                num,
                user: Some(pb::User {
                    long_name: name.into(),
                    ..Default::default()
                }),
                ..Default::default()
            })),
        };
        (msg.encode_to_vec(), msg)
    }

    fn cache() -> ConfigCache {
        let mut cache = ConfigCache::default();
        let my_info = pb::FromRadio {
            id: 0,
            payload_variant: Some(from_radio::PayloadVariant::MyInfo(pb::MyNodeInfo {
                my_node_num: 1,
                ..Default::default()
            })),
        };
        cache.push(my_info.encode_to_vec(), &my_info);
        let (frame, msg) = node_frame(1, "me");
        cache.push(frame, &msg);
        let channel = pb::FromRadio {
            id: 0,
            payload_variant: Some(from_radio::PayloadVariant::Channel(pb::Channel::default())),
        };
        cache.push(channel.encode_to_vec(), &channel);
        let (frame, msg) = node_frame(2, "other");
        cache.push(frame, &msg);
        cache
    }

    fn variants(stream: &[Vec<u8>]) -> Vec<String> {
        stream
            .iter()
            .map(
                |f| match pb::FromRadio::decode(f.as_slice()).unwrap().payload_variant {
                    Some(from_radio::PayloadVariant::MyInfo(_)) => "my_info".into(),
                    Some(from_radio::PayloadVariant::NodeInfo(n)) => format!("node{}", n.num),
                    Some(from_radio::PayloadVariant::Channel(_)) => "channel".into(),
                    Some(from_radio::PayloadVariant::ConfigCompleteId(n)) => format!("complete{n}"),
                    _ => "other".into(),
                },
            )
            .collect()
    }

    #[test]
    fn stream_keeps_radio_order_and_client_nonce() {
        assert_eq!(
            variants(&cache().stream_for(7)),
            ["my_info", "node1", "channel", "node2", "complete7"]
        );
    }

    #[test]
    fn special_nonces_split_config_and_nodes() {
        assert_eq!(
            variants(&cache().stream_for(NONCE_ONLY_CONFIG)),
            ["my_info", "node1", "channel", "complete69420"]
        );
        assert_eq!(
            variants(&cache().stream_for(NONCE_ONLY_NODES)),
            ["node1", "node2", "complete69421"]
        );
    }

    #[test]
    fn packets_update_and_add_nodes() {
        let mut cache = cache();
        let user = pb::User {
            long_name: "renamed".into(),
            ..Default::default()
        };
        cache.update_from_packet(&pb::MeshPacket {
            from: 2,
            rx_time: Some(1000),
            hop_start: 3,
            hop_limit: 1,
            payload_variant: Some(mesh_packet::PayloadVariant::Decoded(pb::Data {
                portnum: pb::PortNum::NodeinfoApp as i32,
                payload: user.encode_to_vec(),
                ..Default::default()
            })),
            ..Default::default()
        });
        cache.update_from_packet(&pb::MeshPacket {
            from: 3,
            rx_time: Some(2000),
            ..Default::default()
        });

        let nodes: Vec<pb::NodeInfo> = cache
            .stream_for(7)
            .iter()
            .filter_map(
                |f| match pb::FromRadio::decode(f.as_slice()).unwrap().payload_variant {
                    Some(from_radio::PayloadVariant::NodeInfo(n)) => Some(n),
                    _ => None,
                },
            )
            .collect();
        assert_eq!(nodes.iter().map(|n| n.num).collect::<Vec<_>>(), [1, 2, 3]);
        assert_eq!(nodes[1].user.as_ref().unwrap().long_name, "renamed");
        assert_eq!(nodes[1].last_heard, 1000);
        assert_eq!(nodes[1].hops_away, Some(2));
        assert_eq!(nodes[2].last_heard, 2000);
        assert!(!cache.unconfirmed.contains(&2), "the radio has it");
        assert!(cache.unconfirmed.contains(&3), "only heard");
    }

    #[test]
    fn only_admin_changes_trigger_a_resync() {
        use pb::admin_message::PayloadVariant as A;
        let admin = |v| {
            pb::AdminMessage {
                payload_variant: Some(v),
                ..Default::default()
            }
            .encode_to_vec()
        };
        assert!(!admin_changes_node(&admin(A::GetConfigRequest(0))));
        assert!(!admin_changes_node(&admin(A::GetChannelRequest(1))));
        assert!(!admin_changes_node(&admin(A::SetTimeOnly(1_800_000_000))));
        assert!(admin_changes_node(&admin(A::SetOwner(pb::User::default()))));
        assert!(admin_changes_node(&admin(A::CommitEditSettings(true))));
        assert!(admin_changes_node(&admin(A::RemoveByNodenum(2))));
        // Unknown or unreadable: assume it changes something.
        assert!(admin_changes_node(&[0xFF, 0xFF]));
        assert!(admin_changes_node(&[]));
    }

    #[test]
    fn the_clock_is_the_most_ahead_of_the_last_packets() {
        let mut clock = ClockReads::default();
        assert_eq!(clock.read(), None);
        // Live, 30 s behind; then one it kept from before, stamped earlier.
        clock.note(1_000_000 - 30, 1_000_000);
        clock.note(1_000_000 - 900, 1_000_010);
        assert_eq!(clock.read(), Some((1_000_010, Some(-30))));
        // What is older than KEEP is forgotten.
        clock.note(1_000_700 - 40, 1_000_700);
        assert_eq!(clock.read(), Some((1_000_700, Some(-40))));
        // Set: the next packet starts afresh, even if behind what was.
        clock.stale = true;
        clock.note(1_000_800 - 1, 1_000_800);
        assert_eq!(clock.read(), Some((1_000_800, Some(-1))));
        // Stamped 0: no time it trusts, until a stamped one comes.
        clock.note(0, 1_000_900);
        assert_eq!(clock.read(), Some((1_000_900, None)));
        clock.note(1_000_950, 1_000_950);
        assert_eq!(clock.read(), Some((1_000_950, Some(0))));
    }

    #[test]
    fn backoff_doubles_up_to_max_and_resets() {
        let mut backoff = Backoff::new(Duration::from_secs(30));
        let delays: Vec<u64> = (0..5).map(|_| backoff.next_delay().as_secs()).collect();
        assert_eq!(delays, [5, 10, 20, 30, 30]);
        backoff.reset();
        assert_eq!(backoff.next_delay().as_secs(), 5);
        // A ceiling below the minimum wins.
        assert_eq!(
            Backoff::new(Duration::from_secs(2)).next_delay().as_secs(),
            2
        );
    }

    #[test]
    fn old_packets_do_not_rewind_nodes() {
        let mut cache = cache();
        let fresh = pb::MeshPacket {
            from: 2,
            rx_time: Some(5000),
            ..Default::default()
        };
        cache.update_from_packet(&fresh);
        cache.update_from_packet(&pb::MeshPacket {
            rx_time: Some(100),
            ..fresh
        });
        let node = cache
            .nodes
            .get(&2)
            .and_then(|f| pb::FromRadio::decode(f.as_slice()).ok())
            .and_then(|m| match m.payload_variant {
                Some(from_radio::PayloadVariant::NodeInfo(n)) => Some(n),
                _ => None,
            })
            .unwrap();
        assert_eq!(node.last_heard, 5000);
    }

    fn telemetry(
        from: u32,
        id: u32,
        rx_time: u32,
        variant: pb::telemetry::Variant,
    ) -> pb::MeshPacket {
        pb::MeshPacket {
            from,
            id,
            rx_time: Some(rx_time),
            payload_variant: Some(mesh_packet::PayloadVariant::Decoded(pb::Data {
                portnum: pb::PortNum::TelemetryApp as i32,
                payload: pb::Telemetry {
                    time: rx_time,
                    variant: Some(variant),
                }
                .encode_to_vec(),
                ..Default::default()
            })),
            ..Default::default()
        }
    }

    #[test]
    fn history_keeps_last_per_node_and_metrics() {
        let device = || pb::telemetry::Variant::DeviceMetrics(pb::DeviceMetrics::default());
        let env = || pb::telemetry::Variant::EnvironmentMetrics(pb::EnvironmentMetrics::default());
        let mut history = History::default();

        assert!(history.record(&telemetry(2, 10, 300, device()), b"dev2"));
        assert!(history.record(&telemetry(2, 11, 100, env()), b"env2"));
        assert!(history.record(&telemetry(3, 12, 200, device()), b"dev3"));
        // Newer device metrics of node 2 replace the old ones.
        assert!(history.record(&telemetry(2, 13, 400, device()), b"dev2b"));
        // The radio replaying what we hold, or something older: dropped.
        assert!(!history.record(&telemetry(2, 13, 400, device()), b"dev2b"));
        assert!(!history.record(&telemetry(2, 10, 300, device()), b"dev2"));
        // Not a history port: always new.
        let text = pb::MeshPacket {
            from: 2,
            id: 14,
            payload_variant: Some(mesh_packet::PayloadVariant::Decoded(pb::Data {
                portnum: pb::PortNum::TextMessageApp as i32,
                ..Default::default()
            })),
            ..Default::default()
        };
        assert!(history.record(&text, b"text"));
        assert!(history.record(&text, b"text"));

        assert_eq!(
            history.frames(),
            [b"env2".to_vec(), b"dev3".to_vec(), b"dev2b".to_vec()]
        );
    }

    #[test]
    fn history_follows_the_radio_node_list() {
        let device = || pb::telemetry::Variant::DeviceMetrics(pb::DeviceMetrics::default());
        let mut history = History::default();
        history.record(&telemetry(2, 10, 100, device()), b"dev2");
        history.record(&telemetry(3, 11, 200, device()), b"dev3");
        let since = history.next_seq;
        // Node 4 heard while the radio was sending its node list.
        history.record(&telemetry(4, 12, 300, device()), b"dev4");

        // Node 3 was removed from the radio.
        let nodes = HashMap::from([(2, Vec::new())]);
        history.retain_nodes(&nodes, since);
        assert_eq!(history.frames(), [b"dev2".to_vec(), b"dev4".to_vec()]);
    }

    #[test]
    fn firmware_replay_recognised_by_its_id() {
        // Captured from a firmware 2.8.2 replay after a resync.
        let (node, rx_time) = (0xc9ab_0a0d, 1_795_106_727);
        let dev = pb::telemetry::Variant::DeviceMetrics(pb::DeviceMetrics::default());
        let env = pb::telemetry::Variant::EnvironmentMetrics(pb::EnvironmentMetrics::default());
        let device = telemetry(node, 0xdb88_8466, rx_time, dev.clone());
        assert!(is_firmware_replay(&device));
        let environment = telemetry(node, 0xdb88_8467, rx_time, env);
        assert!(is_firmware_replay(&environment));
        let position = pb::MeshPacket {
            from: node,
            id: 0xdb88_8467,
            rx_time: Some(rx_time),
            payload_variant: Some(mesh_packet::PayloadVariant::Decoded(pb::Data {
                portnum: pb::PortNum::PositionApp as i32,
                ..Default::default()
            })),
            ..Default::default()
        };
        assert!(is_firmware_replay(&position));
        // Live traffic carries a random id.
        let live = telemetry(node, 0xdb88_8467, rx_time, dev);
        assert!(!is_firmware_replay(&live));
        assert!(!is_firmware_replay(&pb::MeshPacket {
            id: 0x1234_5678,
            ..position
        }));
    }
}
