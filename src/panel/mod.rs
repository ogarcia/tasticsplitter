//! The web panel: what the splitter knows, over an HTTP API documented with
//! OpenAPI, and the pages on top. Only built with `--features panel`; then
//! served unless `--no-panel`, on 127.0.0.1:4480 unless `--panel-listen`.
//!
//! The panel never touches the core's state: it asks the core, which
//! answers from its own loop, and reads the database. Anything that changes
//! something will go through the core too, so that its copy of the
//! database never goes stale.

mod api;
mod auth;
mod docs;
mod reflect;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use askama::Template;
use axum::extract::{FromRef, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use serde::Deserialize;
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc, watch};
use utoipa::openapi::security::{ApiKey, ApiKeyValue, SecurityScheme};
use utoipa::{Modify, OpenApi};
use utoipa_axum::router::OpenApiRouter;

use crate::core::{Event, Query};
use crate::store::Store;
use auth::Auth;

/// Where the API lives.
const API_V1: &str = "/api/v1";

/// How long a wrong token waits for its answer, to slow down guessing.
const WRONG_TOKEN_DELAY: Duration = Duration::from_secs(1);

const FAVICON: &str = include_str!("../../assets/tasticsplitter-icon.svg");
const CSS: &str = include_str!("static/panel.css");
const JS: &str = include_str!("static/panel.js");

#[derive(OpenApi)]
#[openapi(
    info(
        title = "tasticsplitter",
        description = "What the splitter knows: the radio it fans out, the apps \
            connected to it, the nodes it caches and the messages it keeps for \
            the apps that were away.\n\nIf the splitter was given a token \
            (`--panel-token`), every request under `/api/v1` needs it, in the \
            `X-Tasticsplitter-Token` header or in the cookie the panel's login \
            page leaves.",
        license(name = "GPL-3.0", identifier = "GPL-3.0"),
    ),
    modifiers(&TokenScheme),
    tags(
        (name = "meta", description = "What is answering"),
        (name = "radio", description = "The physical radio"),
        (name = "clients", description = "The apps, by frontend port"),
        (name = "nodes", description = "The radio's node database"),
        (name = "messages", description = "The messages kept for the apps"),
        (name = "events", description = "What changes, as it changes"),
        (name = "database", description = "The splitter's own database"),
        (name = "traffic", description = "What went through, kept in memory; its hourly figures, in the database too"),
        (name = "activity", description = "What the splitter did, kept in memory"),
    ),
    components(schemas(api::ApiError)),
)]
struct Reference;

/// The token, as Scalar's "Authentication" box asks for it.
struct TokenScheme;

impl Modify for TokenScheme {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        let components = openapi.components.get_or_insert_with(Default::default);
        components.add_security_scheme(
            "token",
            SecurityScheme::ApiKey(ApiKey::Header(ApiKeyValue::new(auth::TOKEN_HEADER))),
        );
    }
}

/// How the panel is served.
pub struct PanelConfig {
    pub listen: SocketAddr,
    pub token: Option<String>,
}

/// What every handler can reach.
#[derive(Clone)]
pub struct AppState {
    auth: Auth,
    queries: mpsc::UnboundedSender<Query>,
    events: broadcast::Sender<Event>,
    store: Arc<Store>,
    /// The frontend ports the splitter listens on.
    ports: Arc<[u16]>,
    /// What the splitter logged.
    activity: &'static crate::activity::Activity,
}

impl FromRef<AppState> for Auth {
    fn from_ref(state: &AppState) -> Self {
        state.auth.clone()
    }
}

/// Bind the panel's address, so that a wrong one stops the splitter before
/// it starts, then serve it until shutdown.
pub async fn start(
    config: PanelConfig,
    queries: mpsc::UnboundedSender<Query>,
    events: broadcast::Sender<Event>,
    store: Arc<Store>,
    ports: Vec<u16>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<()> {
    let listener = TcpListener::bind(config.listen)
        .await
        .with_context(|| format!("failed to listen for the panel on {}", config.listen))?;
    let auth = Auth::new(config.token);
    if !auth.required() && !config.listen.ip().is_loopback() {
        tracing::warn!(
            addr = %config.listen,
            "panel open to the network without a token; give one with \
             --panel-token or put a proxy with authentication in front"
        );
    }
    tracing::info!(addr = %config.listen, token = auth.required(), "panel listening");
    let app = router(AppState {
        auth,
        queries,
        events,
        store,
        ports: ports.into(),
        activity: crate::activity::Activity::global(),
    });
    tokio::spawn(async move {
        let served = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.wait_for(|stop| *stop).await;
            })
            .await;
        if let Err(e) = served {
            tracing::error!(error = %e, "panel failed");
        }
    });
    Ok(())
}

/// Every route the panel answers.
fn router(state: AppState) -> Router {
    let guarded = api::router().layer(axum::middleware::from_fn_with_state(
        state.auth.clone(),
        auth::check,
    ));
    let (v1, mut reference) = OpenApiRouter::with_openapi(Reference::openapi())
        .nest(API_V1, guarded)
        .split_for_parts();
    // Cargo's would be 0.0.0: the crate has no version, CI numbers releases.
    reference.info.version = crate::cli::VERSION.to_owned();

    Router::new()
        .merge(v1)
        .merge(docs::router(reference))
        .route("/", get(index))
        .route("/login", get(login_page).post(login))
        .route("/logout", post(logout))
        .route("/favicon.svg", get(favicon))
        .route("/panel.css", get(css))
        .route("/panel.js", get(js))
        .with_state(state)
}

#[derive(Template)]
#[template(path = "login.html")]
struct LoginPage {
    version: String,
    wrong: bool,
}

fn login_html(wrong: bool) -> Html<String> {
    let page = LoginPage {
        version: crate::cli::version_said(),
        wrong,
    };
    Html(page.render().unwrap_or_default())
}

#[derive(Template)]
#[template(path = "panel.html")]
struct PanelPage {
    version: String,
    /// Whether there is a token, so a way to log out.
    token: bool,
}

/// The panel, or the login page when it asks for a token not given yet.
async fn index(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if state.auth.allows_request(&headers) {
        let page = PanelPage {
            version: crate::cli::version_said(),
            token: state.auth.required(),
        };
        Html(page.render().unwrap_or_default()).into_response()
    } else {
        login_html(false).into_response()
    }
}

async fn login_page(State(state): State<AppState>) -> Response {
    if state.auth.required() {
        login_html(false).into_response()
    } else {
        Redirect::to("/").into_response()
    }
}

#[derive(Deserialize)]
struct LoginForm {
    token: String,
}

async fn login(State(state): State<AppState>, Form(form): Form<LoginForm>) -> Response {
    let Some(cookie) = state.auth.login_cookie() else {
        return Redirect::to("/").into_response();
    };
    if state.auth.allows(Some(form.token.as_bytes())) {
        ([(header::SET_COOKIE, cookie)], Redirect::to("/")).into_response()
    } else {
        tokio::time::sleep(WRONG_TOKEN_DELAY).await;
        (StatusCode::UNAUTHORIZED, login_html(true)).into_response()
    }
}

async fn logout() -> Response {
    (
        [(header::SET_COOKIE, auth::logout_cookie())],
        Redirect::to("/"),
    )
        .into_response()
}

async fn favicon() -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "image/svg+xml")], FAVICON)
}

async fn css() -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "text/css; charset=utf-8")], CSS)
}

async fn js() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        JS,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{
        ChannelView, Command, CommandError, ConnectionView, Encryption, RadioState, RadioView,
    };
    use crate::proto as pb;
    use crate::traffic::{Origin, Traffic};
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use prost::Message;
    use tower::ServiceExt;

    /// A core that answers like one with a radio up and one app connected.
    fn fake_core() -> mpsc::UnboundedSender<Query> {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut traffic = Traffic::new();
        let text = |from: u32, id: u32| pb::MeshPacket {
            from,
            to: u32::MAX,
            id,
            payload_variant: Some(pb::mesh_packet::PayloadVariant::Decoded(pb::Data {
                portnum: pb::PortNum::TextMessageApp as i32,
                payload: b"<b>hi</b>".to_vec(),
                ..Default::default()
            })),
            ..Default::default()
        };
        traffic.heard(&text(0xabcd_ef01, 1), 0x1234_5678);
        traffic.sent(&text(0, 2), Origin::App { port: 4404 }, 0x1234_5678);
        traffic.heard(
            &pb::MeshPacket {
                from: 0x1234_5678,
                to: 0x1234_5678,
                payload_variant: Some(pb::mesh_packet::PayloadVariant::Decoded(pb::Data {
                    portnum: pb::PortNum::RoutingApp as i32,
                    request_id: 2,
                    payload: pb::Routing {
                        variant: Some(pb::routing::Variant::ErrorReason(0)),
                        ..Default::default()
                    }
                    .encode_to_vec(),
                    ..Default::default()
                })),
                ..Default::default()
            },
            0x1234_5678,
        );
        tokio::spawn(async move {
            while let Some(query) = rx.recv().await {
                match query {
                    Query::Radio(reply) => {
                        let _ = reply.send(RadioView {
                            backend: "tcp radio:4403".into(),
                            state: RadioState::Up,
                            last_error: None,
                            next_attempt: None,
                            up_since: Some(1_700_000_000),
                            syncing: false,
                            losses: 2,
                            clock: Some((1_700_000_100, Some(-160))),
                            my_node_num: Some(0x1234_5678),
                            long_name: Some("Base".into()),
                            short_name: Some("BASE".into()),
                            firmware: Some("2.7.15".into()),
                            hw_model: Some("HELTEC_V3".into()),
                            nodes: 2,
                            queue_free: 15,
                            queue_max: 16,
                            waiting: 0,
                            channels: vec![ChannelView {
                                index: 0,
                                name: "LongFast".into(),
                                primary: true,
                                encryption: Encryption::Default,
                                uplink: false,
                                downlink: false,
                            }],
                            region: Some("EU_868".into()),
                            preset: Some("LongFast".into()),
                        });
                    }
                    Query::Connections(reply) => {
                        let _ = reply.send(vec![ConnectionView {
                            id: 7,
                            port: 4404,
                            peer: "192.0.2.10:50000".parse().unwrap(),
                            connected_at: 1_700_000_100,
                            ready: true,
                        }]);
                    }
                    Query::Command(command, reply) => {
                        let _ = reply.send(match command {
                            Command::RemoveNode(0x1234_5678) => Err(CommandError::OwnNode),
                            Command::RemoveNode(0xabcd_ef01) | Command::Resync => Ok(()),
                            Command::RemoveNode(_) => Err(CommandError::UnknownNode),
                            _ => Err(CommandError::RadioDown),
                        });
                    }
                    Query::Nodes(reply) => {
                        let nodes = vec![
                            pb::NodeInfo {
                                num: 0x1234_5678,
                                ..Default::default()
                            },
                            pb::NodeInfo {
                                num: 0xabcd_ef01,
                                user: Some(pb::User {
                                    long_name: "Far".into(),
                                    ..Default::default()
                                }),
                                position: Some(pb::Position {
                                    latitude_i: Some(434_000_000),
                                    longitude_i: Some(-57_000_000),
                                    ..Default::default()
                                }),
                                ..Default::default()
                            },
                        ];
                        let _ = reply.send(nodes.into_iter().map(|n| (n, true)).collect());
                    }
                    Query::Packets(filter, reply) => {
                        let _ = reply.send(traffic.packets(&filter));
                    }
                    Query::Packet(seq, reply) => {
                        let _ = reply.send(traffic.packet(seq));
                    }
                    Query::Stats(reply) => {
                        let _ = reply.send(traffic.stats());
                    }
                    Query::Health(reply) => {
                        let _ = reply.send(traffic.health_reports());
                    }
                    Query::Hours(reply) => {
                        let _ = reply.send(traffic.hours_now());
                    }
                    Query::Config(reply) => {
                        use pb::config::PayloadVariant as C;
                        use pb::from_radio::PayloadVariant as V;
                        let _ = reply.send(crate::core::RadioConfig {
                            owner: Some(pb::User {
                                long_name: "Base".into(),
                                ..Default::default()
                            }),
                            items: vec![
                                V::Config(pb::Config {
                                    payload_variant: Some(C::Network(pb::config::NetworkConfig {
                                        wifi_ssid: "casa".into(),
                                        wifi_psk: "s3cret".into(),
                                        ..Default::default()
                                    })),
                                }),
                                V::Config(pb::Config {
                                    payload_variant: Some(C::Device(Default::default())),
                                }),
                                V::Channel(pb::Channel {
                                    index: 0,
                                    role: pb::channel::Role::Primary as i32,
                                    settings: Some(pb::ChannelSettings {
                                        psk: vec![1],
                                        ..Default::default()
                                    }),
                                }),
                                V::Channel(pb::Channel {
                                    index: 1,
                                    role: pb::channel::Role::Disabled as i32,
                                    settings: None,
                                }),
                            ],
                        });
                    }
                    Query::Node(num, reply) => {
                        let info = (num == 0xabcd_ef01).then(|| pb::NodeInfo {
                            num,
                            user: Some(pb::User {
                                long_name: "Far".into(),
                                ..Default::default()
                            }),
                            ..Default::default()
                        });
                        let _ = reply.send((info, traffic.node(num)));
                    }
                }
            }
        });
        tx
    }

    async fn app(token: Option<&str>) -> Router {
        let store = Store::open(":memory:").await.unwrap();
        router(AppState {
            auth: Auth::new(token.map(str::to_owned)),
            queries: fake_core(),
            events: broadcast::channel(16).0,
            store: Arc::new(store),
            ports: vec![4403, 4404].into(),
            activity: crate::activity::Activity::global(),
        })
    }

    async fn ask(app: Router, request: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
        let response = app.oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, headers, body.to_vec())
    }

    fn get(path: &str) -> Request<Body> {
        Request::get(path).body(Body::empty()).unwrap()
    }

    fn json(body: &[u8]) -> serde_json::Value {
        serde_json::from_slice(body).unwrap()
    }

    #[tokio::test]
    async fn without_a_token_the_api_is_open() {
        let (status, _, body) = ask(app(None).await, get("/api/v1/radio")).await;
        assert_eq!(status, StatusCode::OK);
        let radio = json(&body);
        assert_eq!(radio["state"], "up");
        assert_eq!(radio["node"]["id"], "!12345678");
        assert_eq!(radio["queue"]["free"], 15);
        // 160 s behind the splitter.
        assert_eq!(radio["clock"]["ahead"], -160);
        assert_eq!(radio["clock"]["time"], 1_699_999_940);
    }

    #[tokio::test]
    async fn with_one_it_is_asked_for() {
        let (status, _, body) = ask(app(Some("s3cret")).await, get("/api/v1/radio")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body, br#"{"error":"unauthorized"}"#);

        let request = Request::get("/api/v1/radio")
            .header(auth::TOKEN_HEADER, "s3cret")
            .body(Body::empty())
            .unwrap();
        let (status, _, _) = ask(app(Some("s3cret")).await, request).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn the_reference_needs_none() {
        let app = app(Some("s3cret")).await;
        let (status, _, body) = ask(app.clone(), get("/api/openapi.json")).await;
        assert_eq!(status, StatusCode::OK);
        let spec = json(&body);
        assert!(spec["paths"]["/api/v1/radio"].is_object());
        assert!(spec["components"]["securitySchemes"]["token"].is_object());
        assert_eq!(spec["info"]["version"], crate::cli::VERSION);

        let (status, _, body) = ask(app.clone(), get("/api/docs")).await;
        assert_eq!(status, StatusCode::OK);
        let page = String::from_utf8(body).unwrap();
        assert!(page.contains("/api/docs/scalar-1.86.2.js"));
        assert!(
            !page.contains("cdn."),
            "the reference must not need the Internet"
        );

        let (status, headers, _) = ask(app, get("/api/docs/scalar-1.86.2.js")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_ENCODING], "gzip");
    }

    #[tokio::test]
    async fn the_login_page_leaves_a_cookie_that_lets_in() {
        let app = app(Some("s3cret")).await;
        let (status, _, body) = ask(app.clone(), get("/")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(String::from_utf8(body).unwrap().contains("name=\"token\""));

        let login = |token: &str| {
            Request::post("/login")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!("token={token}")))
                .unwrap()
        };
        let (status, headers, _) = ask(app.clone(), login("wrong")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(headers.get(header::SET_COOKIE).is_none());

        let (status, headers, _) = ask(app.clone(), login("s3cret")).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        let cookie = headers[header::SET_COOKIE].to_str().unwrap();
        let pair = cookie.split(';').next().unwrap();

        let request = Request::get("/api/v1/version")
            .header(header::COOKIE, pair)
            .body(Body::empty())
            .unwrap();
        let (status, _, _) = ask(app, request).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn clients_join_ports_database_and_connections() {
        let app = app(None).await;
        let (status, _, body) = ask(app, get("/api/v1/clients")).await;
        assert_eq!(status, StatusCode::OK);
        let clients = json(&body);
        let ports: Vec<_> = clients
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["port"].as_u64().unwrap())
            .collect();
        assert_eq!(ports, [4403, 4404]);
        assert_eq!(clients[0]["connections"].as_array().unwrap().len(), 0);
        assert_eq!(clients[1]["connections"][0]["peer"], "192.0.2.10:50000");
        assert!(clients[1]["last_seen_id"].is_null());
    }

    #[tokio::test]
    async fn the_packet_log_filters_and_says_what_became_of_sent_ones() {
        let (status, _, body) = ask(app(None).await, get("/api/v1/packets")).await;
        assert_eq!(status, StatusCode::OK);
        let log = json(&body);
        assert_eq!(log.as_array().unwrap().len(), 3);
        assert_eq!(log[0]["origin"]["kind"], "local");
        assert_eq!(
            log[1]["origin"],
            serde_json::json!({"kind": "app", "port": 4404})
        );
        assert_eq!(log[1]["outcome"], "ACK");
        assert_eq!(log[2]["summary"], "“<b>hi</b>”");

        let (_, _, body) = ask(
            app(None).await,
            get("/api/v1/packets?node=!abcdef01&port=text_message"),
        )
        .await;
        assert_eq!(json(&body).as_array().unwrap().len(), 1);
        let (_, _, body) = ask(app(None).await, get("/api/v1/packets?after=2")).await;
        assert_eq!(json(&body)[0]["seq"], 3);
        let (status, _, _) = ask(app(None).await, get("/api/v1/packets?node=nope")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (status, _, body) = ask(app(None).await, get("/api/v1/stats")).await;
        assert_eq!(status, StatusCode::OK);
        let stats = json(&body);
        assert_eq!(stats["counts"]["heard"], 1);
        assert_eq!(stats["counts"]["apps"], 1);
        assert_eq!(stats["apps"][0]["acked"], 1);
        assert_eq!(stats["hourly"].as_array().unwrap().len(), 24);

        // The hours going on are written, then read back.
        let (status, _, body) = ask(app(None).await, get("/api/v1/stats/history")).await;
        assert_eq!(status, StatusCode::OK);
        let history = json(&body);
        assert_eq!(history["step"], 3600);
        let steps = history["steps"].as_array().unwrap();
        assert_eq!(steps.last().unwrap()["heard"], 2);
        assert_eq!(steps.last().unwrap()["sent"], 1);
        assert_eq!(history["first"], steps[0]["start"]);
        let (status, headers, body) = ask(app(None).await, get("/api/v1/stats/history.csv")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            headers[header::CONTENT_DISPOSITION]
                .to_str()
                .unwrap()
                .contains(".csv")
        );
        let csv = String::from_utf8(body).unwrap();
        let mut lines = csv.lines();
        assert!(
            lines
                .next()
                .unwrap()
                .starts_with("start,heard,sent,battery")
        );
        assert!(lines.next().unwrap().ends_with("Z,2,1,,0,,0,,0"));
        for bad in ["step=600", "step=5400", "offset=90000", "since=0"] {
            let (status, _, _) = ask(
                app(None).await,
                get(&format!("/api/v1/stats/history?{bad}")),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
        }

        let (_, _, body) = ask(app(None).await, get("/api/v1/radio")).await;
        assert_eq!(json(&body)["channels"][0]["encryption"], "default");
        for path in ["/api/v1/radio/health"] {
            let (status, _, _) = ask(app(None).await, get(path)).await;
            assert_eq!(status, StatusCode::OK, "{path}");
        }
    }

    #[tokio::test]
    async fn the_configuration_comes_in_sections_without_its_secrets() {
        let (status, _, body) = ask(app(None).await, get("/api/v1/radio/config")).await;
        assert_eq!(status, StatusCode::OK);
        let text = String::from_utf8(body.clone()).unwrap();
        assert!(!text.contains("s3cret"), "{text}");
        let config = json(&body);
        let ids: Vec<&str> = config["sections"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["id"].as_str().unwrap())
            .collect();
        // In the protobufs' order; the disabled channel left out.
        assert_eq!(
            ids,
            ["owner", "config.device", "config.network", "channel.0"]
        );
        let channel = &config["sections"][3]["fields"];
        let settings = channel
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["name"] == "settings")
            .unwrap();
        let psk = settings["fields"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["name"] == "psk")
            .unwrap();
        assert_eq!(psk["secret"], true);
        assert_eq!(psk["hint"], "the default key: anybody reads it");
    }

    #[tokio::test]
    async fn no_contact_without_a_number_and_a_key() {
        // The radio here has said no number of its own, nor a key.
        let (status, _, body) = ask(app(None).await, get("/api/v1/radio/contact")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(json(&body)["error"], "no_contact");
    }

    #[tokio::test]
    async fn a_node_says_all_it_has() {
        let (status, _, body) = ask(app(None).await, get("/api/v1/nodes/!abcdef01")).await;
        assert_eq!(status, StatusCode::OK);
        let node = json(&body);
        assert_eq!(node["in_node_db"], true);
        assert_eq!(node["traffic"]["packets"], 1);
        assert_eq!(node["packets"].as_array().unwrap().len(), 1);
        let user = node["info"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["name"] == "user")
            .unwrap();
        assert_eq!(user["fields"][0]["value"], "Far");
        let (status, _, _) = ask(app(None).await, get("/api/v1/nodes/!00000099")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn nodes_say_which_is_the_radio() {
        let (status, _, body) = ask(app(None).await, get("/api/v1/nodes")).await;
        assert_eq!(status, StatusCode::OK);
        let nodes = json(&body);
        assert_eq!(nodes[0]["local"], true);
        assert_eq!(nodes[0]["long_name"], serde_json::Value::Null);
        assert_eq!(nodes[1]["id"], "!abcdef01");
        assert_eq!(nodes[1]["local"], false);
        assert!((nodes[1]["position"]["latitude"].as_f64().unwrap() - 43.4).abs() < 1e-9);
    }

    #[tokio::test]
    async fn messages_come_newest_first_in_pages() {
        let store = Arc::new(Store::open(":memory:").await.unwrap());
        for (text, origin) in [("a", None), ("b", Some(4404)), ("c", None)] {
            store
                .insert_message(&crate::store::NewMessage {
                    from_node: 1,
                    to_node: u32::MAX,
                    channel: 0,
                    packet_id: 42,
                    text,
                    frame: b"",
                    origin_port: origin,
                })
                .await
                .unwrap();
        }
        let app = router(AppState {
            auth: Auth::new(None),
            queries: fake_core(),
            events: broadcast::channel(16).0,
            store,
            ports: vec![4403].into(),
            activity: crate::activity::Activity::global(),
        });
        let (_, _, body) = ask(app.clone(), get("/api/v1/messages?limit=2")).await;
        let page = json(&body);
        assert_eq!(page[0]["text"], "c");
        assert_eq!(page[1]["text"], "b");
        assert_eq!(page[1]["sent_by_port"], 4404);
        assert_eq!(page[0]["to_id"], "!ffffffff");
        let before = page[1]["id"].as_i64().unwrap();
        let (_, _, body) = ask(app, get(&format!("/api/v1/messages?before={before}"))).await;
        let rest = json(&body);
        assert_eq!(rest.as_array().unwrap().len(), 1);
        assert_eq!(rest[0]["text"], "a");
    }

    #[tokio::test]
    async fn the_page_is_the_panel_or_the_login() {
        let (_, _, body) = ask(app(None).await, get("/")).await;
        let page = String::from_utf8(body).unwrap();
        assert!(page.contains("/panel.js"));
        assert!(!page.contains("log out"), "no token, nothing to log out of");

        let (_, _, body) = ask(app(Some("s3cret")).await, get("/")).await;
        let page = String::from_utf8(body).unwrap();
        assert!(!page.contains("/panel.js"));
        assert!(page.contains("name=\"token\""));
    }

    #[tokio::test]
    async fn the_event_stream_starts_with_a_resync_then_follows_the_core() {
        let events = broadcast::channel(16).0;
        let app = router(AppState {
            auth: Auth::new(None),
            queries: fake_core(),
            events: events.clone(),
            store: Arc::new(Store::open(":memory:").await.unwrap()),
            ports: vec![4403].into(),
            activity: crate::activity::Activity::global(),
        });
        let response = app.oneshot(get("/api/v1/events")).await.unwrap();
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/event-stream"
        );
        let mut body = response.into_body();
        let mut next = async || {
            let frame = body.frame().await.unwrap().unwrap();
            String::from_utf8(frame.into_data().unwrap().to_vec()).unwrap()
        };
        assert!(next().await.starts_with("event: resync\n"));
        events.send(Event::Message(5)).unwrap();
        assert_eq!(next().await, "event: message\ndata: {\"id\":5}\n\n");
        events.send(Event::Nodes).unwrap();
        assert!(next().await.starts_with("event: nodes\n"));
    }

    fn send(method: &str, path: &str) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(path)
            .body(Body::empty())
            .unwrap()
    }

    #[tokio::test]
    async fn commands_go_to_the_core_and_its_refusals_come_back() {
        let app = app(None).await;
        let (status, _, _) = ask(app.clone(), send("POST", "/api/v1/radio/resync")).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let (status, _, _) = ask(app.clone(), send("DELETE", "/api/v1/nodes/!abcdef01")).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        // The same node, by its number.
        let (status, _, _) = ask(app.clone(), send("DELETE", "/api/v1/nodes/2882400001")).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let (status, _, body) = ask(app.clone(), send("DELETE", "/api/v1/nodes/!12345678")).await;
        assert_eq!(
            (status, body.as_slice()),
            (StatusCode::BAD_REQUEST, &br#"{"error":"own_node"}"#[..])
        );
        let (status, _, _) = ask(app.clone(), send("DELETE", "/api/v1/nodes/!00000099")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _, _) = ask(app.clone(), send("DELETE", "/api/v1/nodes/nope")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _, body) = ask(app, send("POST", "/api/v1/radio/reboot")).await;
        assert_eq!(
            (status, body.as_slice()),
            (StatusCode::CONFLICT, &br#"{"error":"radio_down"}"#[..])
        );
    }

    #[tokio::test]
    async fn the_database_can_be_looked_at_trimmed_and_copied() {
        let store = Arc::new(Store::open(":memory:").await.unwrap());
        for text in ["a", "b"] {
            store
                .insert_message(&crate::store::NewMessage {
                    from_node: 1,
                    to_node: u32::MAX,
                    channel: 0,
                    packet_id: 42,
                    text,
                    frame: b"",
                    origin_port: None,
                })
                .await
                .unwrap();
        }
        store.advance_client_cursor(4403, 2).await.unwrap();
        let app = router(AppState {
            auth: Auth::new(None),
            queries: fake_core(),
            events: broadcast::channel(16).0,
            store,
            ports: vec![4403].into(),
            activity: crate::activity::Activity::global(),
        });
        let (_, _, body) = ask(app.clone(), get("/api/v1/database")).await;
        assert_eq!(json(&body)["messages"], 2);

        let (status, headers, body) = ask(app.clone(), get("/api/v1/database/backup")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            headers[header::CONTENT_DISPOSITION]
                .to_str()
                .unwrap()
                .contains(".db\"")
        );
        assert!(body.starts_with(b"SQLite format 3\0"));

        // Nothing is a day old yet.
        let (_, _, body) = ask(
            app.clone(),
            send("DELETE", "/api/v1/messages?older_than_days=1"),
        )
        .await;
        assert_eq!(json(&body)["deleted"], 0);
        let (_, _, body) = ask(app.clone(), send("DELETE", "/api/v1/messages")).await;
        assert_eq!(json(&body)["deleted"], 2);

        let (status, _, _) = ask(app.clone(), send("DELETE", "/api/v1/clients/4403")).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _, _) = ask(app.clone(), send("DELETE", "/api/v1/clients/4403")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, _, body) = ask(app, send("POST", "/api/v1/database/vacuum")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&body)["free"], 0);
    }

    #[tokio::test]
    async fn a_core_that_does_not_answer_is_a_503() {
        let (tx, rx) = mpsc::unbounded_channel();
        drop(rx);
        let app = router(AppState {
            auth: Auth::new(None),
            queries: tx,
            events: broadcast::channel(16).0,
            store: Arc::new(Store::open(":memory:").await.unwrap()),
            ports: vec![4403].into(),
            activity: crate::activity::Activity::global(),
        });
        let (status, _, body) = ask(app, get("/api/v1/radio")).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body, br#"{"error":"core_unavailable"}"#);
    }

    #[tokio::test]
    async fn the_activity_log_is_read_newest_first() {
        use tracing_subscriber::prelude::*;
        let activity: &'static crate::activity::Activity = Box::leak(Box::default());
        let subscriber = tracing_subscriber::registry().with(crate::activity::Layer(activity));
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(port = 4403, "client connected");
            tracing::warn!("radio lost");
            tracing::info!("radio ready");
        });
        let app = router(AppState {
            auth: Auth::new(None),
            queries: fake_core(),
            events: broadcast::channel(16).0,
            store: Arc::new(Store::open(":memory:").await.unwrap()),
            ports: vec![4403].into(),
            activity,
        });
        let (_, _, body) = ask(app.clone(), get("/api/v1/activity")).await;
        let all = json(&body);
        assert_eq!(all[0]["message"], "radio ready");
        assert_eq!(all[2]["fields"][0]["key"], "port");
        let (_, _, body) = ask(app.clone(), get("/api/v1/activity?level=warn")).await;
        assert_eq!(json(&body).as_array().unwrap().len(), 1);
        let (_, _, body) = ask(app, get("/api/v1/activity?after=2")).await;
        assert_eq!(json(&body)[0]["seq"], 3);
    }
}
