use std::sync::Mutex;

use tauri::Manager;

use crate::metrics::{Histories, MetricsSnapshot};

pub mod gpu;
pub mod metrics;
pub mod sampler;
mod tray;

/// Shared application state behind the Tauri managed-state registry.
///
/// Both fields are guarded by a `Mutex` so the sampler thread and any IPC
/// command can read or update them concurrently. `last` holds the most recent
/// snapshot (`None` until the first tick); `histories` holds one bounded ring
/// buffer per metric series, feeding the live history window.
pub struct AppState {
    pub last: Mutex<Option<MetricsSnapshot>>,
    pub histories: Mutex<Histories>,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            last: Mutex::new(None),
            histories: Mutex::new(Histories::default()),
        }
    }
}

/// Return the live history for one metric series, reading the series' ring
/// buffer. A series with no points yet reports an empty history. An invalid
/// `metric` value fails deserialization at the IPC boundary and never reaches
/// this function. Mutex poisoning is tolerated: a poisoned guard's inner value
/// is still a valid history to read.
#[tauri::command]
fn get_history(
    metric: crate::metrics::HistoryMetric,
    state: tauri::State<AppState>,
) -> crate::metrics::History {
    state
        .histories
        .lock()
        .map(|h| h.history(metric))
        .unwrap_or_else(|p| p.into_inner().history(metric))
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let mut builder = tauri::Builder::default();

    // The single-instance plugin must be registered before any other plugin so
    // a second launch focuses the running window instead of spawning a new app.
    #[cfg(desktop)]
    {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            // A second launch reuses the running app: show the window, recreating
            // it if a prior close destroyed it, then focus it.
            tray::show_main_window(app);
        }));
        // Registered after single-instance so the app can check for and verify
        // signed updates from the release endpoint.
        builder = builder.plugin(tauri_plugin_updater::Builder::new().build());
        // Registered after the updater so the frontend can relaunch the app to
        // apply a downloaded update.
        builder = builder.plugin(tauri_plugin_process::init());
    }

    builder
        .setup(|app| {
            app.manage(AppState::default());
            // Built on the main thread here; a later task reaches it by id from
            // the sampler thread to update the title.
            tray::build(app)?;
            sampler::spawn(app.handle().clone());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![get_history])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app_handle, event| match event {
            // Closing the last window destroys its webview but must not quit the
            // app: it keeps running in the menu-bar tray. Tauri fires this with
            // `code == None` when every window has closed and with `code == Some`
            // when exit is requested programmatically (tray "Quit" via
            // `app.exit(0)`, `restart`). Prevent the exit only in the None case so
            // Quit and Cmd+Q still terminate the process.
            tauri::RunEvent::ExitRequested { code, api, .. } => {
                if code.is_none() {
                    api.prevent_exit();
                }
            }
            // Clicking the macOS Dock icon of a running app fires a reopen event;
            // show and focus the main window, recreating it if a prior close
            // destroyed it.
            tauri::RunEvent::Reopen { .. } => tray::show_main_window(app_handle),
            _ => {}
        });
}
