//! The window, its frame and its tray.
//!
//! Platform-free, unlike the two modules beside it: the cfg is one level down, in [`crate::tray`]
//! and [`crate::decorations`], which answer with nothing on Android. So there is one copy of each signature here
//! rather than a matching pair, and the bindings look the same on every platform either way.

use crate::decorations::{self, WindowDecorationMode, WindowDecorations};
use crate::tray::{self, TrayView};
use crate::vpn::owner::TunnelOwner;
use tauri::AppHandle;

/// Tell the tray what to say.
///
/// Called by the UI on mount, on a locale change, and whenever what the toggle would do changes —
/// never on every state tick: the words are what travels, and they change far less often than the
/// state they are derived from.
#[tauri::command]
#[specta::specta]
pub fn update_tray(view: TrayView, app: AppHandle) -> Result<(), String> {
    tray::update(&app, view)
}

/// Put the window away. The tunnel, the actor and the tray all carry on.
#[tauri::command]
#[specta::specta]
pub fn hide_to_tray(app: AppHandle) {
    tray::hide(&app);
}

/// Quit for real.
///
/// The exit handler in `lib.rs` takes the tunnel down and flushes the config store on the way out
/// — when the tunnel is this process's — which is why this asks the app to exit rather than doing
/// either of those itself.
#[tauri::command]
#[specta::specta]
pub fn quit_app(app: AppHandle) {
    tray::quit(&app);
}

/// How the window is framed: the saved choice, what the window has now, and whether a restart is
/// needed for the two to agree.
///
/// `None` where there is no frame to choose (Android); the UI hides the control.
#[tauri::command]
#[specta::specta]
pub fn get_window_decorations(app: AppHandle) -> Option<WindowDecorations> {
    decorations::current(&app)
}

/// Save how the window is framed, and apply it now where the platform can.
///
/// On Wayland a live window keeps the frame it was created with; the choice is saved for the next
/// launch and the answer says a restart is required. Everywhere else it applies at once.
#[tauri::command]
#[specta::specta]
pub async fn set_window_decoration_mode(
    app: AppHandle,
    mode: WindowDecorationMode,
) -> Result<WindowDecorations, String> {
    decorations::set_mode(&app, mode)
}

/// Whether this machine reconnects its tunnel on boot.
///
/// `None` where there is nothing to answer: no system service is holding the tunnel, so nothing
/// outlives this app to bring anything back. The UI hides the control rather than showing one that
/// could not do anything.
#[tauri::command]
#[specta::specta]
pub async fn get_resume_on_boot(
    #[allow(unused_variables)] app: AppHandle,
) -> Result<Option<bool>, String> {
    #[cfg(target_os = "linux")]
    {
        use tauri::Manager as _;
        let Some(remote) = app.try_state::<std::sync::Arc<crate::vpn::remote::RemoteActor>>()
        else {
            return Ok(None);
        };
        return Ok(Some(remote.resume_on_boot().await));
    }
    #[cfg(not(target_os = "linux"))]
    Ok(None)
}

/// Turn reconnecting on boot on or off.
///
/// Not `systemctl enable`, and not because that would be harder to call: systemd gives polkit the
/// unit's name for `manage-units` but not for `manage-unit-files`, so no rule can let the `floppa`
/// group enable *this one* unit without an administrator's password. Group membership is what
/// every other thing this app asks of the service is gated by, so the preference lives where that
/// authority reaches — see `VpnRpc::set_resume_on_boot`.
#[tauri::command]
#[specta::specta]
pub async fn set_resume_on_boot(
    #[allow(unused_variables)] app: AppHandle,
    #[allow(unused_variables)] enabled: bool,
) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        use tauri::Manager as _;
        let Some(remote) = app.try_state::<std::sync::Arc<crate::vpn::remote::RemoteActor>>()
        else {
            return Err("no tunnel service is holding the tunnel".into());
        };
        return remote
            .set_resume_on_boot(enabled)
            .await
            .map_err(|e| e.to_string());
    }
    #[cfg(not(target_os = "linux"))]
    Err("this platform has no tunnel service".into())
}

/// Who holds the tunnel this app is showing.
///
/// The UI needs it because the promises differ. "Quitting will disconnect you" is true when the
/// tunnel is in this process and false when the service has it, and a close dialog that says it
/// either way is wrong half the time. It is also the only place a user can be told that a service
/// *is* installed but cannot currently be used. Inspecting health is asynchronous
/// and never changes which process was selected to own the tunnel at startup.
#[tauri::command]
#[specta::specta]
pub async fn get_tunnel_owner(#[allow(unused_variables)] app: AppHandle) -> TunnelOwner {
    #[cfg(not(target_os = "android"))]
    {
        use tauri::Manager as _;
        let owner = app.state::<TunnelOwner>().inner().clone();
        #[cfg(target_os = "linux")]
        return crate::vpn::owner::inspect(&owner).await;
        #[cfg(not(target_os = "linux"))]
        owner
    }
    // Android's tunnel is always in `:vpn`, and that process is not a thing the app quits.
    #[cfg(target_os = "android")]
    TunnelOwner::Service
}
