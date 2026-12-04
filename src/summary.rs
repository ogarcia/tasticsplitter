//! One line on what a packet says, for the panel's packet log: the
//! payload of each port decoded and put in words a person reads at a
//! glance. Nothing here goes back to the radio or the apps.

use crate::proto::{self as pb, PortNum};
use prost::Message;

/// Texts longer than this are cut in the summary.
const TEXT_MAX: usize = 160;

/// A port's name the way people say it: `TEXT_MESSAGE`, `POSITION`...
pub fn port_name(portnum: i32) -> String {
    match PortNum::try_from(portnum) {
        Ok(port) => {
            let name = port.as_str_name();
            name.strip_suffix("_APP").unwrap_or(name).to_owned()
        }
        Err(_) => format!("PORT_{portnum}"),
    }
}

/// The node a number stands for, as Meshtastic writes it.
pub fn node_id(num: u32) -> String {
    match num {
        u32::MAX => "^all".to_owned(),
        _ => format!("!{num:08x}"),
    }
}

/// Hops a packet took to get here, when the firmware says (2.3 on).
pub fn hops(p: &pb::MeshPacket) -> Option<u32> {
    (p.hop_start > 0 && p.hop_limit <= p.hop_start).then(|| p.hop_start - p.hop_limit)
}

/// SNR of a traceroute hop: the firmware sends it in quarters of a dB, and
/// `i8::MIN` for a hop it could not measure.
pub fn route_snr(quarters: i32) -> Option<f32> {
    (quarters != i32::from(i8::MIN)).then(|| quarters as f32 / 4.0)
}

/// The summary of a decoded packet.
pub fn summary(data: &pb::Data) -> String {
    let payload = data.payload.as_slice();
    let Ok(port) = PortNum::try_from(data.portnum) else {
        return bytes(payload.len());
    };
    let said = match port {
        PortNum::TextMessageApp | PortNum::DetectionSensorApp | PortNum::AlertApp => {
            Some(text(data))
        }
        PortNum::RangeTestApp => Some(format!("range test {}", quoted(payload))),
        PortNum::PositionApp => pb::Position::decode(payload).ok().map(|p| position(&p)),
        PortNum::NodeinfoApp => pb::User::decode(payload).ok().map(|u| user(&u)),
        PortNum::TelemetryApp => pb::Telemetry::decode(payload).ok().map(|t| telemetry(&t)),
        PortNum::RoutingApp => pb::Routing::decode(payload).ok().map(|r| routing(&r)),
        PortNum::TracerouteApp => pb::RouteDiscovery::decode(payload)
            .ok()
            .map(|r| traceroute(data, &r)),
        PortNum::NeighborinfoApp => pb::NeighborInfo::decode(payload)
            .ok()
            .map(|n| neighbours(&n)),
        PortNum::WaypointApp => pb::Waypoint::decode(payload).ok().map(|w| waypoint(&w)),
        PortNum::StoreForwardApp => pb::StoreAndForward::decode(payload)
            .ok()
            .map(|s| store_forward(&s)),
        PortNum::AdminApp => pb::AdminMessage::decode(payload).ok().map(|a| admin(&a)),
        PortNum::PaxcounterApp => pb::Paxcount::decode(payload)
            .ok()
            .map(|p| format!("wifi {} · ble {}", p.wifi, p.ble)),
        _ => None,
    };
    let said = said.unwrap_or_else(|| bytes(payload.len()));
    if data.want_response && !said.is_empty() {
        format!("{said} · wants an answer")
    } else if data.want_response {
        "wants an answer".to_owned()
    } else {
        said
    }
}

fn bytes(n: usize) -> String {
    format!("{n} bytes")
}

fn quoted(payload: &[u8]) -> String {
    let text = String::from_utf8_lossy(payload);
    let mut cut: String = text.chars().take(TEXT_MAX).collect();
    if cut.len() < text.len() {
        cut.push('…');
    }
    format!("“{cut}”")
}

fn text(data: &pb::Data) -> String {
    if data.emoji != 0 && data.reply_id != 0 {
        return format!(
            "reacts {} to {:#010x}",
            String::from_utf8_lossy(&data.payload),
            data.reply_id
        );
    }
    let said = quoted(&data.payload);
    if data.reply_id != 0 {
        format!("{said} · answers {:#010x}", data.reply_id)
    } else {
        said
    }
}

fn position(p: &pb::Position) -> String {
    let (Some(lat), Some(lon)) = (p.latitude_i, p.longitude_i) else {
        return "no fix".to_owned();
    };
    let mut parts = vec![format!(
        "{:.5}, {:.5}",
        f64::from(lat) * 1e-7,
        f64::from(lon) * 1e-7
    )];
    if let Some(alt) = p.altitude {
        parts.push(format!("{alt} m"));
    }
    if p.sats_in_view > 0 {
        parts.push(format!("{} sats", p.sats_in_view));
    }
    if let Some(speed) = p.ground_speed.filter(|s| *s > 0) {
        parts.push(format!("{speed} m/s"));
    }
    parts.join(" · ")
}

fn user(u: &pb::User) -> String {
    let mut parts = vec![format!("{} ({})", u.long_name, u.short_name)];
    if let Ok(hw) = pb::HardwareModel::try_from(u.hw_model)
        && hw != pb::HardwareModel::Unset
    {
        parts.push(hw.as_str_name().to_owned());
    }
    if let Ok(role) = pb::config::device_config::Role::try_from(u.role) {
        parts.push(role.as_str_name().to_owned());
    }
    if u.is_licensed {
        parts.push("licensed".to_owned());
    }
    parts.join(" · ")
}

/// Fields of a metrics message that are set, `label value unit` each.
macro_rules! metrics {
    ($m:expr; $($field:ident $label:literal $fmt:literal),* $(,)?) => {{
        let mut parts: Vec<String> = Vec::new();
        $(if let Some(v) = $m.$field {
            parts.push(format!(concat!($label, $fmt), v));
        })*
        parts
    }};
}

fn telemetry(t: &pb::Telemetry) -> String {
    use pb::telemetry::Variant as V;
    let parts = match &t.variant {
        Some(V::DeviceMetrics(m)) => {
            let mut parts = Vec::new();
            match m.battery_level {
                Some(101) => parts.push("powered".to_owned()),
                Some(level) => parts.push(format!("battery {level}%")),
                None => {}
            }
            if let Some(v) = m.voltage.filter(|v| *v > 0.0) {
                parts.push(format!("{v:.2} V"));
            }
            parts.extend(metrics!(m;
                channel_utilization "ch util " "{:.1}%",
                air_util_tx "air tx " "{:.1}%",
            ));
            if let Some(up) = m.uptime_seconds {
                parts.push(format!("up {}", duration(u64::from(up))));
            }
            parts
        }
        Some(V::EnvironmentMetrics(m)) => metrics!(m;
            temperature "" "{:.1} °C",
            relative_humidity "" "{:.0}% RH",
            barometric_pressure "" "{:.1} hPa",
            gas_resistance "gas " "{:.1} MΩ",
            iaq "IAQ " "{}",
            lux "" "{:.0} lx",
            wind_speed "wind " "{:.1} m/s",
            wind_direction "from " "{}°",
            rainfall_1h "rain 1h " "{:.1} mm",
            soil_moisture "soil " "{}%",
            radiation "" "{:.2} µR/h",
            weight "" "{:.2} kg",
            distance "" "{:.0} mm",
            voltage "" "{:.2} V",
            current "" "{:.0} mA",
        ),
        Some(V::AirQualityMetrics(m)) => metrics!(m;
            pm10_standard "PM1 " "{}",
            pm25_standard "PM2.5 " "{}",
            pm100_standard "PM10 " "{}",
            co2 "CO₂ " "{} ppm",
        ),
        // Channels 4 to 8 are deprecated, but older firmware sends them.
        #[allow(deprecated)]
        Some(V::PowerMetrics(m)) => {
            let channels = [
                (m.ch1_voltage, m.ch1_current),
                (m.ch2_voltage, m.ch2_current),
                (m.ch3_voltage, m.ch3_current),
                (m.ch4_voltage, m.ch4_current),
                (m.ch5_voltage, m.ch5_current),
                (m.ch6_voltage, m.ch6_current),
                (m.ch7_voltage, m.ch7_current),
                (m.ch8_voltage, m.ch8_current),
            ];
            channels
                .iter()
                .enumerate()
                .filter(|(_, (v, c))| v.is_some() || c.is_some())
                .map(|(i, (v, c))| {
                    let mut s = format!("ch{}", i + 1);
                    if let Some(v) = v {
                        s.push_str(&format!(" {v:.2} V"));
                    }
                    if let Some(c) = c {
                        s.push_str(&format!(" {c:.0} mA"));
                    }
                    s
                })
                .collect()
        }
        Some(V::LocalStats(s)) => {
            let mut parts = vec![
                format!(
                    "rx {} (bad {}, dupe {})",
                    s.num_packets_rx, s.num_packets_rx_bad, s.num_rx_dupe
                ),
                format!(
                    "tx {} (relayed {}, dropped {})",
                    s.num_packets_tx, s.num_tx_relay, s.num_tx_dropped
                ),
                format!("online {}/{}", s.num_online_nodes, s.num_total_nodes),
                format!("ch util {:.1}%", s.channel_utilization),
                format!("air tx {:.1}%", s.air_util_tx),
            ];
            if s.noise_floor != 0 {
                parts.push(format!("noise {} dBm", s.noise_floor));
            }
            parts
        }
        Some(V::HealthMetrics(m)) => metrics!(m;
            heart_bpm "" "{} bpm",
            sp_o2 "SpO₂ " "{}%",
            temperature "" "{:.1} °C",
        ),
        Some(V::HostMetrics(m)) => vec![
            format!("up {}", duration(u64::from(m.uptime_seconds))),
            format!("load {:.2}", f64::from(m.load1) / 100.0),
            format!("free {} MB", m.freemem_bytes / 1_000_000),
        ],
        Some(V::SoilWaterMetrics(m)) => metrics!(m;
            soil_ph "soil pH " "{:.1}",
            ph "pH " "{:.1}",
            electrical_conductivity "EC " "{:.0}",
            salinity "salinity " "{:.0}",
            nitrogen "N " "{:.0}",
            phosphorus "P " "{:.0}",
            potassium "K " "{:.0}",
            dissolved_oxygen "O₂ " "{:.1}",
            turbidity "turbidity " "{:.1}",
            solar_irradiance "" "{:.0} W/m²",
        ),
        Some(V::TrafficManagementStats(m)) => vec![
            format!("inspected {}", m.packets_inspected),
            format!(
                "dropped: position {} · rate {} · unknown {}",
                m.position_dedup_drops, m.rate_limit_drops, m.unknown_packet_drops
            ),
            format!("hops exhausted {}", m.hop_exhausted_packets),
        ],
        None => Vec::new(),
    };
    let kind = telemetry_kind(t);
    if parts.is_empty() {
        kind.to_owned()
    } else {
        format!("{kind}: {}", parts.join(" · "))
    }
}

/// What a telemetry report is about, in words.
pub fn telemetry_kind(t: &pb::Telemetry) -> &'static str {
    use pb::telemetry::Variant as V;
    match &t.variant {
        Some(V::DeviceMetrics(_)) => "device",
        Some(V::EnvironmentMetrics(_)) => "environment",
        Some(V::AirQualityMetrics(_)) => "air quality",
        Some(V::PowerMetrics(_)) => "power",
        Some(V::LocalStats(_)) => "local stats",
        Some(V::HealthMetrics(_)) => "health",
        Some(V::HostMetrics(_)) => "host",
        Some(V::TrafficManagementStats(_)) => "traffic management",
        Some(V::SoilWaterMetrics(_)) => "soil and water",
        None => "empty",
    }
}

/// `3d 4h`, `5h 2m`, `40s`: the two largest units.
pub fn duration(secs: u64) -> String {
    let (d, h, m, s) = (secs / 86400, secs / 3600 % 24, secs / 60 % 60, secs % 60);
    match (d, h, m) {
        (0, 0, 0) => format!("{s}s"),
        (0, 0, _) => format!("{m}m {s}s"),
        (0, _, _) => format!("{h}h {m}m"),
        _ => format!("{d}d {h}h"),
    }
}

pub fn routing_error(code: i32) -> String {
    pb::routing::Error::try_from(code)
        .map(|e| e.as_str_name().to_owned())
        .unwrap_or_else(|_| format!("ERROR_{code}"))
}

fn routing(r: &pb::Routing) -> String {
    use pb::routing::Variant as V;
    match &r.variant {
        Some(V::ErrorReason(0)) => "ACK".to_owned(),
        Some(V::ErrorReason(code)) => format!("NAK {}", routing_error(*code)),
        Some(V::RouteRequest(_)) => "route request".to_owned(),
        Some(V::RouteReply(_)) => "route reply".to_owned(),
        None => "empty".to_owned(),
    }
}

/// A hop of a route with the SNR it was heard at, if known.
fn hop(num: u32, snr: Option<&i32>) -> String {
    let who = if num == u32::MAX {
        "?".to_owned()
    } else {
        node_id(num)
    };
    match snr.and_then(|q| route_snr(*q)) {
        Some(db) => format!("{who} ({db:.2} dB)"),
        None => who,
    }
}

fn traceroute(data: &pb::Data, r: &pb::RouteDiscovery) -> String {
    if data.request_id == 0 && r.route.is_empty() && r.route_back.is_empty() {
        return if data.want_response {
            String::new()
        } else {
            "request".to_owned()
        };
    }
    let towards: Vec<String> = r
        .route
        .iter()
        .enumerate()
        .map(|(i, n)| hop(*n, r.snr_towards.get(i)))
        .collect();
    let mut said = format!(
        "towards: {}",
        if towards.is_empty() {
            "direct".to_owned()
        } else {
            towards.join(" → ")
        }
    );
    // The last SNR is the one the destination heard the last hop at.
    if let Some(db) = r.snr_towards.get(r.route.len()).and_then(|q| route_snr(*q)) {
        said.push_str(&format!(" → {db:.2} dB"));
    }
    if !r.route_back.is_empty() || !r.snr_back.is_empty() {
        let back: Vec<String> = r
            .route_back
            .iter()
            .enumerate()
            .map(|(i, n)| hop(*n, r.snr_back.get(i)))
            .collect();
        said.push_str(&format!(
            " · back: {}",
            if back.is_empty() {
                "direct".to_owned()
            } else {
                back.join(" → ")
            }
        ));
        if let Some(db) = r
            .snr_back
            .get(r.route_back.len())
            .and_then(|q| route_snr(*q))
        {
            said.push_str(&format!(" → {db:.2} dB"));
        }
    }
    said
}

fn neighbours(n: &pb::NeighborInfo) -> String {
    let mut heard: Vec<&pb::Neighbor> = n.neighbors.iter().collect();
    heard.sort_by(|a, b| b.snr.total_cmp(&a.snr));
    let shown: Vec<String> = heard
        .iter()
        .take(4)
        .map(|h| format!("{} {:.1} dB", node_id(h.node_id), h.snr))
        .collect();
    let mut said = format!(
        "{} neighbour{}",
        n.neighbors.len(),
        if n.neighbors.len() == 1 { "" } else { "s" }
    );
    if !shown.is_empty() {
        said.push_str(": ");
        said.push_str(&shown.join(", "));
        if heard.len() > shown.len() {
            said.push_str(", …");
        }
    }
    said
}

fn waypoint(w: &pb::Waypoint) -> String {
    let mut parts = vec![format!("“{}”", w.name)];
    if let (Some(lat), Some(lon)) = (w.latitude_i, w.longitude_i) {
        parts.push(format!(
            "{:.5}, {:.5}",
            f64::from(lat) * 1e-7,
            f64::from(lon) * 1e-7
        ));
    }
    if !w.description.is_empty() {
        parts.push(w.description.clone());
    }
    // The apps delete a waypoint by sending it again already expired.
    if w.expire == 1 {
        parts.push("deleted".to_owned());
    }
    parts.join(" · ")
}

fn store_forward(s: &pb::StoreAndForward) -> String {
    use pb::store_and_forward::{RequestResponse, Variant as V};
    let rr = RequestResponse::try_from(s.rr)
        .map(|rr| rr.as_str_name().to_owned())
        .unwrap_or_else(|_| format!("RR_{}", s.rr));
    match &s.variant {
        Some(V::Stats(st)) => format!(
            "{rr} · {} stored of {} · {} requests",
            st.messages_saved, st.messages_max, st.requests
        ),
        Some(V::History(h)) => format!(
            "{rr} · {} messages in the last {} min",
            h.history_messages,
            h.window / 60000
        ),
        Some(V::Heartbeat(h)) => format!("{rr} · every {} s", h.period),
        Some(V::Text(t)) => format!("{rr} · {}", quoted(t)),
        None => rr,
    }
}

/// What an admin message does: its variant's name, snake case. Nothing
/// it carries (keys, passwords) is said.
fn admin(a: &pb::AdminMessage) -> String {
    let Some(variant) = &a.payload_variant else {
        return "empty".to_owned();
    };
    let debug = format!("{variant:?}");
    let name = debug.split(['(', ' ', '{']).next().unwrap_or_default();
    let mut snake = String::with_capacity(name.len() + 4);
    for (i, c) in name.chars().enumerate() {
        if c.is_ascii_uppercase() {
            if i > 0 {
                snake.push('_');
            }
            snake.push(c.to_ascii_lowercase());
        } else {
            snake.push(c);
        }
    }
    snake
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(port: PortNum, payload: Vec<u8>) -> pb::Data {
        pb::Data {
            portnum: port as i32,
            payload,
            ..Default::default()
        }
    }

    #[test]
    fn texts_are_quoted_cut_and_reactions_told_apart() {
        assert_eq!(
            summary(&data(PortNum::TextMessageApp, b"hola".to_vec())),
            "“hola”"
        );
        let long = "x".repeat(200);
        let said = summary(&data(PortNum::TextMessageApp, long.into_bytes()));
        assert!(said.ends_with("…”") && said.chars().count() == TEXT_MAX + 3);
        let mut reaction = data(PortNum::TextMessageApp, "👍".as_bytes().to_vec());
        reaction.emoji = 1;
        reaction.reply_id = 0xabc;
        assert_eq!(summary(&reaction), "reacts 👍 to 0x00000abc");
    }

    #[test]
    fn positions_and_nodeinfo() {
        let p = pb::Position {
            latitude_i: Some(434_567_890),
            longitude_i: Some(-81_234_567),
            altitude: Some(120),
            sats_in_view: 7,
            ..Default::default()
        };
        assert_eq!(
            summary(&data(PortNum::PositionApp, p.encode_to_vec())),
            "43.45679, -8.12346 · 120 m · 7 sats"
        );
        assert_eq!(
            summary(&data(
                PortNum::PositionApp,
                pb::Position::default().encode_to_vec()
            )),
            "no fix"
        );
        let u = pb::User {
            long_name: "Tiempo de Matanza".into(),
            short_name: "TdM".into(),
            hw_model: pb::HardwareModel::HeltecV3 as i32,
            role: 0,
            ..Default::default()
        };
        assert_eq!(
            summary(&data(PortNum::NodeinfoApp, u.encode_to_vec())),
            "Tiempo de Matanza (TdM) · HELTEC_V3 · CLIENT"
        );
    }

    #[test]
    fn telemetry_variants() {
        use pb::telemetry::Variant as V;
        let t = |v| {
            summary(&data(
                PortNum::TelemetryApp,
                pb::Telemetry {
                    time: 0,
                    variant: Some(v),
                }
                .encode_to_vec(),
            ))
        };
        assert_eq!(
            t(V::DeviceMetrics(pb::DeviceMetrics {
                battery_level: Some(101),
                voltage: Some(0.0),
                channel_utilization: Some(12.34),
                air_util_tx: Some(1.0),
                uptime_seconds: Some(3 * 86400 + 4 * 3600 + 5),
            })),
            "device: powered · ch util 12.3% · air tx 1.0% · up 3d 4h"
        );
        assert_eq!(
            t(V::EnvironmentMetrics(pb::EnvironmentMetrics {
                temperature: Some(21.26),
                relative_humidity: Some(45.4),
                barometric_pressure: Some(1013.25),
                ..Default::default()
            })),
            "environment: 21.3 °C · 45% RH · 1013.2 hPa"
        );
        let said = t(V::LocalStats(pb::LocalStats {
            num_packets_rx: 100,
            num_packets_rx_bad: 2,
            num_rx_dupe: 30,
            noise_floor: -110,
            ..Default::default()
        }));
        assert!(
            said.starts_with("local stats: rx 100 (bad 2, dupe 30)"),
            "{said}"
        );
        assert!(said.ends_with("noise -110 dBm"), "{said}");
    }

    #[test]
    fn routing_and_traceroute() {
        use pb::routing::Variant as V;
        let r = |v| {
            summary(&data(
                PortNum::RoutingApp,
                pb::Routing {
                    variant: Some(v),
                    ..Default::default()
                }
                .encode_to_vec(),
            ))
        };
        assert_eq!(r(V::ErrorReason(0)), "ACK");
        assert_eq!(
            r(V::ErrorReason(pb::routing::Error::NoChannel as i32)),
            "NAK NO_CHANNEL"
        );

        let mut answer = data(
            PortNum::TracerouteApp,
            pb::RouteDiscovery {
                route: vec![0x11, u32::MAX],
                snr_towards: vec![25, -128, 10],
                route_back: vec![],
                snr_back: vec![-6],
            }
            .encode_to_vec(),
        );
        answer.request_id = 7;
        assert_eq!(
            summary(&answer),
            "towards: !00000011 (6.25 dB) → ? → 2.50 dB · back: direct → -1.50 dB"
        );
        let mut request = data(PortNum::TracerouteApp, Vec::new());
        request.want_response = true;
        assert_eq!(summary(&request), "wants an answer");
    }

    #[test]
    fn admin_says_only_what_it_does() {
        let a = pb::AdminMessage {
            payload_variant: Some(pb::admin_message::PayloadVariant::SetTimeOnly(5)),
            ..Default::default()
        };
        assert_eq!(
            summary(&data(PortNum::AdminApp, a.encode_to_vec())),
            "set_time_only"
        );
    }

    #[test]
    fn unknown_and_undecodable_ports_say_their_size() {
        assert_eq!(
            summary(&data(PortNum::PrivateApp, vec![1, 2, 3])),
            "3 bytes"
        );
        assert_eq!(
            summary(&pb::Data {
                portnum: 9999,
                payload: vec![0; 4],
                ..Default::default()
            }),
            "4 bytes"
        );
        assert_eq!(port_name(PortNum::TextMessageApp as i32), "TEXT_MESSAGE");
        assert_eq!(port_name(9999), "PORT_9999");
    }

    #[test]
    fn hop_count_needs_hop_start() {
        let mut p = pb::MeshPacket {
            hop_start: 3,
            hop_limit: 1,
            ..Default::default()
        };
        assert_eq!(hops(&p), Some(2));
        p.hop_start = 0;
        assert_eq!(hops(&p), None);
    }
}
