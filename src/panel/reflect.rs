//! Protobuf messages shown field by field, by what the protobufs say of
//! each: its label, description and unit in Meshtastic's field metadata,
//! and whether it is a secret, never shown. So the radio's settings, a
//! node and its telemetry follow the protobufs as they change, with no
//! list of fields kept here.

use prost::Message;
use prost_reflect::{
    DynamicMessage, FieldDescriptor, Kind, MessageDescriptor, ReflectMessage, Value as Proto,
};
use serde::Serialize;
use serde_json::{Value, json};
use utoipa::ToSchema;

use crate::proto;

/// Fields that are secrets even if the protobufs forget to say so.
const SECRETS: [&str; 7] = [
    "psk",
    "wifi_psk",
    "password",
    "private_key",
    "passphrase",
    "pin_code",
    "fixed_pin",
];

/// Units of fields the protobufs give none for, by name: telemetry's
/// mostly.
fn unit_of(name: &str) -> Option<&'static str> {
    Some(match name {
        "battery_level"
        | "channel_utilization"
        | "air_util_tx"
        | "relative_humidity"
        | "soil_moisture"
        | "co2_humidity"
        | "form_humidity"
        | "pm_humidity"
        | "sp_o2" => "%",
        "voltage" | "ch1_voltage" | "ch2_voltage" | "ch3_voltage" | "ch4_voltage"
        | "ch5_voltage" | "ch6_voltage" | "ch7_voltage" | "ch8_voltage" => "V",
        "current" | "ch1_current" | "ch2_current" | "ch3_current" | "ch4_current"
        | "ch5_current" | "ch6_current" | "ch7_current" | "ch8_current" => "mA",
        "temperature" | "soil_temperature" | "co2_temperature" | "form_temperature"
        | "pm_temperature" => "°C",
        "barometric_pressure" => "hPa",
        "gas_resistance" => "MΩ",
        "lux" | "white_lux" | "ir_lux" | "uv_lux" => "lx",
        "wind_speed" | "wind_gust" | "wind_lull" | "ground_speed" => "m/s",
        "wind_direction" | "ground_track" => "°",
        "rainfall_1h" | "rainfall_24h" => "mm",
        "weight" => "kg",
        "distance" => "mm",
        "co2" => "ppm",
        "heart_bpm" => "bpm",
        "altitude" | "altitude_hae" => "m",
        "noise_floor" => "dBm",
        "snr" | "rx_snr" => "dB",
        "uptime_seconds" => "s",
        "heap_total_bytes" | "heap_free_bytes" | "freemem_bytes" | "diskfree1_bytes" => "bytes",
        _ => return None,
    })
}

/// A field of a message, or a group of them.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct Field {
    /// Its name in the protobufs.
    pub name: String,
    /// What to call it: the protobufs' label, or its name in words.
    pub label: String,
    /// Its value: a number, text, true or false, an enum's name, bytes in
    /// base64, a list of them; `null` for a group or a secret.
    #[schema(value_type = Object)]
    pub value: Value,
    pub unit: Option<String>,
    /// What the protobufs say it is.
    pub help: Option<String>,
    /// Never shown: only whether it is set.
    pub secret: bool,
    /// Set to something other than its default.
    pub set: bool,
    /// The value put in words: a date, degrees, a duration, what a key is.
    pub hint: Option<String>,
    /// Its fields, if it is a group.
    #[schema(no_recursion)]
    pub fields: Vec<Field>,
}

/// What the protobufs say of a field.
#[derive(Default)]
struct Said {
    label: Option<String>,
    description: Option<String>,
    unit: Option<String>,
    secret: bool,
    deprecated: bool,
}

fn said(field: &FieldDescriptor) -> Said {
    let options = field.options();
    let deprecated = options
        .get_field_by_name("deprecated")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let secret_by_name = SECRETS.contains(&field.name());
    let fallback = Said {
        deprecated,
        secret: secret_by_name,
        ..Said::default()
    };
    let Some(extension) = proto::descriptors().get_extension_by_name("meshtastic.field_metadata")
    else {
        return fallback;
    };
    if !options.has_extension(&extension) {
        return fallback;
    }
    let Proto::Message(metadata) = options.get_extension(&extension).into_owned() else {
        return fallback;
    };
    let get = |name: &str| {
        metadata
            .has_field_by_name(name)
            .then(|| metadata.get_field_by_name(name))
            .flatten()
            .map(std::borrow::Cow::into_owned)
    };
    let text = |name: &str| {
        get(name)
            .and_then(|v| v.as_str().map(str::to_owned))
            .filter(|s| !s.is_empty())
    };
    let flag = |name: &str| get(name).and_then(|v| v.as_bool()).unwrap_or(false);
    Said {
        label: text("label"),
        description: text("description"),
        unit: text("unit"),
        secret: secret_by_name || flag("sensitive"),
        deprecated: deprecated || flag("deprecated"),
    }
}

/// A name as words: `node_info_broadcast_secs`, `Node info broadcast secs`.
pub fn words(name: &str) -> String {
    match name {
        "lora" => return "LoRa".into(),
        "mqtt" => return "MQTT".into(),
        "store_forward" => return "Store & Forward".into(),
        "device_ui" => return "Device UI".into(),
        "my_info" => return "My info".into(),
        "tak" => return "TAK".into(),
        "statusmessage" => return "Status message".into(),
        _ => {}
    }
    let spaced = name.replace('_', " ");
    let mut chars = spaced.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// A message of the generated types as its descriptor reads it.
pub fn dynamic<M: Message>(message: &M, full_name: &str) -> Option<DynamicMessage> {
    let descriptor = proto::descriptors().get_message_by_name(full_name)?;
    DynamicMessage::decode(descriptor, message.encode_to_vec().as_slice()).ok()
}

/// The one part of a oneof-only message that is set (a `Config`, a
/// `ModuleConfig`, a `Telemetry` variant): its name and its message.
pub fn set_part(message: &DynamicMessage) -> Option<(String, DynamicMessage)> {
    message.fields().find_map(|(field, value)| match value {
        Proto::Message(m) if field.containing_oneof().is_some() => {
            Some((field.name().to_owned(), m.clone()))
        }
        _ => None,
    })
}

/// A message's fields. With `only_set`, those set only: telemetry and a
/// node say what they have, settings say everything.
pub fn fields(message: &DynamicMessage, only_set: bool) -> Vec<Field> {
    message
        .descriptor()
        .fields()
        .filter_map(|field| self::field(message, &field, only_set))
        .collect()
}

fn field(message: &DynamicMessage, field: &FieldDescriptor, only_set: bool) -> Option<Field> {
    let said = said(field);
    let set = message.has_field(field);
    // A oneof's other parts, a deprecated field left alone, or a map: not
    // worth a line.
    if (!set && (only_set || said.deprecated || field.containing_oneof().is_some()))
        || field.is_map()
    {
        return None;
    }
    let value = message.get_field(field);
    let mut out = Field {
        name: field.name().to_owned(),
        label: said.label.unwrap_or_else(|| words(field.name())),
        value: Value::Null,
        unit: said
            .unit
            .or_else(|| unit_of(field.name()).map(str::to_owned)),
        help: said.description,
        secret: said.secret,
        set,
        hint: None,
        fields: Vec::new(),
    };
    if said.secret {
        if field.name() == "psk"
            && let Proto::Bytes(key) = value.as_ref()
        {
            out.set = !key.is_empty();
            out.hint = Some(psk_said(key).to_owned());
        }
        return Some(out);
    }
    match value.as_ref() {
        Proto::Message(m) => out.fields = fields(m, only_set),
        Proto::List(items) => {
            if let Some(Proto::Message(_)) = items.first() {
                out.fields = items
                    .iter()
                    .enumerate()
                    .filter_map(|(i, item)| match item {
                        Proto::Message(m) => Some(Field {
                            name: format!("{}[{i}]", field.name()),
                            label: format!("{} {}", out.label, i + 1),
                            value: Value::Null,
                            unit: None,
                            help: None,
                            secret: false,
                            set: true,
                            hint: None,
                            fields: fields(m, only_set),
                        }),
                        _ => None,
                    })
                    .collect();
            } else {
                out.value = Value::Array(items.iter().map(|v| scalar(field, v)).collect());
            }
        }
        other => {
            out.value = scalar(field, other);
            out.hint = hint(field.name(), &out.value);
        }
    }
    Some(out)
}

fn scalar(field: &FieldDescriptor, value: &Proto) -> Value {
    match value {
        Proto::Bool(b) => json!(b),
        Proto::I32(n) => json!(n),
        Proto::I64(n) => json!(n),
        Proto::U32(n) => json!(n),
        Proto::U64(n) => json!(n),
        Proto::F32(n) => json!((f64::from(*n) * 1e4).round() / 1e4),
        Proto::F64(n) => json!(n),
        Proto::String(s) => json!(s),
        Proto::Bytes(b) => json!(base64(b)),
        Proto::EnumNumber(n) => match field.kind() {
            Kind::Enum(e) => e
                .get_value(*n)
                .map_or_else(|| json!(n), |v| json!(v.name())),
            _ => json!(n),
        },
        Proto::Message(_) | Proto::List(_) | Proto::Map(_) => Value::Null,
    }
}

/// Some values say more in words.
fn hint(name: &str, value: &Value) -> Option<String> {
    let n = value.as_i64()?;
    match name {
        "latitude_i" | "longitude_i" if n != 0 => Some(format!("{:.7}°", n as f64 * 1e-7)),
        "time" | "timestamp" | "last_heard" | "rx_time" | "expire" if n > 1_000_000_000 => {
            chrono::DateTime::from_timestamp(n, 0)
                .map(|t| t.format("%Y-%m-%d %H:%M:%S UTC").to_string())
        }
        "uptime_seconds" if n > 0 => Some(crate::summary::duration(n as u64)),
        _ if name.ends_with("_secs") && n >= 60 => Some(crate::summary::duration(n as u64)),
        _ => None,
    }
}

/// What a channel key is, never what it says.
pub fn psk_said(key: &[u8]) -> &'static str {
    match key {
        [] | [0] => "none: not encrypted",
        [1] => "the default key: anybody reads it",
        [_] => "a well known key, derived from the default",
        _ => "a key of its own",
    }
}

/// Bytes as the apps show keys: standard base64.
fn base64(bytes: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ABC[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// The descriptor of a message by its full name, for its parts' order.
pub fn descriptor(full_name: &str) -> Option<MessageDescriptor> {
    proto::descriptors().get_message_by_name(full_name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto as pb;

    fn find<'a>(fields: &'a [Field], name: &str) -> &'a Field {
        fields
            .iter()
            .find(|f| f.name == name)
            .unwrap_or_else(|| panic!("no {name}"))
    }

    #[test]
    fn settings_say_everything_but_their_secrets() {
        let config = pb::Config {
            payload_variant: Some(pb::config::PayloadVariant::Network(
                pb::config::NetworkConfig {
                    wifi_enabled: true,
                    wifi_ssid: "casa".into(),
                    wifi_psk: "s3cret".into(),
                    ..Default::default()
                },
            )),
        };
        let (part, message) = set_part(&dynamic(&config, "meshtastic.Config").unwrap()).unwrap();
        assert_eq!(part, "network");
        let fields = fields(&message, false);
        let psk = find(&fields, "wifi_psk");
        assert!(psk.secret && psk.value.is_null(), "{psk:?}");
        assert!(!serde_json::to_string(&fields).unwrap().contains("s3cret"));
        assert_eq!(find(&fields, "wifi_ssid").value, "casa");
        // Unset fields are there too, as such.
        let ntp = find(&fields, "ntp_server");
        assert!(!ntp.set);
    }

    #[test]
    fn channel_keys_are_said_by_kind_only() {
        let channel = pb::Channel {
            index: 1,
            settings: Some(pb::ChannelSettings {
                psk: vec![7; 32],
                name: "Moire".into(),
                ..Default::default()
            }),
            role: pb::channel::Role::Secondary as i32,
        };
        let fields = fields(&dynamic(&channel, "meshtastic.Channel").unwrap(), false);
        assert_eq!(find(&fields, "role").value, "SECONDARY");
        let settings = find(&fields, "settings");
        let psk = find(&settings.fields, "psk");
        assert!(psk.secret && psk.value.is_null());
        assert_eq!(psk.hint.as_deref(), Some("a key of its own"));
        assert!(!serde_json::to_string(&fields).unwrap().contains("BwcH"));
    }

    #[test]
    fn telemetry_says_what_it_has_with_hints() {
        let telemetry = pb::Telemetry {
            time: 1_796_000_000,
            variant: Some(pb::telemetry::Variant::DeviceMetrics(pb::DeviceMetrics {
                battery_level: Some(90),
                uptime_seconds: Some(3700),
                ..Default::default()
            })),
        };
        let (part, message) =
            set_part(&dynamic(&telemetry, "meshtastic.Telemetry").unwrap()).unwrap();
        assert_eq!(part, "device_metrics");
        let fields = fields(&message, true);
        assert_eq!(fields.len(), 2, "{fields:?}");
        assert_eq!(
            find(&fields, "uptime_seconds").hint.as_deref(),
            Some("1h 1m")
        );
    }

    #[test]
    fn base64_as_the_apps_write_keys() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }
}
