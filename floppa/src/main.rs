mod auth;
mod client;
mod connect;
#[cfg(target_os = "macos")]
mod launchd;
mod protocol;
mod provision;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod service;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use floppa_api_client::{ApiClient, ProvisionApi};
use floppa_vpn_core::protocol::Protocol;

const DEFAULT_API_URL: &str = "https://floppa.okhsunrog.dev/api";

#[derive(Parser)]
#[command(name = "floppa", about = "Command-line client for Floppa VPN")]
struct Cli {
    /// Write debug logs to a file (e.g. /tmp/floppa.log)
    #[arg(long, global = true)]
    log_file: Option<String>,

    /// Login token file (default: <config dir>/floppa/token; under sudo, the invoking
    /// user's config dir)
    #[arg(long, global = true, env = "FLOPPA_TOKEN_FILE")]
    token_file: Option<std::path::PathBuf>,

    /// Login token, bypassing the token file (prefer the env var over the flag)
    #[arg(long, global = true, env = "FLOPPA_TOKEN", hide_env_values = true)]
    token: Option<String>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Inspect local application history without opening a tunnel
    Diagnostics {
        #[command(subcommand)]
        action: DiagnosticAction,
    },
    /// Hold the tunnel as a system service (root; normally started by the system, not by hand)
    ///
    /// The tunnel then outlives every client: closing the app, logging out, or never logging in
    /// stops taking it down, and it can bring the connection back after a reboot.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Service {
        #[cfg(target_os = "macos")]
        #[command(subcommand)]
        action: Option<ServiceAction>,
    },
    /// Read or replace preferences through the selected tunnel owner
    Settings {
        #[command(subcommand)]
        action: SettingsAction,
    },
    /// Log in via Telegram (opens browser)
    Login {
        #[arg(long, env = "FLOPPA_API_URL", default_value = DEFAULT_API_URL)]
        api_url: String,
    },
    /// Connect to VPN (auto-detects WG/AWG .conf, VLESS URI or Foldfin JSON)
    ///
    /// Uses the system service when available, otherwise holds a standalone tunnel until Ctrl+C.
    /// --config is temporary input to the selected owner; it does not change ownership.
    Connect {
        /// JSON file containing {"excluded_routes": ["194.186.63.0/24"]}
        #[arg(long)]
        routes: Option<std::path::PathBuf>,
        /// Temporary config file (.conf, VLESS URI or Foldfin JSON); not saved for future connections
        #[arg(long)]
        config: Option<String>,
        /// Tunnel protocol (AmneziaWG by default, like the app)
        #[arg(long, default_value = "amneziawg", value_parser = protocol::parser())]
        protocol: Protocol,
        /// TUN interface name
        #[arg(long, default_value = floppa_vpn_core::protocol::InterfaceName::DEFAULT)]
        interface: String,
        /// Skip DNS configuration
        #[arg(long)]
        no_dns: bool,
        #[arg(long, env = "FLOPPA_API_URL", default_value = DEFAULT_API_URL)]
        api_url: String,
    },
    /// Take the tunnel the system service is holding down
    Disconnect,
    /// Bring back whatever tunnel the system service last had up
    Resume {
        /// Do nothing unless `floppa autostart on` was set. What the boot unit passes.
        #[arg(long)]
        if_enabled: bool,
    },
    /// Whether to reconnect the tunnel on boot; with no argument, prints the current setting
    Autostart {
        /// `on` or `off`
        #[arg(value_parser = ["on", "off"])]
        state: Option<String>,
    },
    /// Persist a config in the selected owner without connecting.
    /// Unlike temporary `connect --config`, this saves credentials for future connections.
    Import {
        /// Config file (.conf) or VLESS URI file
        config: String,
    },
    /// What the system service says the tunnel is doing
    Status,
    /// List your peers
    Peers {
        #[arg(long, env = "FLOPPA_API_URL", default_value = DEFAULT_API_URL)]
        api_url: String,
    },
    /// Fetch and print config (WireGuard/AmneziaWG .conf or VLESS URI)
    Config {
        /// Tunnel protocol (AmneziaWG by default, like the app)
        #[arg(long, default_value = "amneziawg", value_parser = protocol::parser())]
        protocol: Protocol,
        /// Peer ID (WireGuard/AmneziaWG only; uses first active peer of that protocol if omitted)
        #[arg(long)]
        peer_id: Option<i64>,
        #[arg(long, env = "FLOPPA_API_URL", default_value = DEFAULT_API_URL)]
        api_url: String,
    },
    /// Sign out: end this login's session on the server and remove the saved token
    Logout {
        #[arg(long, env = "FLOPPA_API_URL", default_value = DEFAULT_API_URL)]
        api_url: String,
    },
}

#[cfg(target_os = "macos")]
#[derive(Subcommand)]
enum ServiceAction {
    /// Have the system run the service from now on, and let the current user drive it.
    /// Run it again after an update.
    Install,
    /// Stop the service and remove it
    Uninstall,
}

#[derive(Subcommand)]
enum SettingsAction {
    Show,
    /// Set a dotted settings field to a JSON value (bare strings are accepted)
    Set {
        field: String,
        value: String,
    },
}

#[derive(Subcommand)]
enum DiagnosticAction {
    /// Show recent events as JSON
    History,
    /// Bookmark this moment
    Mark,
    /// Save a private offline archive
    Export { path: std::path::PathBuf },
}

async fn diagnostics(action: DiagnosticAction) -> Result<()> {
    use floppa_vpn_core::diagnostics::Client;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let client = {
        use floppa_vpn_core::client_mode::*;
        if !matches!(probe(&system_socket()).await, ServiceAccess::Absent) {
            let spawn: floppa_vpn_core::actor::Spawn = std::sync::Arc::new(|fut| {
                tokio::spawn(fut);
            });
            Client::remote(system_remote(&spawn))
        } else {
            Client::default()
        }
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let client = Client::default();
    match action {
        DiagnosticAction::History => println!(
            "{}",
            serde_json::to_string_pretty(&client.overview().await.map_err(anyhow::Error::msg)?)?
        ),
        DiagnosticAction::Mark => client.mark().await,
        DiagnosticAction::Export { path } => {
            let bytes = client
                .export(env!("CARGO_PKG_VERSION"))
                .await
                .map_err(anyhow::Error::msg)?;
            let mut options = std::fs::OpenOptions::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.write(true).create_new(true).open(&path)?;
            std::io::Write::write_all(&mut file, &bytes)?;
            file.sync_all()?;
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    if !cli.command.is_service()
        && let Ok(root) = floppa_vpn_core::config::config_dir()
    {
        floppa_vpn_core::diagnostics::init(&root, floppa_vpn_core::diagnostics::Role::Cli);
    }
    let result = execute(cli).await;
    floppa_vpn_core::diagnostics::shutdown();
    result
}

impl Command {
    /// Whether this process is to hold the tunnel itself.
    fn is_service(&self) -> bool {
        #[cfg(target_os = "linux")]
        return matches!(self, Self::Service {});
        #[cfg(target_os = "macos")]
        return matches!(self, Self::Service { action: None });
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        false
    }

    /// launchd has no journal to write to. Run by hand, the service still answers on the terminal.
    fn logs_to_file(&self) -> bool {
        use std::io::IsTerminal;
        cfg!(target_os = "macos") && self.is_service() && !std::io::stderr().is_terminal()
    }
}

type LogGuard = Option<tracing_appender::non_blocking::WorkerGuard>;

/// A file a day, and a week of them.
#[cfg(target_os = "macos")]
fn service_log(env_filter: tracing_subscriber::EnvFilter) -> Result<LogGuard> {
    use tracing_appender::rolling::{RollingFileAppender, Rotation};

    launchd::ensure_log_dir()?;
    let (writer, guard) = tracing_appender::non_blocking(
        RollingFileAppender::builder()
            .rotation(Rotation::DAILY)
            .filename_prefix("floppa-vpn")
            .filename_suffix("log")
            .max_log_files(7)
            .build(launchd::LOG_DIR)?,
    );
    tracing_subscriber::fmt()
        .with_writer(writer)
        .with_ansi(false)
        .with_env_filter(env_filter)
        .init();
    Ok(Some(guard))
}

#[cfg(not(target_os = "macos"))]
fn service_log(_: tracing_subscriber::EnvFilter) -> Result<LogGuard> {
    unreachable!("only the macOS service logs to a file")
}

async fn execute(cli: Cli) -> Result<()> {
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));

    // _guard must live until main() returns to flush the file appender
    let _guard = if let Some(ref log_path) = cli.log_file {
        let path = std::path::Path::new(log_path);
        let dir = path.parent().unwrap_or(std::path::Path::new("."));
        let filename = path
            .file_name()
            .context("Invalid log file path")?
            .to_str()
            .context("Invalid log file name")?;
        let file_appender = tracing_appender::rolling::never(dir, filename);
        let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);
        tracing_subscriber::fmt()
            .with_writer(non_blocking)
            .with_env_filter(env_filter)
            .init();
        Some(guard)
    } else if cli.command.logs_to_file() {
        service_log(env_filter)?
    } else {
        tracing_subscriber::fmt()
            .with_writer(std::io::stderr)
            .with_env_filter(env_filter)
            .init();
        None
    };

    let tokens = auth::TokenSource::new(cli.token, cli.token_file);

    match cli.command {
        Command::Diagnostics { action } => diagnostics(action).await?,
        Command::Settings { action } => {
            let owner = client::reach().await?;
            let state = owner.get_settings().await?;
            match action {
                SettingsAction::Show => println!("{}", serde_json::to_string_pretty(&state)?),
                SettingsAction::Set { field, value } => {
                    let mut json = serde_json::to_value(&state.document.settings)?;
                    let mut current = &mut json;
                    let parts: Vec<_> = field.split('.').collect();
                    for part in parts {
                        current = current
                            .get_mut(part)
                            .with_context(|| format!("unknown settings field: {field}"))?;
                    }
                    *current =
                        serde_json::from_str(&value).unwrap_or(serde_json::Value::String(value));
                    let settings = serde_json::from_value(json)?;
                    let saved = owner
                        .update_settings(state.document.revision, settings)
                        .await?;
                    println!(
                        "Saved revision {}. Connection changes apply on the next connect.",
                        saved.document.revision
                    );
                }
            }
        }
        #[cfg(target_os = "macos")]
        Command::Service {
            action: Some(action),
        } => match action {
            ServiceAction::Install => launchd::install().await?,
            ServiceAction::Uninstall => launchd::uninstall()?,
        },
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        Command::Service { .. } => {
            service::run().await?;
        }
        Command::Login { api_url } => {
            auth::login(&api_url, &tokens).await?;
        }
        Command::Connect {
            routes,
            config,
            protocol,
            interface,
            no_dns,
            api_url,
        } => {
            let excluded_routes = routes
                .as_ref()
                .map(|path| -> Result<_> {
                    let config: floppa_vpn_core::routing::RoutingConfig =
                        serde_json::from_slice(&std::fs::read(path)?)?;
                    floppa_vpn_core::routing::validate_exclusions(&config.excluded_routes)
                        .map_err(anyhow::Error::msg)
                })
                .transpose()?;
            // Select ownership independently of credentials. An explicit config is temporary
            // input to that same owner, not an implicit request to bypass the service.
            let owner = client::reach_for_connect(&interface, no_dns).await?;
            if let Some(path) = config {
                let config_str = std::fs::read_to_string(&path)
                    .with_context(|| format!("Failed to read config file: {path}"))?;
                if routes.is_some() {
                    bail!("use `floppa settings` for routing preferences");
                }
                return client::connect_temporary(&owner, config_str).await;
            }

            // A service that already holds a config and a shell with no login is a real
            // combination — `floppa import` puts a `.conf` there, and nothing about running a
            // WireGuard tunnel requires a Floppa account. Sending that person to the server for a
            // config they have would fail for a reason that is not their problem.
            if tokens.load()?.is_none() {
                let remote = &owner;
                if client::has_config(remote).await {
                    return client::connect_stored(remote, excluded_routes).await;
                }
                return Err(anyhow::anyhow!(
                    "Not logged in, and the tunnel service holds no config.\n\
                     Run `floppa login`, or hand it one with `floppa import <file>`."
                ));
            }

            let token = tokens.require()?;
            let api = ApiClient::new(&api_url, &token)?;
            let me = api.me().await?;
            let Some(sub) = me.subscription.as_ref() else {
                bail!("No active subscription");
            };
            eprintln!(
                "Plan: {} (speed limit: {})",
                sub.plan_name,
                sub.speed_limit_mbps
                    .map(|s| format!("{s} Mbps"))
                    .unwrap_or_else(|| "unlimited".into())
            );
            let identity = auth::device_identity()?;
            let foldfin_token = if protocol == Protocol::Foldfin {
                owner.foldfin_token().await?
            } else {
                None
            };
            let config_str =
                provision::config_for(&api, protocol, &identity, foldfin_token).await?;
            // Routes only: the server enforces the grant either way, so failing to ask costs this
            // run the private networks and nothing else.
            let private_routes = match api.private_routes().await {
                Ok(routes) => {
                    if !routes.is_empty() {
                        eprintln!("Private networks: {}", routes.join(", "));
                    }
                    routes
                }
                Err(e) => {
                    eprintln!("Could not fetch private networks ({e}); connecting without them");
                    Vec::new()
                }
            };

            // The service is what will need to reach the server later, with nobody at this
            // terminal, to replace a peer that has been deleted. Handing the session over is
            // how it can: the credentials are this user's and the store is root's.
            client::seed_session(&owner, &api_url, &token, &identity).await;
            client::connect(&owner, &config_str, private_routes, excluded_routes).await?;
        }
        Command::Disconnect => {
            let remote = client::reach().await?;
            client::disconnect(&remote).await?;
        }
        Command::Resume { if_enabled } => {
            let remote = client::reach().await?;
            client::resume(&remote, if_enabled).await?;
        }
        Command::Autostart { state } => {
            let remote = client::reach().await?;
            client::autostart(&remote, state.map(|s| s == "on")).await?;
        }
        Command::Import { config } => {
            let raw = std::fs::read_to_string(&config)
                .with_context(|| format!("Failed to read config file: {config}"))?;
            let remote = client::reach().await?;
            client::import(&remote, &raw).await?;
        }
        Command::Status => {
            let remote = client::reach().await?;
            client::status(&remote).await?;
        }
        Command::Peers { api_url } => {
            let token = tokens.require()?;
            let client = ApiClient::new(&api_url, &token)?;
            let peers = client.list_peers().await?;
            if peers.is_empty() {
                eprintln!("No peers found.");
            } else {
                println!(
                    "{:<6} {:<18} {:<14} {:<10} Device",
                    "ID", "IP", "Status", "Protocol"
                );
                for p in &peers {
                    println!(
                        "{:<6} {:<18} {:<14} {:<10} {}",
                        p.id,
                        p.assigned_ip,
                        p.sync_status,
                        p.protocol,
                        p.device_name.as_deref().unwrap_or("-")
                    );
                }
            }
        }
        Command::Config {
            protocol,
            peer_id,
            api_url,
        } => {
            let token = tokens.require()?;
            let client = ApiClient::new(&api_url, &token)?;
            let config = match (protocol, peer_id) {
                (Protocol::WireGuard | Protocol::AmneziaWg, Some(id)) => {
                    client.peer_config(id).await?
                }
                (Protocol::Vless | Protocol::Foldfin, Some(_)) => {
                    bail!("--peer-id applies only to WireGuard/AmneziaWG")
                }
                (protocol, None) => {
                    provision::config_for(&client, protocol, &auth::device_identity()?, None)
                        .await?
                }
            };
            print!("{config}");
        }
        Command::Logout { api_url } => {
            // Best effort on the server side: a token the server no longer accepts (expired,
            // already signed out elsewhere) is exactly the one that must still go locally.
            if let Some(token) = tokens.load()? {
                match auth::session_id(&token) {
                    Some(session_id) => {
                        match ApiClient::new(&api_url, &token)?
                            .delete_session(session_id)
                            .await
                        {
                            Ok(()) => eprintln!("Session ended on the server."),
                            // Already gone, one way or another: an expired token, or a session
                            // signed out from somewhere else. Exactly the one that must still go
                            // locally.
                            Err(e)
                                if e.is_unauthorized()
                                    || e.refusal().is_some_and(|r| r.status == 404) =>
                            {
                                eprintln!("The server had already ended this session.")
                            }
                            Err(e) => eprintln!("Could not end the session on the server: {e}"),
                        }
                    }
                    None => {
                        eprintln!("Token has no session to end on the server; removing it locally.")
                    }
                }
            }
            tokens.remove()?;
            eprintln!("Logged out.");
        }
    }

    Ok(())
}
