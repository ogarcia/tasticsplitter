//! What went through the splitter, for the panel: the last packets heard
//! from the radio or sent by the apps and the panel, counters since the
//! start, the radio's own health reports, traceroute answers and who
//! hears whom. All in memory, gone on a restart, but for the hourly
//! figures, which the core also keeps in the database and starts from.
//! Kept only in a build with the panel: without it the core records
//! nothing.

#[cfg(feature = "panel")]
pub use imp::*;
#[cfg(not(feature = "panel"))]
pub use stub::*;

/// Who a packet is from, as far as the splitter goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "panel", derive(serde::Serialize, utoipa::ToSchema))]
#[cfg_attr(feature = "panel", serde(tag = "kind", rename_all = "snake_case"))]
#[cfg_attr(not(feature = "panel"), allow(dead_code))]
pub enum Origin {
    /// Heard from the mesh.
    Mesh,
    /// The radio itself said it: its own telemetry, an implicit ACK...
    Local,
    /// Sent by the app on this frontend port.
    App { port: u16 },
    /// Sent by the panel (its radio commands).
    Panel,
}

#[cfg(not(feature = "panel"))]
mod stub {
    use crate::proto as pb;

    use super::Origin;

    /// Records nothing: there is no panel to show it.
    #[derive(Default)]
    pub struct Traffic;

    impl Traffic {
        pub fn new() -> Self {
            Self
        }

        #[inline]
        pub fn heard(&mut self, _: &pb::MeshPacket, _: u32) -> Option<u64> {
            None
        }

        #[inline]
        pub fn sent(&mut self, _: &pb::MeshPacket, _: Origin, _: u32) -> Option<u64> {
            None
        }

        #[inline]
        pub fn refused(&mut self, _: u32, _: &str) {}
    }
}

#[cfg(feature = "panel")]
mod imp {
    use std::collections::{BTreeMap, HashMap, VecDeque};

    use crate::proto::{self as pb, PortNum, mesh_packet};
    use prost::Message;
    use serde::Serialize;
    use utoipa::ToSchema;

    use super::Origin;
    pub use crate::store::HourRow;
    use crate::summary;

    /// Packets the log keeps.
    pub const LOG_MAX: usize = 2000;
    /// Health reports of the radio kept: a day's worth at its usual pace.
    const HEALTH_MAX: usize = 500;
    const TRACEROUTES_MAX: usize = 100;
    /// Nodes the counters keep apart; the least heard go first.
    const NODES_MAX: usize = 1000;
    /// Hours the histogram covers.
    const HOURS: i64 = 24;

    #[derive(Debug, Clone, Serialize, ToSchema)]
    pub struct Packet {
        /// Its place in the log: grows by one with every packet.
        pub seq: u64,
        /// Unix time in milliseconds the splitter saw it at.
        pub at: i64,
        pub origin: Origin,
        pub id: u32,
        pub from: u32,
        pub to: u32,
        /// Index of the channel it went on.
        pub channel: u32,
        /// Its port, `TEXT_MESSAGE`, `POSITION`...; `null` if the radio
        /// could not decrypt it.
        pub port: Option<String>,
        pub summary: String,
        /// Bytes of payload.
        pub size: usize,
        pub snr: Option<f32>,
        pub rssi: Option<i32>,
        /// Hops it took to get here, when the sender says (2.3 on).
        pub hops: Option<u32>,
        /// Hops it was allowed to take.
        pub hop_start: Option<u32>,
        pub via_mqtt: bool,
        pub want_ack: bool,
        /// Encrypted for its destination's key, not the channel's.
        pub pki: bool,
        /// Last byte of the node that relayed it to the radio.
        pub relay: Option<u8>,
        /// The packet it answers.
        pub request_id: Option<u32>,
        /// What became of a packet the apps or the panel sent: `ACK`,
        /// `NAK <reason>` or `refused <reason>`, when known.
        pub outcome: Option<String>,
        /// The packet as it went, for the inspector.
        #[serde(skip)]
        pub raw: pb::MeshPacket,
    }

    #[derive(Debug, Clone, Default, Serialize, ToSchema)]
    pub struct Counts {
        /// Heard from the mesh.
        pub heard: u64,
        /// Said by the radio itself.
        pub local: u64,
        /// Sent by the apps.
        pub apps: u64,
        /// Sent by the panel.
        pub panel: u64,
        /// Bytes of payload heard (mesh and local).
        pub bytes_in: u64,
        /// Bytes of payload sent (apps and panel).
        pub bytes_out: u64,
    }

    #[derive(Debug, Clone, Default, Serialize, ToSchema)]
    pub struct Hour {
        /// Unix time the hour starts at.
        pub start: i64,
        pub heard: u32,
        pub sent: u32,
        /// The radio's health over the hour, for the database's figures.
        #[serde(skip)]
        pub battery: Mean,
        #[serde(skip)]
        pub util: Mean,
        #[serde(skip)]
        pub air: Mean,
    }

    /// A sum and how many went into it.
    #[derive(Debug, Clone, Copy, Default)]
    pub struct Mean {
        pub sum: f64,
        pub n: i64,
    }

    impl Mean {
        fn add(&mut self, v: Option<f32>) {
            if let Some(v) = v.filter(|v| v.is_finite()) {
                self.sum += f64::from(v);
                self.n += 1;
            }
        }
    }

    impl Hour {
        fn row(&self) -> HourRow {
            HourRow {
                start: self.start,
                heard: i64::from(self.heard),
                sent: i64::from(self.sent),
                battery_sum: self.battery.sum,
                battery_n: self.battery.n,
                util_sum: self.util.sum,
                util_n: self.util.n,
                air_sum: self.air.sum,
                air_n: self.air.n,
            }
        }

        fn from_row(r: &HourRow) -> Self {
            Self {
                start: r.start,
                heard: u32::try_from(r.heard).unwrap_or(u32::MAX),
                sent: u32::try_from(r.sent).unwrap_or(u32::MAX),
                battery: Mean {
                    sum: r.battery_sum,
                    n: r.battery_n,
                },
                util: Mean {
                    sum: r.util_sum,
                    n: r.util_n,
                },
                air: Mean {
                    sum: r.air_sum,
                    n: r.air_n,
                },
            }
        }
    }

    #[derive(Debug, Clone, Default, Serialize, ToSchema)]
    pub struct PortCount {
        pub port: String,
        pub heard: u64,
        pub sent: u64,
        pub bytes: u64,
    }

    #[derive(Debug, Clone, Default, Serialize, ToSchema)]
    pub struct ChannelCount {
        pub channel: u32,
        pub heard: u64,
        pub sent: u64,
    }

    #[derive(Debug, Clone, Default, Serialize, ToSchema)]
    pub struct NodeCount {
        pub num: u32,
        pub packets: u64,
        /// Unix time in milliseconds it was last heard at.
        pub last_at: i64,
        pub last_snr: Option<f32>,
        pub last_rssi: Option<i32>,
        pub last_hops: Option<u32>,
        /// Of its packets, how many came through MQTT.
        pub via_mqtt: u64,
    }

    #[derive(Debug, Clone, Default, Serialize, ToSchema)]
    pub struct AppCount {
        /// Its frontend port; 0 for the panel.
        pub port: u16,
        pub sent: u64,
        pub acked: u64,
        pub naks: u64,
        /// Refused by the splitter before reaching the radio.
        pub refused: u64,
    }

    #[derive(Debug, Clone, Serialize, ToSchema)]
    pub struct Reason {
        pub reason: String,
        pub count: u64,
    }

    #[derive(Debug, Clone, Default, Serialize, ToSchema)]
    pub struct Signal {
        /// Packets heard straight from their sender (no hops), the only
        /// ones whose SNR and RSSI say how the sender is heard.
        pub direct: u64,
        pub snr_min: Option<f32>,
        pub snr_avg: Option<f32>,
        pub snr_max: Option<f32>,
        pub rssi_min: Option<i32>,
        pub rssi_avg: Option<f32>,
        pub rssi_max: Option<i32>,
    }

    /// Counters since the splitter started.
    #[derive(Debug, Clone, Serialize, ToSchema)]
    pub struct Stats {
        /// Unix time counting started at.
        pub since: i64,
        pub counts: Counts,
        /// The last 24 hours, oldest first; those before the start as the
        /// database kept them.
        pub hourly: Vec<Hour>,
        /// Most used first.
        pub ports: Vec<PortCount>,
        pub channels: Vec<ChannelCount>,
        /// Heard from the mesh: most heard first, 50 at most.
        pub nodes: Vec<NodeCount>,
        /// Distinct nodes heard from.
        pub nodes_heard: usize,
        /// Packets heard by hops taken: index 0 is direct.
        pub hops: Vec<u64>,
        /// Packets whose hops are not known.
        pub hops_unknown: u64,
        pub via_mqtt: u64,
        /// Addressed to the radio.
        pub direct: u64,
        pub broadcast: u64,
        /// The radio could not decrypt them.
        pub encrypted: u64,
        pub pki: u64,
        pub signal: Signal,
        /// ACKs heard, for anybody.
        pub acks: u64,
        /// NAKs heard, by reason.
        pub naks: Vec<Reason>,
        /// Packets the splitter refused itself, by reason.
        pub refused: Vec<Reason>,
        /// What each app and the panel sent and what became of it.
        pub apps: Vec<AppCount>,
    }

    /// A health report of the radio about itself.
    #[derive(Debug, Clone, Serialize, ToSchema)]
    pub struct LocalStatsSample {
        /// Unix time in milliseconds.
        pub at: i64,
        pub uptime: u32,
        pub channel_utilization: f32,
        pub air_util_tx: f32,
        pub rx: u32,
        pub rx_bad: u32,
        pub rx_dupe: u32,
        pub tx: u32,
        pub tx_relay: u32,
        pub tx_relay_canceled: u32,
        pub tx_dropped: u32,
        pub online_nodes: u32,
        pub total_nodes: u32,
        /// dBm; `null` if the radio does not measure it.
        pub noise_floor: Option<i32>,
        pub heap_free: u32,
        pub heap_total: u32,
    }

    /// The radio's own device metrics.
    #[derive(Debug, Clone, Serialize, ToSchema)]
    pub struct DeviceSample {
        /// Unix time in milliseconds.
        pub at: i64,
        /// Percent; 101 means powered.
        pub battery: Option<u32>,
        pub voltage: Option<f32>,
        pub channel_utilization: Option<f32>,
        pub air_util_tx: Option<f32>,
        pub uptime: Option<u32>,
    }

    #[derive(Debug, Clone, Default, Serialize, ToSchema)]
    pub struct Health {
        /// Oldest first.
        pub local_stats: Vec<LocalStatsSample>,
        pub device: Vec<DeviceSample>,
    }

    #[derive(Debug, Clone, Serialize, ToSchema)]
    pub struct Hop {
        /// `null` for a node that did not say who it is.
        pub num: Option<u32>,
        /// SNR it heard the previous one at, in dB.
        pub snr: Option<f32>,
    }

    /// A traceroute the radio got: the answer to one asked through it, or
    /// somebody else's asking it, with the way it came.
    #[derive(Debug, Clone, Serialize, ToSchema)]
    pub struct Traceroute {
        /// Unix time in milliseconds.
        pub at: i64,
        /// `answer` (to one asked through the splitter) or `request` (of
        /// somebody tracing the radio: only the way there is known).
        pub kind: TraceKind,
        /// Packet it answers; 0 for a request.
        pub request_id: u32,
        /// Who asked.
        pub from: u32,
        /// Who was asked.
        pub to: u32,
        /// From the one who asked to the one asked.
        pub towards: Vec<Hop>,
        /// From the one asked back, as far as it got.
        pub back: Vec<Hop>,
        /// Whether the way back reached the one who asked.
        pub back_complete: bool,
        pub via_mqtt: bool,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
    #[serde(rename_all = "snake_case")]
    pub enum TraceKind {
        Answer,
        Request,
    }

    /// What the splitter heard of one node since it started.
    #[derive(Debug, Clone, Default)]
    pub struct NodeTraffic {
        pub count: Option<NodeCount>,
        /// Its last report of each kind, with when (Unix ms): newest first.
        pub telemetry: Vec<(i64, pb::Telemetry)>,
        /// Traceroutes it is in, newest first.
        pub traceroutes: Vec<Traceroute>,
    }

    /// Which packets of the log to give.
    #[derive(Debug, Clone, Default)]
    pub struct Filter {
        pub before: Option<u64>,
        pub after: Option<u64>,
        pub limit: usize,
        pub port: Option<String>,
        pub node: Option<u32>,
        /// Not what this node sent: our own radio's, to see the others.
        pub not_from: Option<u32>,
        pub origin: Option<String>,
        pub channel: Option<u32>,
    }

    #[derive(Default)]
    struct SignalSums {
        direct: u64,
        snr_sum: f64,
        snr_min: Option<f32>,
        snr_max: Option<f32>,
        rssi_n: u64,
        rssi_sum: f64,
        rssi_min: Option<i32>,
        rssi_max: Option<i32>,
    }

    #[derive(Default)]
    pub struct Traffic {
        started: i64,
        seq: u64,
        log: VecDeque<Packet>,
        counts: Counts,
        hourly: VecDeque<Hour>,
        ports: BTreeMap<String, PortCount>,
        channels: BTreeMap<u32, ChannelCount>,
        nodes: HashMap<u32, NodeCount>,
        hops: [u64; 8],
        hops_unknown: u64,
        via_mqtt: u64,
        direct: u64,
        broadcast: u64,
        encrypted: u64,
        pki: u64,
        signal: SignalSums,
        acks: u64,
        naks: BTreeMap<String, u64>,
        refused: BTreeMap<String, u64>,
        apps: BTreeMap<u16, AppCount>,
        local_stats: VecDeque<LocalStatsSample>,
        device: VecDeque<DeviceSample>,
        traceroutes: VecDeque<Traceroute>,
        /// Each node's last telemetry of each kind, with when.
        telemetry: HashMap<u32, BTreeMap<&'static str, (i64, pb::Telemetry)>>,
    }

    fn now_ms() -> i64 {
        chrono::Utc::now().timestamp_millis()
    }

    fn push_capped<T>(ring: &mut VecDeque<T>, item: T, max: usize) {
        if ring.len() == max {
            ring.pop_front();
        }
        ring.push_back(item);
    }

    fn decoded(p: &pb::MeshPacket) -> Option<&pb::Data> {
        match &p.payload_variant {
            Some(mesh_packet::PayloadVariant::Decoded(data)) => Some(data),
            _ => None,
        }
    }

    fn app_port(origin: Origin) -> Option<u16> {
        match origin {
            Origin::App { port } => Some(port),
            Origin::Panel => Some(0),
            Origin::Mesh | Origin::Local => None,
        }
    }

    fn reasons(map: &BTreeMap<String, u64>) -> Vec<Reason> {
        let mut v: Vec<Reason> = map
            .iter()
            .map(|(reason, count)| Reason {
                reason: reason.clone(),
                count: *count,
            })
            .collect();
        v.sort_by_key(|r| std::cmp::Reverse(r.count));
        v
    }

    impl Traffic {
        pub fn new() -> Self {
            Self {
                started: chrono::Utc::now().timestamp(),
                ..Default::default()
            }
        }

        /// A packet the radio handed over. Returns its place in the log.
        pub fn heard(&mut self, p: &pb::MeshPacket, my_node_num: u32) -> Option<u64> {
            Some(self.heard_at(p, my_node_num, now_ms()))
        }

        /// A packet an app or the panel sent. Returns its place in the log.
        pub fn sent(
            &mut self,
            p: &pb::MeshPacket,
            origin: Origin,
            my_node_num: u32,
        ) -> Option<u64> {
            Some(self.sent_at(p, origin, my_node_num, now_ms()))
        }

        /// The splitter refused a packet it had logged as sent.
        pub fn refused(&mut self, id: u32, reason: &str) {
            *self.refused.entry(reason.to_owned()).or_default() += 1;
            if let Some(port) = self.settle(id, format!("refused {reason}")) {
                self.apps.entry(port).or_default().refused += 1;
            }
        }

        fn record(&mut self, p: &pb::MeshPacket, origin: Origin, my_node_num: u32, at: i64) -> u64 {
            self.seq += 1;
            let data = decoded(p);
            let mesh = matches!(origin, Origin::Mesh | Origin::Local);
            let packet = Packet {
                seq: self.seq,
                at,
                origin,
                id: p.id,
                from: if p.from == 0 { my_node_num } else { p.from },
                to: p.to,
                channel: p.channel,
                port: data.map(|d| summary::port_name(d.portnum)),
                summary: match (data, &p.payload_variant) {
                    (Some(d), _) => summary::summary(d),
                    (None, Some(mesh_packet::PayloadVariant::Encrypted(bytes))) => {
                        format!("encrypted · {} bytes", bytes.len())
                    }
                    (None, _) => "empty".to_owned(),
                },
                size: match &p.payload_variant {
                    Some(mesh_packet::PayloadVariant::Decoded(d)) => d.payload.len(),
                    Some(mesh_packet::PayloadVariant::Encrypted(b)) => b.len(),
                    None => 0,
                },
                snr: (mesh && p.rx_snr != 0.0).then_some(p.rx_snr),
                rssi: p.rx_rssi.filter(|r| mesh && *r != 0),
                hops: if mesh { summary::hops(p) } else { None },
                hop_start: (p.hop_start > 0).then_some(p.hop_start),
                via_mqtt: p.via_mqtt,
                want_ack: p.want_ack,
                pki: p.pki_encrypted,
                relay: (mesh && p.relay_node != 0).then_some((p.relay_node & 0xff) as u8),
                request_id: data.map(|d| d.request_id).filter(|id| *id != 0),
                outcome: None,
                raw: p.clone(),
            };

            // Counters.
            let port_key = packet
                .port
                .clone()
                .unwrap_or_else(|| "ENCRYPTED".to_owned());
            let port = self
                .ports
                .entry(port_key.clone())
                .or_insert_with(|| PortCount {
                    port: port_key,
                    ..Default::default()
                });
            let channel = self
                .channels
                .entry(p.channel)
                .or_insert_with(|| ChannelCount {
                    channel: p.channel,
                    ..Default::default()
                });
            port.bytes += packet.size as u64;
            if mesh {
                port.heard += 1;
                channel.heard += 1;
                self.counts.bytes_in += packet.size as u64;
            } else {
                port.sent += 1;
                channel.sent += 1;
                self.counts.bytes_out += packet.size as u64;
            }
            match origin {
                Origin::Mesh => self.counts.heard += 1,
                Origin::Local => self.counts.local += 1,
                Origin::App { .. } => self.counts.apps += 1,
                Origin::Panel => self.counts.panel += 1,
            }
            if let Some(app) = app_port(origin) {
                let count = self.apps.entry(app).or_insert_with(|| AppCount {
                    port: app,
                    ..Default::default()
                });
                count.sent += 1;
            }
            self.count_hour(at / 1000, mesh);

            if origin == Origin::Mesh {
                self.count_heard(&packet);
            }

            push_capped(&mut self.log, packet, LOG_MAX);
            self.seq
        }

        /// The hour `now` (unix time) falls in, begun if it was not.
        fn hour(&mut self, now: i64) -> &mut Hour {
            let start = now - now.rem_euclid(3600);
            if self.hourly.back().is_none_or(|h| h.start < start) {
                push_capped(
                    &mut self.hourly,
                    Hour {
                        start,
                        ..Default::default()
                    },
                    HOURS as usize,
                );
            }
            // A clock gone back counts in the last hour there is.
            self.hourly.back_mut().expect("an hour was just begun")
        }

        fn count_hour(&mut self, now: i64, heard: bool) {
            let hour = self.hour(now);
            if heard {
                hour.heard += 1;
            } else {
                hour.sent += 1;
            }
        }

        /// The hours the database kept, to go on from them after a
        /// restart: the last day's, oldest first.
        pub fn seed(&mut self, rows: &[HourRow]) {
            self.seed_at(rows, chrono::Utc::now().timestamp());
        }

        fn seed_at(&mut self, rows: &[HourRow], now: i64) {
            let this_hour = now - now.rem_euclid(3600);
            let from = this_hour - (HOURS - 1) * 3600;
            let mut hours: Vec<Hour> = rows
                .iter()
                .filter(|r| r.start >= from && r.start <= this_hour && r.start % 3600 == 0)
                .map(Hour::from_row)
                .collect();
            hours.sort_by_key(|h| h.start);
            self.hourly = hours.into();
        }

        /// This hour and the one before, as they are now, for the database;
        /// this hour is begun if it was not, to say the splitter ran in it.
        pub fn hours_now(&mut self) -> Vec<HourRow> {
            self.hours_now_at(chrono::Utc::now().timestamp())
        }

        fn hours_now_at(&mut self, now: i64) -> Vec<HourRow> {
            let start = self.hour(now).start;
            self.hourly
                .iter()
                .filter(|h| h.start >= start - 3600)
                .map(Hour::row)
                .collect()
        }

        fn count_heard(&mut self, packet: &Packet) {
            match packet.hops {
                Some(h) => self.hops[(h as usize).min(self.hops.len() - 1)] += 1,
                None => self.hops_unknown += 1,
            }
            self.via_mqtt += u64::from(packet.via_mqtt);
            self.pki += u64::from(packet.pki);
            self.encrypted += u64::from(packet.port.is_none());
            if packet.to == u32::MAX {
                self.broadcast += 1;
            } else {
                self.direct += 1;
            }
            if packet.hops == Some(0) && !packet.via_mqtt {
                let s = &mut self.signal;
                s.direct += 1;
                if let Some(snr) = packet.snr {
                    s.snr_sum += f64::from(snr);
                    s.snr_min = Some(s.snr_min.map_or(snr, |m| m.min(snr)));
                    s.snr_max = Some(s.snr_max.map_or(snr, |m| m.max(snr)));
                }
                if let Some(rssi) = packet.rssi {
                    s.rssi_n += 1;
                    s.rssi_sum += f64::from(rssi);
                    s.rssi_min = Some(s.rssi_min.map_or(rssi, |m| m.min(rssi)));
                    s.rssi_max = Some(s.rssi_max.map_or(rssi, |m| m.max(rssi)));
                }
            }

            if self.nodes.len() >= NODES_MAX && !self.nodes.contains_key(&packet.from) {
                // Room for the newcomer: forget the least heard.
                if let Some(least) = self
                    .nodes
                    .values()
                    .min_by_key(|n| (n.packets, n.last_at))
                    .map(|n| n.num)
                {
                    self.nodes.remove(&least);
                }
            }
            let node = self.nodes.entry(packet.from).or_insert_with(|| NodeCount {
                num: packet.from,
                ..Default::default()
            });
            node.packets += 1;
            node.last_at = packet.at;
            node.via_mqtt += u64::from(packet.via_mqtt);
            // Through MQTT there is no radio signal to speak of.
            if !packet.via_mqtt {
                node.last_snr = packet.snr.or(node.last_snr);
                node.last_rssi = packet.rssi.or(node.last_rssi);
            }
            node.last_hops = packet.hops.or(node.last_hops);
        }

        /// Write down what became of a packet the apps or the panel sent;
        /// the first word stands. Returns the port of who sent it.
        fn settle(&mut self, id: u32, outcome: String) -> Option<u16> {
            let packet = self
                .log
                .iter_mut()
                .rev()
                .find(|p| p.id == id && app_port(p.origin).is_some())?;
            if packet.outcome.is_some() {
                return None;
            }
            packet.outcome = Some(outcome);
            app_port(packet.origin)
        }

        pub fn heard_at(&mut self, p: &pb::MeshPacket, my_node_num: u32, at: i64) -> u64 {
            let origin = if p.from == my_node_num && my_node_num != 0 {
                Origin::Local
            } else {
                Origin::Mesh
            };
            let seq = self.record(p, origin, my_node_num, at);
            let Some(data) = decoded(p) else {
                return seq;
            };
            match PortNum::try_from(data.portnum) {
                Ok(PortNum::RoutingApp) => self.routing(data),
                Ok(PortNum::TelemetryApp) => {
                    if let Ok(t) = pb::Telemetry::decode(data.payload.as_slice()) {
                        if self.telemetry.len() >= NODES_MAX
                            && !self.telemetry.contains_key(&p.from)
                        {
                            // Room for the newcomer: forget the one heard longest ago.
                            if let Some(oldest) = self
                                .telemetry
                                .iter()
                                .min_by_key(|(_, kinds)| kinds.values().map(|(at, _)| *at).max())
                                .map(|(num, _)| *num)
                            {
                                self.telemetry.remove(&oldest);
                            }
                        }
                        self.telemetry
                            .entry(p.from)
                            .or_default()
                            .insert(summary::telemetry_kind(&t), (at, t));
                    }
                    if origin == Origin::Local {
                        self.health(data, at);
                    }
                }
                Ok(PortNum::TracerouteApp) => self.traceroute(p, data, at, my_node_num),
                _ => {}
            }
            seq
        }

        pub fn sent_at(
            &mut self,
            p: &pb::MeshPacket,
            origin: Origin,
            my_node_num: u32,
            at: i64,
        ) -> u64 {
            self.record(p, origin, my_node_num, at)
        }

        fn routing(&mut self, data: &pb::Data) {
            let Ok(routing) = pb::Routing::decode(data.payload.as_slice()) else {
                return;
            };
            let Some(pb::routing::Variant::ErrorReason(code)) = routing.variant else {
                return;
            };
            let (outcome, acked) = if code == 0 {
                self.acks += 1;
                ("ACK".to_owned(), true)
            } else {
                let reason = summary::routing_error(code);
                *self.naks.entry(reason.clone()).or_default() += 1;
                (format!("NAK {reason}"), false)
            };
            if data.request_id != 0
                && let Some(port) = self.settle(data.request_id, outcome)
            {
                let app = self.apps.entry(port).or_default();
                if acked {
                    app.acked += 1;
                } else {
                    app.naks += 1;
                }
            }
        }

        fn health(&mut self, data: &pb::Data, at: i64) {
            use pb::telemetry::Variant as V;
            let Ok(telemetry) = pb::Telemetry::decode(data.payload.as_slice()) else {
                return;
            };
            let hour = self.hour(at.div_euclid(1000));
            match &telemetry.variant {
                Some(V::LocalStats(s)) => {
                    hour.util.add(Some(s.channel_utilization));
                    hour.air.add(Some(s.air_util_tx));
                }
                Some(V::DeviceMetrics(m)) => {
                    // Over 100 is on power: no battery to say.
                    hour.battery
                        .add(m.battery_level.filter(|b| *b <= 100).map(|b| b as f32));
                    hour.util.add(m.channel_utilization);
                    hour.air.add(m.air_util_tx);
                }
                _ => {}
            }
            match telemetry.variant {
                Some(V::LocalStats(s)) => push_capped(
                    &mut self.local_stats,
                    LocalStatsSample {
                        at,
                        uptime: s.uptime_seconds,
                        channel_utilization: s.channel_utilization,
                        air_util_tx: s.air_util_tx,
                        rx: s.num_packets_rx,
                        rx_bad: s.num_packets_rx_bad,
                        rx_dupe: s.num_rx_dupe,
                        tx: s.num_packets_tx,
                        tx_relay: s.num_tx_relay,
                        tx_relay_canceled: s.num_tx_relay_canceled,
                        tx_dropped: s.num_tx_dropped,
                        online_nodes: s.num_online_nodes,
                        total_nodes: s.num_total_nodes,
                        noise_floor: (s.noise_floor != 0).then_some(s.noise_floor),
                        heap_free: s.heap_free_bytes,
                        heap_total: s.heap_total_bytes,
                    },
                    HEALTH_MAX,
                ),
                Some(V::DeviceMetrics(m)) => push_capped(
                    &mut self.device,
                    DeviceSample {
                        at,
                        battery: m.battery_level,
                        voltage: m.voltage.filter(|v| *v > 0.0),
                        channel_utilization: m.channel_utilization,
                        air_util_tx: m.air_util_tx,
                        uptime: m.uptime_seconds,
                    },
                    HEALTH_MAX,
                ),
                _ => {}
            }
        }

        fn traceroute(&mut self, p: &pb::MeshPacket, data: &pb::Data, at: i64, my_node_num: u32) {
            let Ok(r) = pb::RouteDiscovery::decode(data.payload.as_slice()) else {
                return;
            };
            let hop = |num: u32, snr: Option<&i32>| Hop {
                num: (num != u32::MAX).then_some(num),
                snr: snr.and_then(|q| summary::route_snr(*q)),
            };
            if data.request_id == 0 {
                // Somebody tracing the radio: the way it came so far.
                if !data.want_response || p.to != my_node_num || my_node_num == 0 {
                    return;
                }
                let mut towards = vec![hop(p.from, None)];
                towards.extend(
                    r.route
                        .iter()
                        .enumerate()
                        .map(|(i, n)| hop(*n, r.snr_towards.get(i))),
                );
                towards.push(Hop {
                    num: Some(p.to),
                    snr: r
                        .snr_towards
                        .get(r.route.len())
                        .and_then(|q| summary::route_snr(*q))
                        .or((!p.via_mqtt && p.rx_snr != 0.0).then_some(p.rx_snr)),
                });
                push_capped(
                    &mut self.traceroutes,
                    Traceroute {
                        at,
                        kind: TraceKind::Request,
                        request_id: 0,
                        from: p.from,
                        to: p.to,
                        towards,
                        back: Vec::new(),
                        back_complete: false,
                        via_mqtt: p.via_mqtt,
                    },
                    TRACEROUTES_MAX,
                );
                return;
            }
            // The answer comes from the one asked, to the one who asked.
            let (asker, asked) = (p.to, p.from);
            let mut towards = vec![hop(asker, None)];
            towards.extend(
                r.route
                    .iter()
                    .enumerate()
                    .map(|(i, n)| hop(*n, r.snr_towards.get(i))),
            );
            towards.push(hop(asked, r.snr_towards.get(r.route.len())));
            let mut back = vec![hop(asked, None)];
            back.extend(
                r.route_back
                    .iter()
                    .enumerate()
                    .map(|(i, n)| hop(*n, r.snr_back.get(i))),
            );
            let back_complete = r.snr_back.len() == r.route_back.len() + 1;
            if back_complete {
                back.push(hop(asker, r.snr_back.last()));
            }
            push_capped(
                &mut self.traceroutes,
                Traceroute {
                    at,
                    kind: TraceKind::Answer,
                    request_id: data.request_id,
                    from: asker,
                    to: asked,
                    towards,
                    back,
                    back_complete,
                    via_mqtt: p.via_mqtt,
                },
                TRACEROUTES_MAX,
            );
        }

        /// Packets of the log, newest first.
        pub fn packets(&self, filter: &Filter) -> Vec<Packet> {
            self.log
                .iter()
                .rev()
                .filter(|p| filter.before.is_none_or(|b| p.seq < b))
                .filter(|p| filter.after.is_none_or(|a| p.seq > a))
                .filter(|p| {
                    filter.port.as_deref().is_none_or(|port| {
                        p.port
                            .as_deref()
                            .unwrap_or("ENCRYPTED")
                            .eq_ignore_ascii_case(port)
                    })
                })
                .filter(|p| filter.node.is_none_or(|n| p.from == n || p.to == n))
                .filter(|p| filter.not_from.is_none_or(|n| p.from != n))
                .filter(|p| filter.channel.is_none_or(|c| p.channel == c))
                .filter(|p| {
                    filter.origin.as_deref().is_none_or(|o| match p.origin {
                        Origin::Mesh => o == "mesh",
                        Origin::Local => o == "local",
                        Origin::App { .. } => o == "app",
                        Origin::Panel => o == "panel",
                    })
                })
                .take(filter.limit)
                .cloned()
                .collect()
        }

        /// One packet of the log, by its place in it.
        pub fn packet(&self, seq: u64) -> Option<Packet> {
            let at = self.log.binary_search_by_key(&seq, |p| p.seq).ok()?;
            self.log.get(at).cloned()
        }

        pub fn stats(&self) -> Stats {
            self.stats_at(chrono::Utc::now().timestamp())
        }

        fn stats_at(&self, now: i64) -> Stats {
            let this_hour = now - now.rem_euclid(3600);
            let hourly = (0..HOURS)
                .rev()
                .map(|ago| {
                    let start = this_hour - ago * 3600;
                    self.hourly
                        .iter()
                        .find(|h| h.start == start)
                        .cloned()
                        .unwrap_or(Hour {
                            start,
                            ..Default::default()
                        })
                })
                .collect();
            let mut ports: Vec<PortCount> = self.ports.values().cloned().collect();
            ports.sort_by_key(|p| std::cmp::Reverse(p.heard + p.sent));
            let mut nodes: Vec<NodeCount> = self.nodes.values().cloned().collect();
            nodes.sort_by(|a, b| b.packets.cmp(&a.packets).then(b.last_at.cmp(&a.last_at)));
            let nodes_heard = nodes.len();
            nodes.truncate(50);
            let s = &self.signal;
            let snr_n = s.direct.max(1) as f64;
            Stats {
                since: self.started,
                counts: self.counts.clone(),
                hourly,
                ports,
                channels: self.channels.values().cloned().collect(),
                nodes,
                nodes_heard,
                hops: self.hops.to_vec(),
                hops_unknown: self.hops_unknown,
                via_mqtt: self.via_mqtt,
                direct: self.direct,
                broadcast: self.broadcast,
                encrypted: self.encrypted,
                pki: self.pki,
                signal: Signal {
                    direct: s.direct,
                    snr_min: s.snr_min,
                    snr_avg: s.snr_min.map(|_| (s.snr_sum / snr_n) as f32),
                    snr_max: s.snr_max,
                    rssi_min: s.rssi_min,
                    rssi_avg: (s.rssi_n > 0).then(|| (s.rssi_sum / s.rssi_n as f64) as f32),
                    rssi_max: s.rssi_max,
                },
                acks: self.acks,
                naks: reasons(&self.naks),
                refused: reasons(&self.refused),
                apps: self.apps.values().cloned().collect(),
            }
        }

        pub fn health_reports(&self) -> Health {
            Health {
                local_stats: self.local_stats.iter().cloned().collect(),
                device: self.device.iter().cloned().collect(),
            }
        }

        /// Newest first.
        #[cfg(test)]
        pub fn traceroutes(&self) -> Vec<Traceroute> {
            self.traceroutes.iter().rev().cloned().collect()
        }

        pub fn node(&self, num: u32) -> NodeTraffic {
            let mut telemetry: Vec<(i64, pb::Telemetry)> = self
                .telemetry
                .get(&num)
                .map(|kinds| kinds.values().cloned().collect())
                .unwrap_or_default();
            telemetry.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
            NodeTraffic {
                count: self.nodes.get(&num).cloned(),
                telemetry,
                traceroutes: self
                    .traceroutes
                    .iter()
                    .rev()
                    .filter(|t| t.towards.iter().chain(&t.back).any(|h| h.num == Some(num)))
                    .cloned()
                    .collect(),
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const ME: u32 = 0x5568b843;

        fn packet(from: u32, port: PortNum, payload: Vec<u8>) -> pb::MeshPacket {
            pb::MeshPacket {
                from,
                to: u32::MAX,
                id: rand::random(),
                rx_snr: 6.5,
                rx_rssi: Some(-80),
                hop_start: 3,
                hop_limit: 3,
                payload_variant: Some(mesh_packet::PayloadVariant::Decoded(pb::Data {
                    portnum: port as i32,
                    payload,
                    ..Default::default()
                })),
                ..Default::default()
            }
        }

        fn routing(from: u32, request_id: u32, code: i32) -> pb::MeshPacket {
            let mut p = packet(
                from,
                PortNum::RoutingApp,
                pb::Routing {
                    variant: Some(pb::routing::Variant::ErrorReason(code)),
                    ..Default::default()
                }
                .encode_to_vec(),
            );
            if let Some(mesh_packet::PayloadVariant::Decoded(d)) = &mut p.payload_variant {
                d.request_id = request_id;
            }
            p
        }

        #[test]
        fn log_keeps_the_last_and_filters() {
            let mut t = Traffic::new();
            for i in 0..(LOG_MAX + 10) {
                t.heard_at(
                    &packet(1 + (i % 2) as u32, PortNum::TextMessageApp, b"hi".to_vec()),
                    ME,
                    0,
                );
            }
            let all = t.packets(&Filter {
                limit: usize::MAX,
                ..Default::default()
            });
            assert_eq!(all.len(), LOG_MAX);
            assert_eq!(all[0].seq, (LOG_MAX + 10) as u64);
            let page = t.packets(&Filter {
                limit: 5,
                before: Some(100),
                node: Some(2),
                ..Default::default()
            });
            assert_eq!(page.len(), 5);
            assert!(page.iter().all(|p| p.seq < 100 && p.from == 2));
            let newer = t.packets(&Filter {
                limit: 100,
                after: Some((LOG_MAX + 8) as u64),
                ..Default::default()
            });
            assert_eq!(newer.len(), 2);
            let ports = t.packets(&Filter {
                limit: 1,
                port: Some("text_message".into()),
                ..Default::default()
            });
            assert_eq!(ports.len(), 1);
            let others = t.packets(&Filter {
                limit: 10,
                not_from: Some(1),
                ..Default::default()
            });
            assert_eq!(others.len(), 10);
            assert!(others.iter().all(|p| p.from == 2));
        }

        #[test]
        fn outcomes_of_what_apps_send() {
            let mut t = Traffic::new();
            let mut sent = packet(0, PortNum::TextMessageApp, b"hola".to_vec());
            sent.id = 42;
            t.sent_at(&sent, Origin::App { port: 4403 }, ME, 0);
            let mut other = sent.clone();
            other.id = 43;
            t.sent_at(&other, Origin::App { port: 4404 }, ME, 0);
            t.heard_at(&routing(ME, 42, 0), ME, 0);
            // A late NAK does not undo the ACK.
            t.heard_at(&routing(7, 42, pb::routing::Error::Timeout as i32), ME, 0);
            t.refused(43, "RATE_LIMIT_EXCEEDED");

            let log = t.packets(&Filter {
                limit: 10,
                origin: Some("app".into()),
                ..Default::default()
            });
            assert_eq!(
                log[1].from, ME,
                "the radio's own number for a packet with no from"
            );
            assert_eq!(log[1].outcome.as_deref(), Some("ACK"));
            assert_eq!(
                log[0].outcome.as_deref(),
                Some("refused RATE_LIMIT_EXCEEDED")
            );
            let stats = t.stats_at(0);
            assert_eq!(stats.counts.apps, 2);
            assert_eq!(stats.counts.local, 1);
            assert_eq!(stats.acks, 1);
            assert_eq!(stats.naks[0].reason, "TIMEOUT");
            let app = stats.apps.iter().find(|a| a.port == 4403).unwrap();
            assert_eq!((app.sent, app.acked, app.naks), (1, 1, 0));
            assert_eq!(
                stats.apps.iter().find(|a| a.port == 4404).unwrap().refused,
                1
            );
        }

        #[test]
        fn stats_count_hops_signal_and_hours() {
            let mut t = Traffic::new();
            let mut far = packet(9, PortNum::PositionApp, vec![]);
            far.hop_limit = 1;
            t.heard_at(
                &packet(8, PortNum::TextMessageApp, b"a".to_vec()),
                ME,
                3_600_000,
            );
            t.heard_at(&far, ME, 7_300_000);
            let mut mqtt = packet(9, PortNum::TextMessageApp, b"b".to_vec());
            mqtt.via_mqtt = true;
            mqtt.hop_start = 0;
            t.heard_at(&mqtt, ME, 7_300_000);
            let s = t.stats_at(7_300);
            assert_eq!(s.hops[0], 1);
            assert_eq!(s.hops[2], 1);
            assert_eq!(s.hops_unknown, 1);
            assert_eq!(s.via_mqtt, 1);
            assert_eq!(s.signal.direct, 1);
            assert_eq!(s.signal.snr_avg, Some(6.5));
            assert_eq!(s.hourly.len(), HOURS as usize);
            assert_eq!(s.hourly.last().unwrap().start, 7_200);
            assert_eq!(s.hourly.last().unwrap().heard, 2);
            assert_eq!(s.hourly[HOURS as usize - 2].heard, 1);
            assert_eq!(s.nodes[0].num, 9);
            assert_eq!(s.nodes[0].packets, 2);
            assert_eq!(
                s.nodes[0].last_snr,
                Some(6.5),
                "MQTT does not count as signal"
            );
            assert_eq!(s.ports[0].port, "TEXT_MESSAGE");
        }

        #[test]
        fn traceroute_answers_and_health() {
            let mut t = Traffic::new();
            let mut answer = packet(
                0x22,
                PortNum::TracerouteApp,
                pb::RouteDiscovery {
                    route: vec![0x11],
                    snr_towards: vec![20, 8],
                    route_back: vec![u32::MAX],
                    snr_back: vec![-128, 4],
                }
                .encode_to_vec(),
            );
            answer.to = ME;
            if let Some(mesh_packet::PayloadVariant::Decoded(d)) = &mut answer.payload_variant {
                d.request_id = 5;
            }
            t.heard_at(&answer, ME, 0);
            let tr = &t.traceroutes()[0];
            assert_eq!((tr.from, tr.to), (ME, 0x22));
            let towards: Vec<_> = tr.towards.iter().map(|h| (h.num, h.snr)).collect();
            assert_eq!(
                towards,
                vec![
                    (Some(ME), None),
                    (Some(0x11), Some(5.0)),
                    (Some(0x22), Some(2.0))
                ]
            );
            let back: Vec<_> = tr.back.iter().map(|h| (h.num, h.snr)).collect();
            assert_eq!(
                back,
                vec![(Some(0x22), None), (None, None), (Some(ME), Some(1.0))]
            );
            assert!(tr.back_complete);
            assert_eq!(tr.kind, TraceKind::Answer);

            // Somebody tracing the radio, through 0x11.
            let mut request = packet(
                0x33,
                PortNum::TracerouteApp,
                pb::RouteDiscovery {
                    route: vec![0x11],
                    snr_towards: vec![12],
                    ..Default::default()
                }
                .encode_to_vec(),
            );
            request.to = ME;
            if let Some(mesh_packet::PayloadVariant::Decoded(d)) = &mut request.payload_variant {
                d.want_response = true;
            }
            t.heard_at(&request, ME, 0);
            let tr = &t.traceroutes()[0];
            assert_eq!(tr.kind, TraceKind::Request);
            let towards: Vec<_> = tr.towards.iter().map(|h| (h.num, h.snr)).collect();
            assert_eq!(
                towards,
                vec![
                    (Some(0x33), None),
                    (Some(0x11), Some(3.0)),
                    (Some(ME), Some(6.5))
                ]
            );
            assert!(tr.back.is_empty());

            let stats = pb::Telemetry {
                time: 0,
                variant: Some(pb::telemetry::Variant::LocalStats(pb::LocalStats {
                    num_packets_rx: 10,
                    noise_floor: -105,
                    ..Default::default()
                })),
            };
            t.heard_at(
                &packet(ME, PortNum::TelemetryApp, stats.encode_to_vec()),
                ME,
                1,
            );
            // Somebody else's stats are not the radio's health.
            t.heard_at(
                &packet(3, PortNum::TelemetryApp, stats.encode_to_vec()),
                ME,
                2,
            );
            let health = t.health_reports();
            assert_eq!(health.local_stats.len(), 1);
            assert_eq!(health.local_stats[0].noise_floor, Some(-105));

            // Each node's last report of each kind.
            let node = t.node(3);
            assert_eq!(node.telemetry.len(), 1);
            assert_eq!(node.telemetry[0].0, 2);
            assert_eq!(t.node(0x11).traceroutes.len(), 2, "in both traceroutes");
            assert_eq!(
                t.node(ME).count.map(|c| c.packets),
                None,
                "the radio is not heard"
            );
        }

        #[test]
        fn hours_go_on_from_those_kept() {
            const H: i64 = 3600;
            let now = 100 * H + 600;
            let mut t = Traffic::new();
            t.seed_at(
                &[
                    // Too old for the last day, and not on the hour.
                    HourRow {
                        start: 70 * H,
                        heard: 9,
                        ..Default::default()
                    },
                    HourRow {
                        start: 99 * H + 5,
                        heard: 9,
                        ..Default::default()
                    },
                    HourRow {
                        start: 99 * H,
                        heard: 4,
                        sent: 1,
                        ..Default::default()
                    },
                    HourRow {
                        start: 100 * H,
                        heard: 2,
                        battery_sum: 80.0,
                        battery_n: 1,
                        ..Default::default()
                    },
                ],
                now,
            );
            let device = |battery| pb::Telemetry {
                time: 0,
                variant: Some(pb::telemetry::Variant::DeviceMetrics(pb::DeviceMetrics {
                    battery_level: Some(battery),
                    channel_utilization: Some(12.5),
                    ..Default::default()
                })),
            };
            t.heard_at(
                &packet(ME, PortNum::TelemetryApp, device(70).encode_to_vec()),
                ME,
                now * 1000,
            );
            // On power: no battery to say, but the channel still counts.
            t.heard_at(
                &packet(ME, PortNum::TelemetryApp, device(101).encode_to_vec()),
                ME,
                now * 1000,
            );

            let hours = t.hours_now_at(now);
            assert_eq!(hours.len(), 2);
            assert_eq!(
                (hours[0].start, hours[0].heard, hours[0].sent),
                (99 * H, 4, 1)
            );
            let this = &hours[1];
            assert_eq!(this.start, 100 * H);
            assert_eq!(this.heard, 4, "two kept and two heard now");
            assert_eq!((this.battery_sum, this.battery_n), (150.0, 2));
            assert_eq!((this.util_sum, this.util_n), (25.0, 2));
            assert_eq!(t.stats_at(now).hourly.last().unwrap().heard, 4);

            // An hour with nothing heard is still begun: the splitter ran.
            let later = t.hours_now_at(102 * H);
            assert_eq!(later.len(), 1);
            assert_eq!((later[0].start, later[0].heard), (102 * H, 0));
        }
    }
}
