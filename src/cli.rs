use std::path::PathBuf;

use clap::Parser;

use crate::core::{Backend, CoreConfig};
use crate::store::Retention;

/// The version CI stamps on a release build, a plain number; `dev` for a
/// local build.
pub const VERSION: &str = match option_env!("TASTICSPLITTER_VERSION") {
    Some(version) => version,
    None => "dev",
};

/// The commit built, short (a `+` after it: with changes not committed),
/// when the build knew it.
pub const COMMIT: Option<&str> = option_env!("TASTICSPLITTER_COMMIT");

/// What the panel says it is: the release and its commit, or for a local
/// build the commit alone, which tells builds apart where `dev` does not.
pub fn version_said() -> String {
    match (VERSION, COMMIT) {
        ("dev", Some(commit)) => commit.to_owned(),
        (version, Some(commit)) => format!("{version} · {commit}"),
        (version, None) => version.to_owned(),
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "tasticsplitter",
    version = VERSION,
    about = "Meshtastic client multiplexer with cache"
)]
pub struct Cli {
    /// Serial port path (e.g., /dev/ttyUSB0)
    #[arg(long, short = 's', env = "TASTICSPLITTER_SERIAL_PORT")]
    pub serial: Option<String>,

    /// Serial baud rate
    #[arg(long, default_value_t = 115200, env = "TASTICSPLITTER_BAUD_RATE")]
    pub baud: u32,

    /// TCP backend host (a WiFi/Ethernet node or meshtasticd)
    #[arg(
        long,
        short = 't',
        env = "TASTICSPLITTER_TCP_BACKEND_HOST",
        conflicts_with = "serial"
    )]
    pub tcp_backend_host: Option<String>,

    /// TCP backend port
    #[arg(
        long,
        short = 'p',
        default_value_t = 4403,
        env = "TASTICSPLITTER_TCP_BACKEND_PORT"
    )]
    pub tcp_backend_port: u16,

    /// TCP frontend bind address
    #[arg(
        long,
        default_value = "0.0.0.0",
        env = "TASTICSPLITTER_TCP_FRONTEND_HOST"
    )]
    pub tcp_frontend_host: String,

    /// TCP frontend port(s), comma separated. Clients are told apart by
    /// port, so give each app its own to keep separate message histories.
    #[arg(
        long,
        default_value = "4403",
        value_delimiter = ',',
        num_args = 1..,
        env = "TASTICSPLITTER_TCP_FRONTEND_PORT"
    )]
    pub tcp_frontend_port: Vec<u16>,

    /// Data directory for the state database
    #[arg(long, default_value = "./data", env = "TASTICSPLITTER_DATA_DIR")]
    pub data_dir: PathBuf,

    /// Log level: off, error, warn, info, debug, verbose
    #[arg(long, default_value = "info", env = "TASTICSPLITTER_LOG_LEVEL")]
    pub log_level: String,

    /// JSON event logging
    #[arg(long, env = "TASTICSPLITTER_LOG_JSON")]
    pub json: bool,

    /// Minutes between full re-reads of the radio's config and node
    /// database (0 = only when something changes it)
    #[arg(long, default_value_t = 60, env = "TASTICSPLITTER_RESYNC_MINUTES")]
    pub resync_minutes: u32,

    /// Longest wait, in seconds, between attempts to reconnect to the radio.
    /// Retries start at 5 s and double while the radio keeps dropping us,
    /// which leaves the node to anyone connected to it directly
    #[arg(
        long,
        default_value_t = 300,
        env = "TASTICSPLITTER_RECONNECT_MAX_SECONDS"
    )]
    pub reconnect_max_seconds: u64,

    /// Days to keep stored messages (0 = forever)
    #[arg(
        long,
        default_value_t = 0,
        env = "TASTICSPLITTER_MESSAGES_RETENTION_DAYS"
    )]
    pub messages_retention_days: u32,

    /// Days a client may stay away before it is forgotten; if it comes
    /// back it is treated as new (0 = never)
    #[arg(
        long,
        default_value_t = 180,
        env = "TASTICSPLITTER_CLIENTS_RETENTION_DAYS"
    )]
    pub clients_retention_days: u32,

    /// Days to keep the panel's hourly figures: traffic, battery and
    /// channel use, charted back to when they began (0 = forever)
    #[cfg(feature = "panel")]
    #[arg(
        long,
        default_value_t = 180,
        env = "TASTICSPLITTER_STATS_RETENTION_DAYS"
    )]
    pub stats_retention_days: u32,

    /// Address of the web panel and its API. Only this machine by
    /// default: serving it anywhere else is a decision to make, not a
    /// default to inherit
    #[cfg(feature = "panel")]
    #[arg(
        long,
        default_value = "127.0.0.1:4480",
        env = "TASTICSPLITTER_PANEL_LISTEN"
    )]
    pub panel_listen: std::net::SocketAddr,

    /// A token the panel asks for, in its login page or in the
    /// X-Tasticsplitter-Token header. Without one the panel is open to
    /// whoever reaches it: leave it on localhost, or put a proxy with its
    /// own authentication in front
    #[cfg(feature = "panel")]
    #[arg(long, env = "TASTICSPLITTER_PANEL_TOKEN", hide_env_values = true)]
    pub panel_token: Option<String>,

    /// Do not serve the web panel, whatever the address and token given
    /// (the panel image sets an address of its own)
    #[cfg(feature = "panel")]
    #[arg(long, env = "TASTICSPLITTER_NO_PANEL")]
    pub no_panel: bool,
}

impl Cli {
    /// How to serve the panel, unless it is not to be served.
    #[cfg(feature = "panel")]
    pub fn panel_config(&self) -> Option<crate::panel::PanelConfig> {
        (!self.no_panel).then(|| crate::panel::PanelConfig {
            listen: self.panel_listen,
            token: self.panel_token.clone(),
        })
    }

    pub fn into_config(self) -> anyhow::Result<CoreConfig> {
        let backend = match (self.serial, self.tcp_backend_host) {
            (Some(path), None) => Backend::Serial {
                path,
                baud: self.baud,
            },
            (None, Some(host)) => Backend::Tcp {
                host,
                port: self.tcp_backend_port,
            },
            _ => anyhow::bail!("set a radio: --serial or --tcp-backend-host"),
        };

        Ok(CoreConfig {
            backend,
            frontend_host: self.tcp_frontend_host,
            frontend_ports: self.tcp_frontend_port,
            data_dir: self.data_dir,
            retention: Retention {
                messages_days: self.messages_retention_days,
                clients_days: self.clients_retention_days,
                #[cfg(feature = "panel")]
                hours_days: self.stats_retention_days,
                #[cfg(not(feature = "panel"))]
                hours_days: 0,
            },
            resync_minutes: self.resync_minutes,
            reconnect_max: std::time::Duration::from_secs(self.reconnect_max_seconds),
        })
    }
}

#[cfg(all(test, feature = "panel"))]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(
            ["tasticsplitter", "--tcp-backend-host", "radio"]
                .iter()
                .chain(args),
        )
    }

    #[test]
    fn the_panel_is_served_on_localhost_by_default() {
        let panel = parse(&[]).unwrap().panel_config().unwrap();
        assert_eq!(panel.listen, "127.0.0.1:4480".parse().unwrap());
        assert_eq!(panel.token, None);
    }

    #[test]
    fn unless_told_not_to() {
        assert!(parse(&["--no-panel"]).unwrap().panel_config().is_none());
        // Even with an address given, as the panel image gives one.
        let cli = parse(&["--no-panel", "--panel-listen", "0.0.0.0:4480"]).unwrap();
        assert!(cli.panel_config().is_none());
    }
}
