//! Whether the desktop draws a frame around the window, as a setting the user chooses.
//!
//! Two modes: `native`, the desktop's own title bar and buttons (what the window always had), and
//! `borderless`, no frame at all, the app's own header being the top of the window. The second one
//! exists for shells that answer a decoration request with "draw it yourself" and then hide the
//! buttons: Phosh on a Linux phone does exactly that, and GTK is left drawing an empty grey title
//! bar above an app whose layout already looks like the Android one. Which mode suits a session is
//! not guessed from the desktop's name or the screen's width — the user picks it.
//!
//! **Where it is stored, and why not with the other GUI preferences.** The webview keeps its
//! preferences in `localStorage` (`pinia-plugin-persistedstate`), and the tunnel's settings belong
//! to whoever holds the tunnel, possibly a root service. This one has to be known before there is a
//! webview to ask — the frame is chosen when the window is created — so it lives in a small file of
//! the GUI's own, `gui-settings.json` in the app's config directory, read here at startup.
//!
//! **When a change takes effect.** Immediately where the windowing backend can add or remove a
//! frame on a live window, and at the next launch where it cannot. tao cannot on Wayland: a window
//! created without decorations gets an empty titlebar widget so that neither GTK nor the
//! compositor draws one, and that is a creation-time arrangement. So on Wayland the choice is saved
//! and the current window keeps the frame it was created with, and the UI is told a restart is
//! needed. The backend is read from the window's native handle, not from session variables, so an
//! X11 window under a Wayland session (XWayland) is correctly treated as X11.
//!
//! On Android there is no frame to choose and this module is a set of no-ops.

// The file and the decision are only reached from the desktop half, but stay compiled everywhere
// so their tests run on the host.
#![cfg_attr(not(desktop), allow(dead_code))]

use serde::{Deserialize, Serialize};
use specta::Type;
use std::path::Path;
use tracing::warn;

/// How the main window is framed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "lowercase")]
pub enum WindowDecorationMode {
    /// The desktop draws the title bar and the window buttons.
    #[default]
    Native,
    /// No frame: the app's header is the top of the window, and moving and closing it are the
    /// header's and the tray's job.
    Borderless,
}

impl WindowDecorationMode {
    /// Whether a window in this mode asks for decorations.
    pub const fn decorated(self) -> bool {
        matches!(self, Self::Native)
    }
}

/// What the UI is told about the window frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
pub struct WindowDecorations {
    /// The saved choice: what the next launch creates the window with.
    pub mode: WindowDecorationMode,
    /// What the window on screen has now. The header's drag region and close button follow this
    /// one, not `mode`: a window that kept its native frame needs neither.
    pub active: WindowDecorationMode,
    /// The saved choice is not what the window has, and only a restart will change that.
    pub restart_required: bool,
}

impl WindowDecorations {
    fn new(mode: WindowDecorationMode, active: WindowDecorationMode) -> Self {
        Self {
            mode,
            active,
            restart_required: mode != active,
        }
    }
}

/// Whether a requested mode is applied to the live window now, or left for the next launch.
///
/// `live` is whether the backend can change a live window's frame at all (false on Wayland). A
/// request for the mode the window already has changes nothing either way.
pub(crate) fn should_apply_live(
    live: bool,
    active: WindowDecorationMode,
    requested: WindowDecorationMode,
) -> bool {
    live && active != requested
}

/// The GUI's own preference file. Only what Rust needs before the webview exists belongs here;
/// everything else stays in the webview's storage.
const FILE_NAME: &str = "gui-settings.json";

/// The contents of [`FILE_NAME`].
///
/// Every field defaults, and fields this version does not know are ignored rather than rejected:
/// the file is written by the app alone, and a downgrade after a newer version added a field must
/// not cost the user the settings this version does understand.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct GuiSettings {
    window_decoration_mode: WindowDecorationMode,
}

/// Read the file. Never fails: a missing file is the defaults, and an unreadable or malformed one
/// is reported and treated as the defaults too, because the window has to be created either way and
/// the native frame is the one that cannot leave a user without window buttons.
fn read(path: &Path) -> GuiSettings {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return GuiSettings::default(),
        Err(e) => {
            warn!(path = %path.display(), error = %e, "could not read the GUI settings; using defaults");
            return GuiSettings::default();
        }
    };
    serde_json::from_slice(&bytes).unwrap_or_else(|e| {
        warn!(path = %path.display(), error = %e, "the GUI settings are malformed; using defaults");
        GuiSettings::default()
    })
}

/// Write the file atomically, so a crash mid-write leaves the old choice rather than none.
fn write(path: &Path, settings: &GuiSettings) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("could not create {}: {e}", dir.display()))?;
    }
    let bytes = serde_json::to_vec_pretty(settings).map_err(|e| e.to_string())?;
    crate::vpn::private_file::write_private(path, &bytes)
        .map_err(|e| format!("could not write {}: {e}", path.display()))
}

#[cfg(desktop)]
mod imp {
    use super::{
        FILE_NAME, GuiSettings, WindowDecorationMode, WindowDecorations, read, should_apply_live,
        write,
    };
    use std::path::PathBuf;
    use std::sync::Mutex;
    use tauri::utils::config::WindowConfig;
    use tauri::{AppHandle, Manager, WebviewWindow};
    use tracing::{info, warn};

    /// The window every one of these operations is about; the same one `tray.rs` names.
    const MAIN: &str = "main";

    /// What this process knows about the frame: the saved choice and the window's actual one,
    /// under one lock so a save and the live change it causes are never seen half done.
    struct Frame {
        saved: WindowDecorationMode,
        active: WindowDecorationMode,
    }

    struct WindowFrame {
        /// `None` when the app's config directory could not be resolved: the window is then
        /// framed natively and changes cannot be saved.
        path: Option<PathBuf>,
        /// Whether the backend can change the frame of a live window (false on Wayland).
        live: bool,
        frame: Mutex<Frame>,
    }

    /// Take the main window out of what Tauri creates by itself, and return its configuration so
    /// [`create_main_window`] can create it with the saved frame.
    ///
    /// The window stays declared in `tauri.conf.json5` — size, title and everything else still
    /// come from there — and only its creation moves into `setup`, because Tauri creates declared
    /// windows before any code of ours has run, and decorations are fixed at creation on Wayland.
    pub fn take_main_window<R: tauri::Runtime>(
        context: &mut tauri::Context<R>,
    ) -> Option<WindowConfig> {
        let config = context
            .config_mut()
            .app
            .windows
            .iter_mut()
            .find(|window| window.label == MAIN)?;
        let declared = config.clone();
        config.create = false;
        Some(declared)
    }

    /// Create the main window with the saved frame. Called from `setup`, before anything that
    /// expects the window to exist (the tray watches its close button).
    pub fn create_main_window(app: &tauri::App, config: &WindowConfig) -> tauri::Result<()> {
        let path = match app.path().app_config_dir() {
            Ok(dir) => Some(dir.join(FILE_NAME)),
            Err(e) => {
                warn!(error = %e, "no config directory for the GUI settings; using the native frame");
                None
            }
        };
        let mode = path
            .as_deref()
            .map(read)
            .unwrap_or_default()
            .window_decoration_mode;
        let window = tauri::WebviewWindowBuilder::from_config(app, config)?
            .decorations(mode.decorated())
            .build()?;
        let live = can_change_live(&window);
        info!(?mode, live, "main window created");
        app.manage(WindowFrame {
            path,
            live,
            frame: Mutex::new(Frame {
                saved: mode,
                active: mode,
            }),
        });
        Ok(())
    }

    /// Whether this window's frame can be changed while it is open.
    ///
    /// Read from the native handle rather than `WAYLAND_DISPLAY`/`XDG_SESSION_TYPE`: what matters
    /// is which backend GTK actually picked for this window. A handle that cannot be read counts as
    /// "no": the choice is still saved, and asking for a restart is the answer that cannot leave a
    /// half-changed window behind.
    #[cfg(target_os = "linux")]
    fn can_change_live(window: &WebviewWindow) -> bool {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        match window.window_handle() {
            Ok(handle) => !matches!(handle.as_raw(), RawWindowHandle::Wayland(_)),
            Err(e) => {
                warn!(error = %e, "could not read the window's native handle; frame changes wait for a restart");
                false
            }
        }
    }

    /// Windows and macOS change a live window's frame.
    #[cfg(not(target_os = "linux"))]
    fn can_change_live(_window: &WebviewWindow) -> bool {
        true
    }

    /// The frame as the UI should see it. `None` if the window was not created by
    /// [`create_main_window`], which only happens if the config stopped declaring it.
    pub fn current(app: &AppHandle) -> Option<WindowDecorations> {
        let state = app.try_state::<WindowFrame>()?;
        let frame = state.frame.lock().unwrap_or_else(|e| e.into_inner());
        Some(WindowDecorations::new(frame.saved, frame.active))
    }

    /// Save a new mode, and apply it now where the backend allows.
    ///
    /// Saved first: the choice is what the user asked for, and it holds for the next launch even
    /// when applying it now is impossible (Wayland) or fails. A failure to apply is reported in
    /// the log and shows up in the answer as a restart being required — which is the truth.
    pub fn set_mode(
        app: &AppHandle,
        mode: WindowDecorationMode,
    ) -> Result<WindowDecorations, String> {
        let state = app
            .try_state::<WindowFrame>()
            .ok_or("the window frame is not managed by this app")?;
        let path = state
            .path
            .as_deref()
            .ok_or("there is no config directory to save the window frame in")?;
        let mut frame = state.frame.lock().unwrap_or_else(|e| e.into_inner());
        if frame.saved != mode {
            write(
                path,
                &GuiSettings {
                    window_decoration_mode: mode,
                },
            )?;
            frame.saved = mode;
            info!(?mode, "window frame saved");
        }
        if should_apply_live(state.live, frame.active, mode) {
            match app.get_webview_window(MAIN) {
                Some(window) => match window.set_decorations(mode.decorated()) {
                    Ok(()) => {
                        frame.active = mode;
                        info!(?mode, "window frame applied");
                    }
                    Err(e) => {
                        warn!(error = %e, "could not change the window frame; it applies at the next launch")
                    }
                },
                None => warn!(window = MAIN, "no window to apply the frame to"),
            }
        }
        Ok(WindowDecorations::new(frame.saved, frame.active))
    }
}

#[cfg(not(desktop))]
mod imp {
    use super::{WindowDecorationMode, WindowDecorations};
    use tauri::AppHandle;

    pub fn current(_app: &AppHandle) -> Option<WindowDecorations> {
        None
    }

    pub fn set_mode(
        _app: &AppHandle,
        _mode: WindowDecorationMode,
    ) -> Result<WindowDecorations, String> {
        Err("this platform has no window frame to choose".into())
    }
}

#[cfg(desktop)]
pub use imp::{create_main_window, take_main_window};
pub use imp::{current, set_mode};

#[cfg(test)]
mod tests {
    use super::WindowDecorationMode::{Borderless, Native};
    use super::*;

    #[test]
    fn a_change_is_applied_live_only_where_the_backend_can_and_only_if_it_is_a_change() {
        for active in [Native, Borderless] {
            for requested in [Native, Borderless] {
                // Wayland: never touched live, whatever was asked.
                assert!(!should_apply_live(false, active, requested));
                // Everywhere else: exactly when it differs from what the window has.
                assert_eq!(
                    should_apply_live(true, active, requested),
                    active != requested
                );
            }
        }
    }

    #[test]
    fn a_restart_is_required_exactly_when_the_window_differs_from_the_saved_choice() {
        assert!(!WindowDecorations::new(Native, Native).restart_required);
        assert!(!WindowDecorations::new(Borderless, Borderless).restart_required);
        // Saved on Wayland, window unchanged.
        assert!(WindowDecorations::new(Borderless, Native).restart_required);
        // Saved back on Wayland after a launch in borderless mode.
        assert!(WindowDecorations::new(Native, Borderless).restart_required);
    }

    #[test]
    fn only_native_asks_for_decorations() {
        assert!(Native.decorated());
        assert!(!Borderless.decorated());
    }

    #[test]
    fn the_default_is_todays_native_frame() {
        assert_eq!(WindowDecorationMode::default(), Native);
        assert_eq!(GuiSettings::default().window_decoration_mode, Native);
    }

    #[test]
    fn modes_cross_the_wire_in_lowercase() {
        assert_eq!(serde_json::to_value(Native).unwrap(), "native");
        assert_eq!(serde_json::to_value(Borderless).unwrap(), "borderless");
        let snapshot = serde_json::to_value(WindowDecorations::new(Borderless, Native)).unwrap();
        assert_eq!(
            snapshot,
            serde_json::json!({ "mode": "borderless", "active": "native", "restart_required": true })
        );
    }

    #[test]
    fn a_missing_file_reads_as_the_defaults_and_is_not_created() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        assert_eq!(read(&path), GuiSettings::default());
        assert!(!path.exists(), "reading must not write the defaults out");
    }

    #[test]
    fn a_saved_mode_survives_a_round_trip_through_the_file() {
        let dir = tempfile::tempdir().unwrap();
        // A directory that does not exist yet, as on a first launch.
        let path = dir.path().join("dev.okhsunrog.floppa-vpn").join(FILE_NAME);
        let borderless = GuiSettings {
            window_decoration_mode: Borderless,
        };
        write(&path, &borderless).unwrap();
        assert_eq!(read(&path), borderless);
        write(&path, &GuiSettings::default()).unwrap();
        assert_eq!(read(&path).window_decoration_mode, Native);

        let stored: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            stored,
            serde_json::json!({ "window_decoration_mode": "native" })
        );
    }

    #[test]
    fn a_damaged_or_foreign_file_falls_back_to_the_native_frame() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        for body in [
            "",
            "not json",
            "[]",
            r#"{"window_decoration_mode": "transparent"}"#,
            r#"{"window_decoration_mode": 1}"#,
        ] {
            std::fs::write(&path, body).unwrap();
            assert_eq!(read(&path).window_decoration_mode, Native, "{body:?}");
        }
    }

    #[test]
    fn missing_and_unknown_fields_do_not_cost_the_known_ones() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        std::fs::write(&path, "{}").unwrap();
        assert_eq!(read(&path), GuiSettings::default());
        // As a newer version might write it.
        std::fs::write(
            &path,
            r#"{"window_decoration_mode": "borderless", "window_corner_radius": 10}"#,
        )
        .unwrap();
        assert_eq!(read(&path).window_decoration_mode, Borderless);
    }
}
