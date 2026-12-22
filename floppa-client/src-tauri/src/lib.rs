/// One tracing setup for both processes, and the diagnostic captures on top of it. Shared with
/// `floppa`, so re-exported rather than referenced through the crate name.
pub mod logging {
    pub use floppa_vpn_core::logging::*;
}
pub mod decorations;
mod network;
pub mod provision;
pub mod tray;
pub mod vpn;

use std::sync::Arc;
use tauri::Manager;
use tauri_plugin_deep_link::DeepLinkExt;
#[allow(unused_imports)]
use tracing::{info, warn};
#[cfg(not(target_os = "android"))]
use vpn::create_backend;
use vpn::{PlatformImpl, get_platform};

#[cfg(not(any(target_os = "android", target_os = "ios")))]
#[derive(Clone, serde::Serialize)]
struct SingleInstancePayload {
    args: Vec<String>,
    cwd: String,
}

/// The command and event surface that crosses into TypeScript.
///
/// Split out of [`run`] so the `export-bindings` binary can produce `bindings.ts` from the same
/// definition without starting an app. Building this touches no window, no runtime and no VPN
/// state — it is type reflection and nothing else — which is why regenerating bindings does not
/// need a GUI.
pub fn specta_builder() -> tauri_specta::Builder<tauri::Wry> {
    tauri_specta::Builder::<tauri::Wry>::new()
        .commands(tauri_specta::collect_commands![
            network::configure_http,
            network::native_http,
            network::cancel_http,
            vpn::commands::get_device_id,
            vpn::commands::get_device_name,
            vpn::commands::tunnel_set_intent_up,
            vpn::commands::tunnel_get_settings,
            vpn::commands::tunnel_update_settings,
            vpn::commands::tunnel_connect_configured,
            vpn::commands::tunnel_set_intent_down,
            vpn::commands::tunnel_await_cycle,
            vpn::commands::tunnel_get_state,
            vpn::commands::import_config,
            vpn::commands::clear_configs,
            vpn::commands::forget_preferred_protocol,
            vpn::commands::get_installed_apps,
            vpn::commands::is_battery_optimization_disabled,
            vpn::commands::request_disable_battery_optimization,
            vpn::commands::are_notifications_enabled,
            vpn::commands::open_notification_settings,
            vpn::commands::get_safe_area_insets,
            vpn::commands::set_status_bar_style,
            vpn::commands::get_log_capture_status,
            vpn::commands::start_log_capture,
            vpn::commands::stop_log_capture,
            vpn::commands::export_logs,
            vpn::commands::diagnostic_history,
            vpn::commands::mark_incident,
            vpn::commands::report_ui_event,
            vpn::commands::get_log_config,
            vpn::commands::set_log_config,
            vpn::commands::webview_log,
            vpn::commands::set_server_session,
            vpn::commands::sync_peers,
            vpn::commands::update_tray,
            vpn::commands::hide_to_tray,
            vpn::commands::quit_app,
            vpn::commands::get_tunnel_owner,
            vpn::commands::get_resume_on_boot,
            vpn::commands::set_resume_on_boot,
            vpn::commands::get_window_decorations,
            vpn::commands::set_window_decoration_mode,
        ])
        .events(tauri_specta::collect_events![
            vpn::events::TunnelStateChanged,
            vpn::events::TrayToggleRequested,
            vpn::events::WindowCloseRequested
        ])
        // specta rc.25 forbids exporting BigInt-style types (i64/u64/usize/…) by default.
        // We export them as TS `number` (as before the upgrade) — IDs/byte counters stay numbers.
        .dangerously_cast_bigints_to_number()
}

/// Write the TypeScript bindings for the surface [`specta_builder`] declares.
///
/// The one place the exporter is configured, so a file written by the standalone binary and one
/// written by a running dev build are byte-identical — a difference between them would show up as
/// a spurious diff and teach everyone to ignore the real ones.
pub fn export_bindings(path: impl AsRef<std::path::Path>) -> Result<(), String> {
    specta_builder()
        .export(
            specta_typescript::Typescript::default().header("/* eslint-disable */\n// @ts-nocheck"),
            path.as_ref(),
        )
        .map_err(|e| e.to_string())?;
    let source = std::fs::read_to_string(path.as_ref()).map_err(|e| e.to_string())?;
    let normalized = source
        .lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    std::fs::write(path, normalized).map_err(|e| e.to_string())
}

/// The actor in this process: the backend, the platform layer and the journal, as the app has
/// always assembled them.
///
/// One function rather than two branches of the same code, because this is now reached from two
/// places — a platform with no service, and a platform that has one that is not there.
#[cfg(not(target_os = "android"))]
fn in_process_actor(
    app: &tauri::App,
    spawn: &vpn::actor::Spawn,
    log_dir: &std::path::Path,
) -> Result<vpn::actor::handle::TunnelHandle, Box<dyn std::error::Error>> {
    let backend = app.state::<Arc<dyn vpn::VpnBackend>>().inner().clone();
    let platform = app.state::<Arc<PlatformImpl>>().inner().clone();
    let journal = vpn::config::config_dir()
        .ok()
        .map(|dir| vpn::rollback::Journal::new(vpn::rollback::Journal::default_path(&dir)));
    app.manage(vpn::diagnostics::Client::default());
    app.manage(logging::capture::CaptureSession::new(
        log_dir.to_path_buf(),
        Arc::new(logging::capture::BackendRelay(backend.clone())),
    ));
    tauri::async_runtime::block_on(vpn::actor::TunnelActor::spawn(
        backend,
        platform,
        journal,
        spawn.clone(),
        vpn::actor::deployment::Deployment::default(),
    ))
    .map_err(Into::into)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let specta_builder = specta_builder();

    // Keep a dev build self-correcting: `bun tauri dev` still refreshes the bindings on startup.
    // Reported rather than propagated, because a second instance launched from a deep-link handler
    // runs from a different working directory and only needs to relay its argv.
    #[cfg(all(debug_assertions, not(target_os = "android")))]
    {
        if let Err(err) = export_bindings("../src/bindings.ts") {
            eprintln!("Warning: Failed to export TypeScript bindings: {err}");
        }
    }

    // The platform is stateless and shared; the tunnel state lives inside the actor.
    let platform: Arc<PlatformImpl> = Arc::new(get_platform());

    // Create VPN backend (desktop — Android backend is created in setup() where app paths are available)
    #[cfg(not(target_os = "android"))]
    let backend = create_backend();

    #[allow(unused_mut)]
    let mut builder = tauri::Builder::default().manage(network::NetworkState::default());

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        use tauri::Emitter;
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, argv, cwd| {
            info!("Single-instance callback received: argv={argv:?}, cwd={cwd}");
            // Launching the app again is how someone who put it in the tray asks for it back —
            // the second process finds the first and exits, and without this nothing visible
            // happens at all.
            crate::tray::show_window(app);
            let payload = SingleInstancePayload { args: argv, cwd };
            if let Err(err) = app.emit("single-instance", payload) {
                warn!("Failed to emit single-instance event: {err}");
            }
        }));
    }

    // Register desktop backend before builder chain (Android backend registered in setup())
    #[cfg(not(target_os = "android"))]
    {
        builder = builder.manage(backend);
    }

    builder = builder
        .plugin(tauri_plugin_deep_link::init())
        .plugin(tauri_plugin_os::init())
        .plugin(tauri_plugin_opener::init())
        .manage(platform.clone())
        .invoke_handler(specta_builder.invoke_handler());

    // Desktop-only: fs and dialog plugins
    #[cfg(not(target_os = "android"))]
    {
        builder = builder
            .plugin(tauri_plugin_fs::init())
            .plugin(tauri_plugin_dialog::init());
    }

    // Android-only: android_fs plugin
    #[cfg(target_os = "android")]
    {
        builder = builder.plugin(tauri_plugin_android_fs::init());
    }

    // Add VPN plugin on mobile platforms
    #[cfg(mobile)]
    {
        builder = builder.plugin(tauri_plugin_vpn::init());
    }

    // The bridge an MCP server drives this app through — reading the DOM and clicking things —
    // so that checking a UI change is a measurement rather than a screenshot and a guess.
    //
    // Two gates, not one. The feature is off by default, so a release build does not contain the
    // plugin at all; `debug_assertions` is the belt to that pair of braces, because what this
    // starts is a websocket server that takes commands, and no argument to a release build should
    // be able to turn one on.
    #[cfg(all(debug_assertions, feature = "mcp-bridge"))]
    {
        // Loopback rather than the plugin's default of every interface: this app is a VPN client,
        // and a port that drives its UI is not one to offer the network it is attached to.
        builder = builder.plugin(
            tauri_plugin_mcp_bridge::Builder::new()
                .bind_address("127.0.0.1")
                .build(),
        );
    }

    // On desktop the main window is created in `setup` rather than by Tauri, so that it can be
    // created with the frame the user saved (src/decorations.rs). Its declaration stays in the
    // config; Android creates it exactly as before.
    #[allow(unused_mut)]
    let mut context = tauri::generate_context!();
    #[cfg(desktop)]
    let main_window = decorations::take_main_window(&mut context);

    let app = builder
        .setup(move |#[allow(unused_variables)] app| {
            // Register the event registry. Not optional: emitting without it panics with
            // "EventRegistry not found in Tauri state". The builder can simply be moved in here,
            // because invoke_handler() borrows and was already evaluated above.
            specta_builder.mount_events(app);

            // Set up log directory and init tracing with file logging
            let log_dir = app
                .path()
                .app_data_dir()
                .expect("Failed to get app data dir")
                .join("logs");
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            let history_dir = vpn::config::config_dir();
            #[cfg(not(any(target_os = "linux", target_os = "windows")))]
            let history_dir = app.path().app_data_dir();
            if let Ok(root) = history_dir {
                vpn::diagnostics::init(&root, vpn::diagnostics::Role::Ui);
            }
            logging::init_tracing(&log_dir, logging::LogProcess::Ui);
            info!("Logging initialized.");

            // Before the tray, which watches this window's close button, and before anything
            // slow: a window that appears late looks like an app that did not start.
            #[cfg(desktop)]
            match &main_window {
                Some(config) => decorations::create_main_window(app, config)?,
                None => warn!("the config declares no main window"),
            }

            // Standalone GUI/CLI share the desktop scope. No legacy data is imported.
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            vpn::config::init_config_dir(vpn::config::config_dir()?);
            #[cfg(not(any(target_os = "linux", target_os = "windows")))]
            if let Ok(config_dir) = app.path().app_config_dir() {
                vpn::config::init_config_dir(config_dir);
            }

            #[cfg(not(mobile))]
            {
                // Registering repoints the system-wide floppa:// handler at the current binary.
                // A debug build doing that hijacks deep links from the installed release app
                // (and a dev binary needs the vite dev server to even render), so debug builds
                // only register when explicitly asked to via FLOPPA_REGISTER_DEEP_LINK=1.
                if !cfg!(debug_assertions) || std::env::var_os("FLOPPA_REGISTER_DEEP_LINK").is_some()
                {
                    match app.deep_link().register_all() {
                        Ok(()) => info!("Deep-link schemes registered."),
                        Err(err) => warn!("Failed to register deep-link schemes: {err}"),
                    }
                } else {
                    info!(
                        "Debug build: skipping deep-link scheme registration (set FLOPPA_REGISTER_DEEP_LINK=1 to register)."
                    );
                }
            }

            {
                let handle = app.handle().clone();
                app.deep_link().on_open_url(move |event| {
                    let urls = event.urls();
                    info!("Deep-link event received in Rust runtime: {urls:?}");
                    // A login link is an instruction to come back; the window may be in the tray.
                    tray::show_window(&handle);
                });
            }

            // What lets the bridge's injected script call the plugin's own commands. Added here
            // rather than dropped into `capabilities/`, because tauri-build reads every file in
            // that directory on every build, and a permission naming a plugin the default
            // feature set does not compile would fail the build for everyone.
            #[cfg(all(debug_assertions, feature = "mcp-bridge"))]
            app.handle()
                .add_capability(include_str!("../mcp-bridge-capability.json"))?;

            // The tray, and with it what the window's close button means. Desktop only, and
            // built before anything that can take time: it is what keeps the app reachable, so
            // a slow start should not be a stretch with no icon and no way to quit.
            tray::setup(app.handle());

            // `setup` runs outside a Tokio runtime, so everything started here has to go through
            // Tauri's handle. It is passed in rather than assumed, because the same code also runs
            // in the `:vpn` process, which owns its runtime.
            let spawn: vpn::actor::Spawn = Arc::new(|task| {
                tauri::async_runtime::spawn(task);
            });

            // Where the tunnel is decided.
            //
            // On desktop: here. On Android: in `:vpn`, and this process holds a socket to it —
            // because Android freezes this one in the background, and an actor that cannot run
            // cannot reconnect a tunnel that died while the phone was in a pocket.
            #[cfg(target_os = "android")]
            let handle = {
                let dir = app
                    .path()
                    .app_data_dir()
                    .expect("Failed to get app data dir");
                let process = Arc::new(vpn::process::ServiceProcess::new(app.handle().clone()));
                let remote = vpn::remote::RemoteActor::new(&dir, process, &spawn);
                // The capture session relays the log calls to the process that writes the tunnel's
                // logs, which is the same one holding the actor.
                app.manage(vpn::diagnostics::Client::remote(remote.clone()));
                app.manage(logging::capture::CaptureSession::new(
                    log_dir.clone(),
                    remote.clone(),
                ));
                vpn::actor::handle::TunnelHandle::remote(remote)
            };

            // On desktop the tunnel is either the system service's or this process's, and which
            // one is settled here, once. Blocking is deliberate and cheap: the check is a connect
            // to a Unix socket, which does not wait on the peer, and everything after this point
            // needs the answer — including the command surface, which is registered before the
            // webview can call into it.
            #[cfg(not(target_os = "android"))]
            let owner = tauri::async_runtime::block_on(vpn::owner::decide());

            #[cfg(target_os = "linux")]
            let handle = if !owner.owns_the_tunnel() {
                let remote = vpn::client_mode::system_remote(&spawn);
                // Keep the capture relay on the remote owner. The Linux service logs to
                // journald; GUI export does not currently include those journal entries.
                app.manage(vpn::diagnostics::Client::remote(remote.clone()));
                app.manage(logging::capture::CaptureSession::new(
                    log_dir.clone(),
                    remote.clone(),
                ));
                // Kept beside the handle, because some of what a client may ask the service is
                // not about the tunnel and so is not on `TunnelControl` — whether this machine
                // reconnects on boot, for one.
                app.manage(remote.clone());
                vpn::actor::handle::TunnelHandle::remote(remote)
            } else {
                in_process_actor(app, &spawn, &log_dir)?
            };

            #[cfg(all(not(target_os = "android"), not(target_os = "linux")))]
            let handle = in_process_actor(app, &spawn, &log_dir)?;

            // Repairing a peer the server deleted. Started only where the actor actually is — on
            // Android that is `:vpn`, on Linux with a service that is the service, and a second
            // watcher would race the first for the same dead peer.
            #[cfg(not(target_os = "android"))]
            if owner.owns_the_tunnel() {
                provision::watcher::watch(handle.clone(), spawn.clone(), env!("CARGO_PKG_VERSION"));
            }

            // The bridge from the actor's state to the UI. It is here rather than inside the actor
            // because emitting a Tauri event is something only this process can do — the actor
            // publishes, and whoever hosts it decides who hears.
            {
                let mut states = handle.states();
                tauri::async_runtime::spawn({
                    let app = app.handle().clone();
                    async move {
                        use tauri_specta::Event as _;
                        // A `watch` gives a slow listener the newest value rather than a backlog:
                        // the UI wants what is true now, never a replay of what was.
                        while states.changed().await.is_ok() {
                            let state = states.borrow_and_update().clone();
                            if let Err(e) = vpn::events::TunnelStateChanged(state).emit(&app) {
                                warn!(error = %e, "failed to emit the tunnel state");
                            }
                        }
                    }
                });
            }

            #[cfg(not(target_os = "android"))]
            app.manage(owner);

            app.manage(handle);

            Ok(())
        })
        .build(context)
        .expect("error while building tauri application");

    app.run(
        |#[allow(unused_variables)] app_handle, #[allow(unused_variables)] event| {
            // Graceful teardown on desktop exit — of a tunnel this process owns.
            //
            // Asking the actor to go down and waiting for it to actually be down, rather than
            // reaching past it into the tunnel: it holds the record of what was applied, so it is
            // the only thing that can undo exactly that. The previous version was gated on the
            // tunnel still reporting as running, which left routes and DNS behind whenever the
            // tunnel had already died.
            //
            // When the service holds it, none of this runs. Quitting is then just a client
            // leaving, and taking the tunnel down on the way out would undo the entire reason the
            // service exists — including for whoever else is using it.
            #[cfg(not(target_os = "android"))]
            if let tauri::RunEvent::Exit = event
                && app_handle
                    .state::<vpn::owner::TunnelOwner>()
                    .owns_the_tunnel()
            {
                use vpn::actor::handle::TunnelHandle;

                let handle = app_handle.state::<TunnelHandle>().inner().clone();
                tauri::async_runtime::block_on(async move {
                    let _ = handle
                        .set_intent(vpn::actor::handle::IntentRequest::Down)
                        .await;
                    match tokio::time::timeout(
                        std::time::Duration::from_secs(10),
                        handle.await_quiescent(),
                    )
                    .await
                    {
                        Ok(()) => info!("VPN cleanup complete"),
                        Err(_) => warn!("timed out waiting for the tunnel to settle on exit"),
                    }
                    // The store writes from a task of its own, so a wipe or an import issued
                    // just before quitting may still be in its queue. Bounded, because a keyring
                    // write can block on an unlock dialog nobody is left to answer.
                    match tokio::time::timeout(
                        std::time::Duration::from_secs(5),
                        handle.flush_configs(),
                    )
                    .await
                    {
                        Ok(()) => info!("config store flushed"),
                        Err(_) => warn!("timed out waiting for the config store to flush on exit"),
                    }
                });
            }
            if matches!(event, tauri::RunEvent::Exit) {
                vpn::diagnostics::shutdown();
            }
        },
    );
}
