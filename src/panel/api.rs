//! What the panel reads: the core's view of the radio, its clients and the
//! nodes it caches, asked to the core itself; and the messages and client
//! identities the database keeps, read from it.

use std::convert::Infallible;
use std::time::Duration;

use crate::proto as pb;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use futures::Stream;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::oneshot;
use utoipa::{IntoParams, ToSchema};
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use super::AppState;
use super::reflect::{self, Field};
use crate::activity;
use crate::core::{self, Command, CommandError, Encryption, RadioState};
use crate::proto as pb_all;
use crate::traffic;

/// How long the core may take to answer before the panel gives up.
const CORE_TIMEOUT: Duration = Duration::from_secs(5);

/// Messages a page has when none is asked for, and the most it may have.
const PAGE: u32 = 50;
const PAGE_MAX: u32 = 500;

pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(version))
        .routes(routes!(radio))
        .routes(routes!(clients))
        .routes(routes!(nodes))
        .routes(routes!(messages))
        .routes(routes!(events))
        .routes(routes!(resync))
        .routes(routes!(set_time))
        .routes(routes!(reboot))
        .routes(routes!(remove_node, node_detail))
        .routes(routes!(node_contact))
        .routes(routes!(reset_nodes))
        .routes(routes!(database))
        .routes(routes!(vacuum))
        .routes(routes!(backup))
        .routes(routes!(delete_messages))
        .routes(routes!(forget_client))
        .routes(routes!(packets))
        .routes(routes!(packet))
        .routes(routes!(stats))
        .routes(routes!(history))
        .routes(routes!(history_csv))
        .routes(routes!(health))
        .routes(routes!(config))
        .routes(routes!(contact))
        .routes(routes!(activity))
}

/// Why a request failed.
#[derive(Debug, Clone, Copy, Serialize, ToSchema)]
#[serde(tag = "error", rename_all = "snake_case")]
pub enum ApiError {
    /// The token is missing or wrong.
    Unauthorized,
    /// The core did not answer in time.
    CoreUnavailable,
    /// The database could not be read or changed.
    Database,
    /// There is no radio session to do it in.
    RadioDown,
    /// No such node in the radio's node database.
    UnknownNode,
    /// The radio itself cannot be removed from its node database.
    OwnNode,
    /// No such app, by port.
    UnknownClient,
    /// A node is given as `!1234abcd` or its number.
    BadNode,
    /// The radio has not said yet who it is, or has no public key, which
    /// the apps want of a contact.
    NoContact,
    /// No such packet in the log: never, or gone from it.
    UnknownPacket,
    /// A history's step is a whole number of hours, its offset within
    /// 14 hours, and it spans 2000 steps at most.
    BadSpan,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = match self {
            ApiError::Unauthorized => StatusCode::UNAUTHORIZED,
            ApiError::CoreUnavailable => StatusCode::SERVICE_UNAVAILABLE,
            ApiError::Database => StatusCode::INTERNAL_SERVER_ERROR,
            ApiError::RadioDown => StatusCode::CONFLICT,
            ApiError::UnknownNode
            | ApiError::UnknownClient
            | ApiError::NoContact
            | ApiError::UnknownPacket => StatusCode::NOT_FOUND,
            ApiError::OwnNode | ApiError::BadNode | ApiError::BadSpan => StatusCode::BAD_REQUEST,
        };
        (status, Json(self)).into_response()
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        tracing::warn!(error = format_args!("{e:#}"), "panel: database read failed");
        ApiError::Database
    }
}

/// Ask the core something and wait for its answer.
async fn ask<T>(
    state: &AppState,
    query: impl FnOnce(oneshot::Sender<T>) -> core::Query,
) -> Result<T, ApiError> {
    let (tx, rx) = oneshot::channel();
    state
        .queries
        .send(query(tx))
        .map_err(|_| ApiError::CoreUnavailable)?;
    match tokio::time::timeout(CORE_TIMEOUT, rx).await {
        Ok(Ok(answer)) => Ok(answer),
        _ => Err(ApiError::CoreUnavailable),
    }
}

/// A node number as Meshtastic writes it: `!` and eight hex digits.
fn node_id(num: u32) -> String {
    format!("!{num:08x}")
}

// --- Version ---

#[derive(Serialize, ToSchema)]
pub struct Version {
    /// The release number, or `dev` for a local build.
    version: &'static str,
    /// The commit built, short; a `+` after it means changes not committed.
    commit: Option<&'static str>,
}

/// What is answering.
#[utoipa::path(get, path = "/version", tag = "meta",
    responses((status = 200, body = Version)))]
async fn version() -> Json<Version> {
    Json(Version {
        version: crate::cli::VERSION,
        commit: crate::cli::COMMIT,
    })
}

// --- Radio ---

#[derive(Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RadioStateDto {
    /// Trying to connect.
    Connecting,
    /// Connected, reading its configuration for the first time.
    Syncing,
    /// Connected and its configuration cached: apps are served.
    Up,
    /// Lost or never reached; waiting to try again.
    Waiting,
}

impl From<RadioState> for RadioStateDto {
    fn from(state: RadioState) -> Self {
        match state {
            RadioState::Connecting => Self::Connecting,
            RadioState::Syncing => Self::Syncing,
            RadioState::Up => Self::Up,
            RadioState::Waiting => Self::Waiting,
        }
    }
}

#[derive(Serialize, ToSchema)]
pub struct RadioClock {
    /// The splitter's unix time when the last packet said it.
    at: i64,
    /// The radio's unix time then; `null` if it has no time it trusts
    /// (it stamps its packets 0).
    time: Option<i64>,
    /// How far the radio is ahead of the splitter, in seconds; behind if
    /// negative, `null` if it has no time.
    ahead: Option<i64>,
}

#[derive(Serialize, ToSchema)]
pub struct Radio {
    /// How it is reached: `serial <path>@<baud>` or `tcp <host>:<port>`.
    backend: String,
    #[schema(inline)]
    state: RadioStateDto,
    /// Why the last attempt failed, while waiting to try again.
    last_error: Option<String>,
    /// Unix time of the next attempt, while waiting.
    next_attempt: Option<i64>,
    /// Unix time the current session got its configuration at, while up.
    up_since: Option<i64>,
    /// Reading its configuration again right now; apps keep being served
    /// the previous copy meanwhile.
    syncing: bool,
    /// Times the radio was lost since the splitter started.
    losses: u32,
    /// Its clock, as the receive time it stamps on the packets it hands
    /// over says; once one came.
    clock: Option<RadioClock>,
    /// The local node, once its configuration was read.
    node: Option<LocalNode>,
    /// Nodes in its node database.
    nodes: usize,
    queue: RadioQueue,
    /// Its channels in use.
    channels: Vec<Channel>,
    /// `EU_868`, `US`...
    region: Option<String>,
    /// `LongFast`, `MediumSlow`...; `null` for custom LoRa settings.
    preset: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct Channel {
    index: u32,
    /// Its name, or the preset's if it has none, as the apps show it.
    name: String,
    primary: bool,
    #[schema(inline)]
    encryption: EncryptionDto,
    /// Sends what it hears on it to MQTT.
    uplink: bool,
    /// Puts what MQTT has on it on the air.
    downlink: bool,
}

/// How a channel is encrypted; its key is never told.
#[derive(Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum EncryptionDto {
    /// Not encrypted.
    None,
    /// The well known default key: anybody reads it.
    Default,
    /// One of the well known keys derived from the default.
    Simple,
    /// A key of its own.
    Key,
}

#[derive(Serialize, ToSchema)]
pub struct LocalNode {
    num: u32,
    id: String,
    long_name: Option<String>,
    short_name: Option<String>,
    firmware: Option<String>,
    hw_model: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct RadioQueue {
    /// Free slots in the radio's TX queue, as it last said.
    free: u32,
    /// Size of the radio's TX queue.
    max: u32,
    /// App packets the splitter holds until the radio takes them.
    waiting: usize,
}

/// The physical radio, as the splitter sees it.
#[utoipa::path(get, path = "/radio", tag = "radio",
    responses((status = 200, body = Radio), (status = 503, body = ApiError)))]
async fn radio(State(state): State<AppState>) -> Result<Json<Radio>, ApiError> {
    let view = ask(&state, core::Query::Radio).await?;
    Ok(Json(Radio {
        backend: view.backend,
        state: view.state.into(),
        last_error: view.last_error,
        next_attempt: view.next_attempt,
        up_since: view.up_since,
        syncing: view.syncing,
        losses: view.losses,
        clock: view.clock.map(|(at, ahead)| RadioClock {
            at,
            time: ahead.map(|ahead| at + ahead),
            ahead,
        }),
        node: view.my_node_num.map(|num| LocalNode {
            num,
            id: node_id(num),
            long_name: view.long_name,
            short_name: view.short_name,
            firmware: view.firmware,
            hw_model: view.hw_model,
        }),
        nodes: view.nodes,
        queue: RadioQueue {
            free: view.queue_free,
            max: view.queue_max,
            waiting: view.waiting,
        },
        channels: view
            .channels
            .into_iter()
            .map(|c| Channel {
                index: c.index,
                name: c.name,
                primary: c.primary,
                encryption: match c.encryption {
                    Encryption::None => EncryptionDto::None,
                    Encryption::Default => EncryptionDto::Default,
                    Encryption::Simple => EncryptionDto::Simple,
                    Encryption::Key => EncryptionDto::Key,
                },
                uplink: c.uplink,
                downlink: c.downlink,
            })
            .collect(),
        region: view.region,
        preset: view.preset,
    }))
}

// --- Clients ---

#[derive(Serialize, ToSchema)]
pub struct Client {
    /// The frontend port, the identity of an app: each app gets its own.
    port: u16,
    /// Whether the splitter listens on it (it may remember ports it no
    /// longer listens on).
    listening: bool,
    /// The last message it saw; `null` if it never connected.
    last_seen_id: Option<i64>,
    /// Unix time it last connected at.
    last_connected_at: Option<i64>,
    /// Messages it will get the next time it connects.
    missed: i64,
    /// Its connections right now.
    connections: Vec<Connection>,
}

#[derive(Serialize, ToSchema)]
pub struct Connection {
    id: u64,
    /// Where it connects from.
    peer: String,
    /// Unix time it connected at.
    connected_at: i64,
    /// Done reading the configuration, so it gets traffic.
    ready: bool,
}

/// The apps: every frontend port, with what the database remembers of it
/// and its connections right now.
#[utoipa::path(get, path = "/clients", tag = "clients",
    responses((status = 200, body = [Client]), (status = 503, body = ApiError)))]
async fn clients(State(state): State<AppState>) -> Result<Json<Vec<Client>>, ApiError> {
    let connections = ask(&state, core::Query::Connections).await?;
    let known = state.store.known_clients().await?;

    let mut ports: Vec<u16> = state.ports.to_vec();
    ports.extend(known.iter().filter_map(|k| u16::try_from(k.port).ok()));
    ports.extend(connections.iter().map(|c| c.port));
    ports.sort_unstable();
    ports.dedup();

    Ok(Json(
        ports
            .into_iter()
            .map(|port| {
                let known = known.iter().find(|k| k.port == i64::from(port));
                Client {
                    port,
                    listening: state.ports.contains(&port),
                    last_seen_id: known.map(|k| k.last_seen_id),
                    last_connected_at: known.map(|k| k.last_connected_at),
                    missed: known.map_or(0, |k| k.missed),
                    connections: connections
                        .iter()
                        .filter(|c| c.port == port)
                        .map(|c| Connection {
                            id: c.id,
                            peer: c.peer.to_string(),
                            connected_at: c.connected_at,
                            ready: c.ready,
                        })
                        .collect(),
                }
            })
            .collect(),
    ))
}

// --- Nodes ---

#[derive(Serialize, ToSchema)]
pub struct Node {
    num: u32,
    id: String,
    long_name: Option<String>,
    short_name: Option<String>,
    hw_model: Option<String>,
    role: Option<String>,
    /// Whether it is the radio itself.
    local: bool,
    /// Unix time it was last heard at.
    last_heard: Option<u32>,
    snr: Option<f32>,
    hops_away: Option<u32>,
    via_mqtt: bool,
    battery_level: Option<u32>,
    voltage: Option<f32>,
    position: Option<Position>,
    /// Marked as a favourite in the radio.
    favorite: bool,
    /// Ignored by the radio: what it sends is dropped.
    ignored: bool,
    /// Whether the radio said it keeps it when its node database was last
    /// read; `false` for one only heard since, that it may not have.
    confirmed: bool,
    /// Whether it can be shared as a contact: the radio has its public key.
    shareable: bool,
}

#[derive(Serialize, ToSchema)]
pub struct Position {
    latitude: f64,
    longitude: f64,
    altitude: Option<i32>,
}

/// The nodes in the radio's node database, as the splitter keeps it up to
/// date from what it hears, in the radio's order.
#[utoipa::path(get, path = "/nodes", tag = "nodes",
    responses((status = 200, body = [Node]), (status = 503, body = ApiError)))]
async fn nodes(State(state): State<AppState>) -> Result<Json<Vec<Node>>, ApiError> {
    let radio = ask(&state, core::Query::Radio).await?;
    let nodes = ask(&state, core::Query::Nodes).await?;
    Ok(Json(
        nodes
            .into_iter()
            .map(|(n, confirmed)| node(n, confirmed, radio.my_node_num))
            .collect(),
    ))
}

fn node(n: pb::NodeInfo, confirmed: bool, my_node_num: Option<u32>) -> Node {
    let user = n.user.unwrap_or_default();
    let named = |s: String| (!s.is_empty()).then_some(s);
    let metrics = n.device_metrics.unwrap_or_default();
    let shareable = !user.public_key.is_empty();
    Node {
        shareable,
        num: n.num,
        id: node_id(n.num),
        long_name: named(user.long_name),
        short_name: named(user.short_name),
        hw_model: pb::HardwareModel::try_from(user.hw_model)
            .ok()
            .filter(|hw| *hw != pb::HardwareModel::Unset)
            .map(|hw| hw.as_str_name().to_owned()),
        role: pb::config::device_config::Role::try_from(user.role)
            .ok()
            .map(|role| role.as_str_name().to_owned()),
        local: Some(n.num) == my_node_num,
        last_heard: (n.last_heard != 0).then_some(n.last_heard),
        snr: (n.snr != 0.0).then_some(n.snr),
        hops_away: n.hops_away,
        via_mqtt: n.via_mqtt,
        battery_level: metrics.battery_level,
        voltage: metrics.voltage,
        position: n.position.and_then(|p| {
            Some(Position {
                latitude: f64::from(p.latitude_i?) * 1e-7,
                longitude: f64::from(p.longitude_i?) * 1e-7,
                altitude: p.altitude,
            })
        }),
        confirmed,
        favorite: n.is_favorite,
        ignored: n.is_ignored,
    }
}

// --- Messages ---

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct Page {
    /// Only messages older than this id: the `id` of the last one of the
    /// previous page.
    before: Option<i64>,
    /// How many, 50 if not given, 500 at most.
    limit: Option<u32>,
}

#[derive(Serialize, ToSchema)]
pub struct Message {
    id: i64,
    /// Unix time the splitter got it at.
    received_at: i64,
    from: u32,
    from_id: String,
    to: u32,
    to_id: String,
    channel: u32,
    packet_id: u32,
    text: String,
    /// The port of the app that sent it through the splitter; `null` if it
    /// came from the mesh.
    sent_by_port: Option<u16>,
    /// The `packet_id` of the message it answers, or reacts to.
    reply_to: Option<u32>,
    /// A reaction to `reply_to`: its text is the emoji.
    emoji: bool,
}

/// What a kept message answers, and whether it is a reaction, as its frame
/// says.
fn answers(frame: &[u8]) -> (Option<u32>, bool) {
    use pb_all::from_radio::PayloadVariant as F;
    use pb_all::mesh_packet::PayloadVariant as P;
    use prost::Message as _;
    let data = pb_all::FromRadio::decode(frame)
        .ok()
        .and_then(|f| match f.payload_variant {
            Some(F::Packet(p)) => match p.payload_variant {
                Some(P::Decoded(data)) => Some(data),
                _ => None,
            },
            _ => None,
        });
    match data {
        Some(d) if d.reply_id != 0 => (Some(d.reply_id), d.emoji != 0),
        _ => (None, false),
    }
}

/// The text messages the splitter keeps for the apps that were away,
/// newest first.
#[utoipa::path(get, path = "/messages", tag = "messages", params(Page),
    responses((status = 200, body = [Message]), (status = 500, body = ApiError)))]
async fn messages(
    State(state): State<AppState>,
    Query(page): Query<Page>,
) -> Result<Json<Vec<Message>>, ApiError> {
    let limit = page.limit.unwrap_or(PAGE).clamp(1, PAGE_MAX);
    let rows = state.store.recent_messages(page.before, limit).await?;
    // Stored as SQLite integers; they were u32 and u16 going in.
    Ok(Json(
        rows.into_iter()
            .map(|m| {
                let (reply_to, emoji) = answers(&m.frame);
                Message {
                    id: m.id,
                    received_at: m.received_at,
                    from: m.from_node as u32,
                    from_id: node_id(m.from_node as u32),
                    to: m.to_node as u32,
                    to_id: node_id(m.to_node as u32),
                    channel: m.channel as u32,
                    packet_id: m.packet_id as u32,
                    text: m.text,
                    sent_by_port: m.origin_port.map(|p| p as u16),
                    reply_to,
                    emoji,
                }
            })
            .collect(),
    ))
}

// --- Events ---

/// What changed, as the stream names it: ask again for what it names.
fn sse_event(event: core::Event) -> SseEvent {
    match event {
        core::Event::Radio => SseEvent::default().event("radio").data("{}"),
        core::Event::Clients => SseEvent::default().event("clients").data("{}"),
        core::Event::Nodes => SseEvent::default().event("nodes").data("{}"),
        core::Event::Message(id) => SseEvent::default()
            .event("message")
            .data(serde_json::json!({ "id": id }).to_string()),
        core::Event::Packet(seq) => SseEvent::default()
            .event("packet")
            .data(serde_json::json!({ "seq": seq }).to_string()),
    }
}

fn activity_event(seq: u64) -> SseEvent {
    SseEvent::default()
        .event("activity")
        .data(serde_json::json!({ "seq": seq }).to_string())
}

fn resync_event() -> SseEvent {
    SseEvent::default().event("resync").data("{}")
}

/// What changes, as it changes, as server-sent events: `radio`, `clients`
/// and `nodes` when what `/radio`, `/clients` or `/nodes` answer changed;
/// `message`, with its `id`, when a text message was stored; `packet` and
/// `activity`, with their `seq`, when the packet log or the splitter's
/// activity log grew; and `resync`,
/// first and whenever this stream fell behind, to read everything again.
/// Their data is a JSON object. Several of a kind may come in a row: read
/// again once per moment, not once per event.
#[utoipa::path(get, path = "/events", tag = "events",
    responses((status = 200, content_type = "text/event-stream", body = String,
        description = "Server-sent events")))]
async fn events(
    State(state): State<AppState>,
) -> Sse<impl Stream<Item = Result<SseEvent, Infallible>>> {
    let rx = state.events.subscribe();
    let changes = futures::stream::unfold(rx, |mut rx| async move {
        let event = match rx.recv().await {
            Ok(event) => sse_event(event),
            Err(RecvError::Lagged(_)) => resync_event(),
            Err(RecvError::Closed) => return None,
        };
        Some((Ok(event), rx))
    });
    let activity = futures::stream::unfold(state.activity.subscribe(), |mut rx| async move {
        let event = match rx.recv().await {
            Ok(seq) => activity_event(seq),
            Err(RecvError::Lagged(_)) => resync_event(),
            Err(RecvError::Closed) => return None,
        };
        Some((Ok(event), rx))
    });
    let first = futures::stream::once(async { Ok(resync_event()) });
    let changes = futures::stream::select(changes, activity);
    Sse::new(futures::StreamExt::chain(first, changes)).keep_alive(KeepAlive::default())
}

// --- Commands ---

impl From<CommandError> for ApiError {
    fn from(e: CommandError) -> Self {
        match e {
            CommandError::RadioDown => ApiError::RadioDown,
            CommandError::UnknownNode => ApiError::UnknownNode,
            CommandError::OwnNode => ApiError::OwnNode,
        }
    }
}

/// Ask the core to do something; 202 once it is under way.
async fn command(state: &AppState, command: Command) -> Result<StatusCode, ApiError> {
    let done = ask(state, |reply| core::Query::Command(command, reply)).await?;
    done?;
    Ok(StatusCode::ACCEPTED)
}

/// Read the radio's configuration and node database again. Apps keep being
/// served the previous copy until it is done.
#[utoipa::path(post, path = "/radio/resync", tag = "radio",
    responses((status = 202, description = "Asked for"), (status = 409, body = ApiError)))]
async fn resync(State(state): State<AppState>) -> Result<StatusCode, ApiError> {
    command(&state, Command::Resync).await
}

/// Set the radio's clock to the splitter's.
#[utoipa::path(post, path = "/radio/time", tag = "radio",
    responses((status = 202, description = "Sent to the radio"), (status = 409, body = ApiError)))]
async fn set_time(State(state): State<AppState>) -> Result<StatusCode, ApiError> {
    command(&state, Command::SetTime).await
}

/// Reboot the radio, in two seconds. The splitter loses it, closes the
/// apps' connections and reconnects as soon as it is back.
#[utoipa::path(post, path = "/radio/reboot", tag = "radio",
    responses((status = 202, description = "Sent to the radio"), (status = 409, body = ApiError)))]
async fn reboot(State(state): State<AppState>) -> Result<StatusCode, ApiError> {
    command(&state, Command::Reboot).await
}

/// A node as the path gives it: `!1234abcd`, `1234abcd` with the `!`, or
/// its number in decimal.
fn parse_node(given: &str) -> Result<u32, ApiError> {
    match given.strip_prefix('!') {
        Some(hex) => u32::from_str_radix(hex, 16).ok(),
        None => given.parse().ok(),
    }
    .ok_or(ApiError::BadNode)
}

/// Remove a node from the radio's node database. It comes back if it is
/// heard again.
#[utoipa::path(delete, path = "/nodes/{node}", tag = "nodes",
    params(("node" = String, Path, description = "`!1234abcd` or its number")),
    responses((status = 202, description = "Sent to the radio"),
        (status = 400, body = ApiError), (status = 404, body = ApiError),
        (status = 409, body = ApiError)))]
async fn remove_node(
    State(state): State<AppState>,
    Path(node): Path<String>,
) -> Result<StatusCode, ApiError> {
    command(&state, Command::RemoveNode(parse_node(&node)?)).await
}

/// Empty the radio's node database, keeping its favourites. It fills up
/// again as nodes are heard.
#[utoipa::path(post, path = "/nodes/reset", tag = "nodes",
    responses((status = 202, description = "Sent to the radio"), (status = 409, body = ApiError)))]
async fn reset_nodes(State(state): State<AppState>) -> Result<StatusCode, ApiError> {
    command(&state, Command::ResetNodeDb).await
}

// --- Database ---

#[derive(Serialize, ToSchema)]
pub struct Database {
    /// Its size on disk, in bytes.
    size: i64,
    /// Of it, bytes freed and not given back yet: a vacuum gives them back.
    free: i64,
    messages: i64,
    /// Unix times the oldest and the newest message kept arrived at.
    oldest_message: Option<i64>,
    newest_message: Option<i64>,
    /// App identities (ports) it remembers.
    clients: i64,
    /// Hours of figures kept for the panel's charts, and when the first
    /// of them starts (unix time).
    hours: i64,
    first_hour: Option<i64>,
}

/// What the splitter's database holds.
#[utoipa::path(get, path = "/database", tag = "database",
    responses((status = 200, body = Database), (status = 500, body = ApiError)))]
async fn database(State(state): State<AppState>) -> Result<Json<Database>, ApiError> {
    let stats = state.store.stats().await?;
    Ok(Json(Database {
        size: stats.size,
        free: stats.free,
        messages: stats.messages,
        oldest_message: stats.oldest,
        newest_message: stats.newest,
        clients: stats.clients,
        hours: stats.hours,
        first_hour: stats.first_hour,
    }))
}

/// Rebuild the database, giving all the space freed back to the disk.
/// While it runs the splitter waits to store messages.
#[utoipa::path(post, path = "/database/vacuum", tag = "database",
    responses((status = 200, body = Database), (status = 500, body = ApiError)))]
async fn vacuum(State(state): State<AppState>) -> Result<Json<Database>, ApiError> {
    state.store.vacuum().await?;
    database(State(state)).await
}

/// A copy of the database as it is now: an SQLite file.
#[utoipa::path(get, path = "/database/backup", tag = "database",
    responses((status = 200, content_type = "application/vnd.sqlite3", body = Vec<u8>,
        description = "The database"), (status = 500, body = ApiError)))]
async fn backup(State(state): State<AppState>) -> Result<Response, ApiError> {
    let bytes = state.store.backup().await?;
    let name = chrono::Local::now().format("tasticsplitter-%Y%m%d-%H%M%S.db");
    Ok((
        [
            (header::CONTENT_TYPE, "application/vnd.sqlite3".to_owned()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{name}\""),
            ),
        ],
        bytes,
    )
        .into_response())
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct OlderThan {
    /// Only those that arrived more than this many days ago; all if not
    /// given.
    older_than_days: Option<u32>,
    /// Only a node's, `!1234abcd` or its number: those it sent and those
    /// sent to it alone.
    node: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct Deleted {
    deleted: u64,
}

/// Delete messages kept for the apps: those older than some days, or all;
/// only a node's, if given. The apps that were away will not get them.
#[utoipa::path(delete, path = "/messages", tag = "messages", params(OlderThan),
    responses((status = 200, body = Deleted), (status = 400, body = ApiError),
        (status = 500, body = ApiError)))]
async fn delete_messages(
    State(state): State<AppState>,
    Query(older): Query<OlderThan>,
) -> Result<Json<Deleted>, ApiError> {
    let before = older
        .older_than_days
        .map(|days| chrono::Utc::now().timestamp() - i64::from(days) * 86_400);
    let node = older.node.as_deref().map(parse_node).transpose()?;
    let deleted = state.store.delete_messages(before, node).await?;
    tracing::info!(
        deleted,
        older_than_days = older.older_than_days,
        node,
        "panel: messages deleted"
    );
    let _ = state.events.send(core::Event::Clients);
    Ok(Json(Deleted { deleted }))
}

/// Forget an app identity: if an app connects to that port again it is
/// treated as new, and gets nothing of what came meanwhile.
#[utoipa::path(delete, path = "/clients/{port}", tag = "clients",
    params(("port" = u16, Path, description = "Its frontend port")),
    responses((status = 204, description = "Forgotten"), (status = 404, body = ApiError),
        (status = 500, body = ApiError)))]
async fn forget_client(
    State(state): State<AppState>,
    Path(port): Path<u16>,
) -> Result<StatusCode, ApiError> {
    if !state.store.forget_client(port).await? {
        return Err(ApiError::UnknownClient);
    }
    tracing::info!(port, "panel: client forgotten");
    let _ = state.events.send(core::Event::Clients);
    Ok(StatusCode::NO_CONTENT)
}

// --- Traffic ---

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct PacketsQuery {
    /// Only packets before this place in the log: the `seq` of the last
    /// one of the previous page.
    before: Option<u64>,
    /// Only packets after this place: the newest `seq` already had.
    after: Option<u64>,
    /// How many, 100 if not given, 2000 at most.
    limit: Option<usize>,
    /// Only this port: `TEXT_MESSAGE`, `POSITION`... or `ENCRYPTED`.
    port: Option<String>,
    /// Only packets from or to this node, `!1234abcd` or its number.
    node: Option<String>,
    /// Not the packets this node sent, `!1234abcd` or its number: the
    /// radio's own, to see only the others'.
    not_from: Option<String>,
    /// Only packets from `mesh`, `local` (the radio), `app` or `panel`.
    origin: Option<String>,
    /// Only packets on this channel index.
    channel: Option<u32>,
}

/// The last packets that went through the splitter, heard or sent,
/// newest first. Kept in memory: the log starts empty on every start.
#[utoipa::path(get, path = "/packets", tag = "traffic", params(PacketsQuery),
    responses((status = 200, body = [traffic::Packet]), (status = 400, body = ApiError),
        (status = 503, body = ApiError)))]
async fn packets(
    State(state): State<AppState>,
    Query(q): Query<PacketsQuery>,
) -> Result<Json<Vec<traffic::Packet>>, ApiError> {
    let filter = traffic::Filter {
        before: q.before,
        after: q.after,
        limit: q.limit.unwrap_or(100).clamp(1, traffic::LOG_MAX),
        port: q.port.filter(|p| !p.is_empty()),
        node: q
            .node
            .as_deref()
            .filter(|n| !n.is_empty())
            .map(parse_node)
            .transpose()?,
        not_from: q
            .not_from
            .as_deref()
            .filter(|n| !n.is_empty())
            .map(parse_node)
            .transpose()?,
        origin: q.origin.filter(|o| !o.is_empty()),
        channel: q.channel,
    };
    Ok(Json(
        ask(&state, |tx| core::Query::Packets(filter, tx)).await?,
    ))
}

/// What went through since the splitter started: by port, channel, node,
/// hops and hour, and what became of what the apps sent.
#[utoipa::path(get, path = "/stats", tag = "traffic",
    responses((status = 200, body = traffic::Stats), (status = 503, body = ApiError)))]
async fn stats(State(state): State<AppState>) -> Result<Json<traffic::Stats>, ApiError> {
    Ok(Json(ask(&state, core::Query::Stats).await?))
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct Span {
    /// Unix time to start from; a day ago if not given.
    since: Option<i64>,
    /// Seconds each step adds up: a whole number of hours, an hour if not
    /// given.
    step: Option<i64>,
    /// Seconds east of UTC the steps are counted in, so days start at
    /// local midnight: 7200 for UTC+2. 0 if not given.
    offset: Option<i64>,
}

/// The figures of a stretch of time, added up.
#[derive(Serialize, ToSchema)]
pub struct Step {
    /// Unix time it starts at.
    start: i64,
    /// Packets heard from the mesh and said by the radio.
    heard: i64,
    /// Packets the apps and the panel sent.
    sent: i64,
    /// Average battery percent, `null` with no report (or on power).
    battery: Option<f64>,
    battery_reports: i64,
    /// Average channel utilization percent, `null` with no report.
    util: Option<f64>,
    util_reports: i64,
    /// Average airtime of the radio's own transmissions, percent.
    air_tx: Option<f64>,
}

/// The kept figures, step by step.
#[derive(Serialize, ToSchema)]
pub struct History {
    /// When the first hour kept starts (unix time); `null` with none.
    first: Option<i64>,
    /// Seconds a step adds up.
    step: i64,
    /// Oldest first. A step missing is one the splitter was not running
    /// in, not one with nothing heard.
    steps: Vec<Step>,
}

/// Traffic, battery and channel use, an hour at a time as the splitter
/// keeps them (as long as `--stats-retention-days` says), added up in
/// longer steps if asked.
#[utoipa::path(get, path = "/stats/history", tag = "traffic", params(Span),
    responses((status = 200, body = History), (status = 400, body = ApiError),
        (status = 500, body = ApiError), (status = 503, body = ApiError)))]
async fn history(
    State(state): State<AppState>,
    Query(span): Query<Span>,
) -> Result<Json<History>, ApiError> {
    const HOUR: i64 = 3600;
    let now = chrono::Utc::now().timestamp();
    let step = span.step.unwrap_or(HOUR);
    let since = span.since.unwrap_or(now - 24 * HOUR);
    let offset = span.offset.unwrap_or(0);
    if step < HOUR || step % HOUR != 0 || offset.abs() > 14 * HOUR || (now - since) / step > 2000 {
        return Err(ApiError::BadSpan);
    }
    // The hours going on are written first, to count to this very moment.
    let live = ask(&state, core::Query::Hours).await?;
    state.store.save_hours(&live).await?;
    let mean = |sum: f64, n: i64| (n > 0).then(|| sum / n as f64);
    let steps = state
        .store
        .hours(since, step, offset)
        .await?
        .into_iter()
        .map(|r| Step {
            start: r.start,
            heard: r.heard,
            sent: r.sent,
            battery: mean(r.battery_sum, r.battery_n),
            battery_reports: r.battery_n,
            util: mean(r.util_sum, r.util_n),
            util_reports: r.util_n,
            air_tx: mean(r.air_sum, r.air_n),
        })
        .collect();
    Ok(Json(History {
        first: state.store.first_hour().await?,
        step,
        steps,
    }))
}

/// Every hour kept, as CSV: when it starts (UTC), packets heard and
/// sent, and the averages of battery, channel use and own airtime with
/// how many reports went into them (empty with none).
#[utoipa::path(get, path = "/stats/history.csv", tag = "traffic",
    responses((status = 200, content_type = "text/csv", body = String,
        description = "One row an hour, oldest first"),
        (status = 500, body = ApiError), (status = 503, body = ApiError)))]
async fn history_csv(State(state): State<AppState>) -> Result<Response, ApiError> {
    use std::fmt::Write as _;
    let live = ask(&state, core::Query::Hours).await?;
    state.store.save_hours(&live).await?;
    let mean = |sum: f64, n: i64| {
        if n > 0 {
            format!("{:.2}", sum / n as f64)
        } else {
            String::new()
        }
    };
    let mut csv = String::from(
        "start,heard,sent,battery,battery_reports,util,util_reports,air_tx,air_tx_reports\r\n",
    );
    for h in state.store.hours(0, 3600, 0).await? {
        let start = chrono::DateTime::from_timestamp(h.start, 0)
            .map(|t| t.format("%Y-%m-%dT%H:%M:%SZ").to_string())
            .unwrap_or_default();
        let _ = write!(
            csv,
            "{start},{},{},{},{},{},{},{},{}\r\n",
            h.heard,
            h.sent,
            mean(h.battery_sum, h.battery_n),
            h.battery_n,
            mean(h.util_sum, h.util_n),
            h.util_n,
            mean(h.air_sum, h.air_n),
            h.air_n,
        );
    }
    let name = chrono::Local::now().format("tasticsplitter-hours-%Y%m%d.csv");
    Ok((
        [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8".to_owned()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{name}\""),
            ),
        ],
        csv,
    )
        .into_response())
}

/// The radio's reports on itself since the splitter started (local stats
/// and device metrics), oldest first.
#[utoipa::path(get, path = "/radio/health", tag = "radio",
    responses((status = 200, body = traffic::Health), (status = 503, body = ApiError)))]
async fn health(State(state): State<AppState>) -> Result<Json<traffic::Health>, ApiError> {
    Ok(Json(ask(&state, core::Query::Health).await?))
}

/// A packet opened: what the log says of it, and all it carries.
#[derive(Serialize, ToSchema)]
pub struct PacketDetail {
    #[serde(flatten)]
    packet: traffic::Packet,
    /// Its header, field by field, as the protobufs have it (the payload
    /// apart).
    header: Vec<Field>,
    /// The message its payload is, `meshtastic.Position`..., when known.
    payload_type: Option<String>,
    /// Its payload, field by field, when it is a message.
    payload: Vec<Field>,
    /// Its payload, when it is text.
    text: Option<String>,
    /// Its payload's bytes, or the encrypted ones, in hex.
    bytes: String,
}

/// One packet of the log, opened, by its place in it.
#[utoipa::path(get, path = "/packets/{seq}", tag = "traffic",
    params(("seq" = u64, Path, description = "Its place in the log")),
    responses((status = 200, body = PacketDetail), (status = 404, body = ApiError),
        (status = 503, body = ApiError)))]
async fn packet(
    State(state): State<AppState>,
    Path(seq): Path<u64>,
) -> Result<Json<PacketDetail>, ApiError> {
    let packet = ask(&state, |tx| core::Query::Packet(seq, tx))
        .await?
        .ok_or(ApiError::UnknownPacket)?;
    Ok(Json(packet_detail(packet)))
}

/// The message each port carries, as the protobufs name it; text ports
/// carry text.
fn payload_type(port: pb::PortNum) -> Option<&'static str> {
    use pb::PortNum as P;
    Some(match port {
        P::PositionApp => "meshtastic.Position",
        P::NodeinfoApp => "meshtastic.User",
        P::RoutingApp => "meshtastic.Routing",
        P::AdminApp => "meshtastic.AdminMessage",
        P::TelemetryApp => "meshtastic.Telemetry",
        P::TracerouteApp => "meshtastic.RouteDiscovery",
        P::NeighborinfoApp => "meshtastic.NeighborInfo",
        P::WaypointApp => "meshtastic.Waypoint",
        P::StoreForwardApp => "meshtastic.StoreAndForward",
        P::PaxcounterApp => "meshtastic.Paxcount",
        P::MapReportApp => "meshtastic.MapReport",
        P::RemoteHardwareApp => "meshtastic.HardwareMessage",
        _ => return None,
    })
}

const TEXT_PORTS: [pb::PortNum; 5] = [
    pb::PortNum::TextMessageApp,
    pb::PortNum::DetectionSensorApp,
    pb::PortNum::AlertApp,
    pb::PortNum::RangeTestApp,
    pb::PortNum::ReplyApp,
];

fn packet_detail(packet: traffic::Packet) -> PacketDetail {
    use pb::mesh_packet::PayloadVariant as V;
    let mut header = packet.raw.clone();
    let (bytes, decoded) = match &mut header.payload_variant {
        Some(V::Decoded(data)) => {
            let payload = std::mem::take(&mut data.payload);
            (payload, Some(data.portnum))
        }
        Some(V::Encrypted(bytes)) => (std::mem::take(bytes), None),
        None => (Vec::new(), None),
    };
    let port = decoded.and_then(|p| pb::PortNum::try_from(p).ok());
    let kind = port.and_then(payload_type);
    let payload = kind
        .and_then(reflect::descriptor)
        .and_then(|d| prost_reflect::DynamicMessage::decode(d, bytes.as_slice()).ok())
        .map(|m| reflect::fields(&m, true))
        .unwrap_or_default();
    let text = port
        .filter(|p| TEXT_PORTS.contains(p))
        .map(|_| String::from_utf8_lossy(&bytes).into_owned());
    PacketDetail {
        header: reflect::dynamic(&header, "meshtastic.MeshPacket")
            .map(|m| reflect::fields(&m, true))
            .unwrap_or_default(),
        payload_type: kind.map(str::to_owned),
        payload,
        text,
        bytes: bytes.iter().map(|b| format!("{b:02x}")).collect(),
        packet,
    }
}

// --- The radio as a contact ---

#[derive(Serialize, ToSchema)]
pub struct Contact {
    /// The link the Meshtastic apps import the radio's node from: a
    /// `SharedContact`, in base64url without padding, after
    /// `https://meshtastic.org/v/#`.
    #[schema(example = "https://meshtastic.org/v/#CM3XAhJB...")]
    url: String,
    /// That link as a QR code, an SVG image, dark on white.
    svg: String,
}

/// A node to share, as the Meshtastic apps read it, and its QR code.
fn contact_of(num: u32, user: pb::User) -> Option<Contact> {
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use prost::Message;
    let shared = pb_all::SharedContact {
        node_num: num,
        user: Some(user),
        should_ignore: false,
        manually_verified: false,
    };
    let url = format!(
        "https://meshtastic.org/v/#{}",
        URL_SAFE_NO_PAD.encode(shared.encode_to_vec())
    );
    let svg = qrcode::QrCode::new(url.as_bytes())
        .ok()?
        .render::<qrcode::render::svg::Color>()
        .quiet_zone(true)
        .dark_color(qrcode::render::svg::Color("#111111"))
        .light_color(qrcode::render::svg::Color("#ffffff"))
        .build();
    Some(Contact { url, svg })
}

/// The radio's own node as a contact the Meshtastic apps can import: the
/// link and its QR code. Its user as the radio said it, with its public
/// key; none until the radio said who it is, nor without a key, which
/// current apps refuse a contact without.
#[utoipa::path(get, path = "/radio/contact", tag = "radio",
    responses((status = 200, body = Contact), (status = 404, body = ApiError),
        (status = 503, body = ApiError)))]
async fn contact(State(state): State<AppState>) -> Result<Json<Contact>, ApiError> {
    use pb_all::from_radio::PayloadVariant as V;
    let config = ask(&state, core::Query::Config).await?;
    let num = config.items.iter().find_map(|item| match item {
        V::MyInfo(m) if m.my_node_num != 0 => Some(m.my_node_num),
        _ => None,
    });
    // Without the MAC: deprecated, and no app wants it of a contact.
    #[allow(deprecated)]
    let user = config
        .owner
        .filter(|u| !u.public_key.is_empty())
        .map(|u| pb::User {
            macaddr: Vec::new(),
            ..u
        });
    let (Some(num), Some(user)) = (num, user) else {
        return Err(ApiError::NoContact);
    };
    contact_of(num, user).map(Json).ok_or(ApiError::NoContact)
}

/// A node of the radio's node database as a contact the Meshtastic apps can
/// import: the link and its QR code; none without its public key.
#[utoipa::path(get, path = "/nodes/{node}/contact", tag = "nodes",
    params(("node" = String, Path, description = "`!1234abcd` or its number")),
    responses((status = 200, body = Contact), (status = 400, body = ApiError),
        (status = 404, body = ApiError), (status = 503, body = ApiError)))]
async fn node_contact(
    State(state): State<AppState>,
    Path(node): Path<String>,
) -> Result<Json<Contact>, ApiError> {
    let num = parse_node(&node)?;
    let (info, _) = ask(&state, |tx| core::Query::Node(num, tx)).await?;
    let info = info.ok_or(ApiError::UnknownNode)?;
    // Without the MAC: deprecated, and no app wants it of a contact.
    #[allow(deprecated)]
    let user = info
        .user
        .filter(|u| !u.public_key.is_empty())
        .map(|u| pb::User {
            macaddr: Vec::new(),
            ..u
        })
        .ok_or(ApiError::NoContact)?;
    contact_of(num, user).map(Json).ok_or(ApiError::NoContact)
}

// --- Configuration ---

#[derive(Serialize, ToSchema)]
pub struct ConfigSection {
    /// `owner`, `my_info`, `metadata`, `config.lora`, `module.mqtt`,
    /// `channel.0`, `device_ui`...
    id: String,
    title: String,
    fields: Vec<Field>,
}

#[derive(Serialize, ToSchema)]
pub struct RadioConfig {
    /// Empty until its configuration was read.
    sections: Vec<ConfigSection>,
}

/// Where a part of `Config` or `ModuleConfig` goes: its field number.
fn part_number(message: &str, part: &str) -> u32 {
    reflect::descriptor(message)
        .and_then(|d| d.get_field_by_name(part))
        .map_or(99, |f| f.number())
}

/// The radio's whole configuration as the splitter cached it, field by
/// field, as the protobufs describe it: its owner, what it is, each part
/// of its config and modules, its channels in use. Secrets (channel keys,
/// passwords, its private key) are never told, only whether they are set.
#[utoipa::path(get, path = "/radio/config", tag = "radio",
    responses((status = 200, body = RadioConfig), (status = 503, body = ApiError)))]
async fn config(State(state): State<AppState>) -> Result<Json<RadioConfig>, ApiError> {
    use pb_all::from_radio::PayloadVariant as V;
    let config = ask(&state, core::Query::Config).await?;
    let mut sections: Vec<(u32, ConfigSection)> = Vec::new();
    let mut push =
        |order: u32, id: String, title: String, message: Option<prost_reflect::DynamicMessage>| {
            if let Some(message) = message {
                sections.push((
                    order,
                    ConfigSection {
                        id,
                        title,
                        fields: reflect::fields(&message, false),
                    },
                ));
            }
        };
    if let Some(owner) = &config.owner {
        push(
            0,
            "owner".into(),
            "Owner".into(),
            reflect::dynamic(owner, "meshtastic.User"),
        );
    }
    for item in &config.items {
        match item {
            V::MyInfo(m) => push(
                1,
                "my_info".into(),
                "My info".into(),
                reflect::dynamic(m, "meshtastic.MyNodeInfo"),
            ),
            V::Metadata(m) => push(
                2,
                "metadata".into(),
                "Metadata".into(),
                reflect::dynamic(m, "meshtastic.DeviceMetadata"),
            ),
            V::Config(c) => {
                if let Some((part, message)) = reflect::dynamic(c, "meshtastic.Config")
                    .as_ref()
                    .and_then(reflect::set_part)
                {
                    let order = 100 + part_number("meshtastic.Config", &part);
                    push(
                        order,
                        format!("config.{part}"),
                        reflect::words(&part),
                        Some(message),
                    );
                }
            }
            V::ModuleConfig(c) => {
                if let Some((part, message)) = reflect::dynamic(c, "meshtastic.ModuleConfig")
                    .as_ref()
                    .and_then(reflect::set_part)
                {
                    let order = 200 + part_number("meshtastic.ModuleConfig", &part);
                    push(
                        order,
                        format!("module.{part}"),
                        reflect::words(&part),
                        Some(message),
                    );
                }
            }
            V::Channel(c) if c.role != pb_all::channel::Role::Disabled as i32 => {
                let index = c.index.max(0) as u32;
                let name = c
                    .settings
                    .as_ref()
                    .map(|s| s.name.clone())
                    .filter(|n| !n.is_empty());
                let title = match name {
                    Some(name) => format!("Channel {index} · {name}"),
                    None => format!("Channel {index}"),
                };
                push(
                    300 + index,
                    format!("channel.{index}"),
                    title,
                    reflect::dynamic(c, "meshtastic.Channel"),
                );
            }
            V::DeviceuiConfig(c) => push(
                400,
                "device_ui".into(),
                "Device UI".into(),
                reflect::dynamic(c, "meshtastic.DeviceUIConfig"),
            ),
            _ => {}
        }
    }
    // Device UI comes as a part of the config and on its own too; a part
    // with nothing in it (the session key) says nothing.
    let has_config_ui = sections.iter().any(|(_, s)| s.id == "config.device_ui");
    sections.retain(|(_, s)| !s.fields.is_empty() && !(has_config_ui && s.id == "device_ui"));
    sections.sort_by_key(|(order, _)| *order);
    Ok(Json(RadioConfig {
        sections: sections.into_iter().map(|(_, s)| s).collect(),
    }))
}

// --- A node ---

#[derive(Serialize, ToSchema)]
pub struct NodeTelemetry {
    /// `device`, `environment`, `power`, `local stats`...
    kind: String,
    /// Unix time in milliseconds the splitter got it at.
    at: i64,
    fields: Vec<Field>,
}

#[derive(Serialize, ToSchema)]
pub struct NodeDetail {
    num: u32,
    id: String,
    /// Whether it is the radio itself.
    local: bool,
    /// Whether the radio has it in its node database.
    in_node_db: bool,
    /// Everything its node database entry says, field by field.
    info: Vec<Field>,
    /// What the splitter heard of it since it started.
    traffic: Option<traffic::NodeCount>,
    /// Its last report of each kind since the splitter started.
    telemetry: Vec<NodeTelemetry>,
    /// Traceroutes it is in.
    traceroutes: Vec<traffic::Traceroute>,
    /// Its last packets in the log, from or to it.
    packets: Vec<traffic::Packet>,
}

/// One node: all its node database entry says, its telemetry, the
/// traceroutes it is in and its last packets.
#[utoipa::path(get, path = "/nodes/{node}", tag = "nodes",
    params(("node" = String, Path, description = "`!1234abcd` or its number")),
    responses((status = 200, body = NodeDetail), (status = 400, body = ApiError),
        (status = 404, body = ApiError), (status = 503, body = ApiError)))]
async fn node_detail(
    State(state): State<AppState>,
    Path(node): Path<String>,
) -> Result<Json<NodeDetail>, ApiError> {
    let num = parse_node(&node)?;
    let radio = ask(&state, core::Query::Radio).await?;
    let (info, heard) = ask(&state, |tx| core::Query::Node(num, tx)).await?;
    let filter = traffic::Filter {
        limit: 30,
        node: Some(num),
        ..Default::default()
    };
    let packets = ask(&state, |tx| core::Query::Packets(filter, tx)).await?;
    if info.is_none() && heard.count.is_none() && packets.is_empty() {
        return Err(ApiError::UnknownNode);
    }
    Ok(Json(NodeDetail {
        num,
        id: node_id(num),
        local: radio.my_node_num == Some(num),
        in_node_db: info.is_some(),
        info: info
            .as_ref()
            .and_then(|n| reflect::dynamic(n, "meshtastic.NodeInfo"))
            .map(|m| reflect::fields(&m, true))
            .unwrap_or_default(),
        traffic: heard.count,
        telemetry: heard
            .telemetry
            .iter()
            .filter_map(|(at, t)| {
                let (_, message) = reflect::dynamic(t, "meshtastic.Telemetry")
                    .as_ref()
                    .and_then(reflect::set_part)?;
                Some(NodeTelemetry {
                    kind: crate::summary::telemetry_kind(t).to_owned(),
                    at: *at,
                    fields: reflect::fields(&message, true),
                })
            })
            .collect(),
        traceroutes: heard.traceroutes,
        packets,
    }))
}

// --- Activity ---

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ActivityQuery {
    /// Only entries before this place: the `seq` of the last one of the
    /// previous page.
    before: Option<u64>,
    /// Only entries after this place: the newest `seq` already had.
    after: Option<u64>,
    /// How many, 200 if not given, 1000 at most.
    limit: Option<usize>,
    /// `warn` for warnings and errors only.
    level: Option<String>,
}

/// What the splitter did, newest first: what it logged from INFO up, the
/// radio coming and going, apps connecting, packets refused, commands from
/// the panel... whatever `--log-level` the console has. Kept in memory: it
/// starts empty on every start.
#[utoipa::path(get, path = "/activity", tag = "activity", params(ActivityQuery),
    responses((status = 200, body = [activity::Entry])))]
async fn activity(
    State(state): State<AppState>,
    Query(q): Query<ActivityQuery>,
) -> Json<Vec<activity::Entry>> {
    let warnings = matches!(q.level.as_deref(), Some("warn" | "error"));
    let limit = q.limit.unwrap_or(200).clamp(1, activity::KEPT);
    Json(state.activity.entries(q.after, q.before, warnings, limit))
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use prost::Message;

    #[test]
    fn a_kept_message_says_what_it_answers() {
        let frame = |reply_id: u32, emoji: u32| {
            pb_all::FromRadio {
                payload_variant: Some(pb_all::from_radio::PayloadVariant::Packet(pb::MeshPacket {
                    payload_variant: Some(pb::mesh_packet::PayloadVariant::Decoded(pb::Data {
                        portnum: pb::PortNum::TextMessageApp as i32,
                        payload: "👍".as_bytes().to_vec(),
                        reply_id,
                        emoji,
                        ..Default::default()
                    })),
                    ..Default::default()
                })),
                ..Default::default()
            }
            .encode_to_vec()
        };
        assert_eq!(answers(&frame(0xabc, 1)), (Some(0xabc), true));
        assert_eq!(answers(&frame(0xabc, 0)), (Some(0xabc), false));
        assert_eq!(answers(&frame(0, 0)), (None, false));
        assert_eq!(answers(b"not a frame"), (None, false));
    }

    #[test]
    fn a_packet_opens_into_its_header_and_payload() {
        use pb::mesh_packet::PayloadVariant as V;
        let position = pb::Position {
            latitude_i: Some(428_800_000),
            ..Default::default()
        };
        let raw = pb::MeshPacket {
            from: 0x22,
            to: u32::MAX,
            id: 7,
            payload_variant: Some(V::Decoded(pb::Data {
                portnum: pb::PortNum::PositionApp as i32,
                payload: prost::Message::encode_to_vec(&position),
                ..Default::default()
            })),
            ..Default::default()
        };
        let packet = traffic::Packet {
            seq: 1,
            at: 0,
            origin: crate::traffic::Origin::Mesh,
            id: 7,
            from: 0x22,
            to: u32::MAX,
            channel: 0,
            port: Some("POSITION_APP".into()),
            summary: String::new(),
            size: 0,
            snr: None,
            rssi: None,
            hops: None,
            hop_start: None,
            via_mqtt: false,
            want_ack: false,
            pki: false,
            relay: None,
            request_id: None,
            outcome: None,
            raw,
        };
        let d = packet_detail(packet);
        assert_eq!(d.payload_type.as_deref(), Some("meshtastic.Position"));
        assert!(d.payload.iter().any(|f| f.name == "latitude_i"));
        assert!(d.header.iter().any(|f| f.name == "from"));
        assert!(!d.bytes.is_empty());
        assert_eq!(d.text, None);
    }

    #[test]
    fn a_contact_is_the_link_the_apps_read_and_its_qr() {
        let user = pb::User {
            id: "!5568b843".into(),
            long_name: "Base".into(),
            public_key: vec![7; 32],
            ..Default::default()
        };
        let contact = contact_of(0x5568_b843, user.clone()).unwrap();
        let encoded = contact
            .url
            .strip_prefix("https://meshtastic.org/v/#")
            .unwrap();
        let shared =
            pb_all::SharedContact::decode(URL_SAFE_NO_PAD.decode(encoded).unwrap().as_slice())
                .unwrap();
        assert_eq!(shared.node_num, 0x5568_b843);
        assert_eq!(shared.user, Some(user));
        assert!(!shared.should_ignore && !shared.manually_verified);
        assert!(contact.svg.starts_with("<?xml") || contact.svg.starts_with("<svg"));
    }
}
