//! The Barge app's Tauri host.
//!
//! The renderer talks to typed commands; the host composes Barge's library, one
//! preferences store and Longhorn's settings surface.

mod commands;
mod machine_state;
mod machines;
mod menu_plan;
mod network;
mod notifications;
mod preferences;
mod settings;
mod storage;
mod tray;
mod work;

use std::sync::Arc;
use tauri::{Emitter, Manager};

fn main() {
    if let Err(error) = run() {
        eprintln!("Barge failed: {error}");
        std::process::exit(1);
    }
}

/// The menu-bar template icon: black with alpha, marked as a template so macOS
/// tints it to match the menu bar. One 2x asset serves every display: macOS
/// downscales it cleanly on 1x, so there is no per-display scale to track.
fn tray_icon() -> tauri::image::Image<'static> {
    tauri::include_image!("icons/tray-template@2x.png")
}

fn should_prevent_exit(code: Option<i32>, has_open_windows: bool) -> bool {
    code.is_none() && !has_open_windows
}

fn run() -> tauri::Result<()> {
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_autostart::Builder::new().build())
        .setup(|app| {
            let root = std::env::var_os("BARGE_APP_CONFIG_DIR")
                .map(std::path::PathBuf::from)
                .unwrap_or(app.path().app_config_dir()?);
            let store = preferences::Store::open(&root).map_err(std::io::Error::other)?;
            // One store, two surfaces: the renderer's commands and Longhorn's
            // settings registry share this handle.
            let settings = longhorn_tauri_settings::SettingsHandlerAssembly::new(store.clone());
            let show_window = store
                .get()
                .map(|preferences| preferences.show_window_at_launch)
                .unwrap_or(true);
            let pending_state = commands::machines::PendingPairState::default();
            let pending_arc = Arc::clone(&pending_state.0);
            let app_handle = app.handle().clone();
            let notifier = notifications::MacOsPairNotifier::new(Arc::new(
                move |machine_name, request_id, approve| match barge_machine::Registry::discover() {
                    Ok(registry) => {
                        if let Err(error) = commands::machines::decide_pair_in(
                            &registry,
                            &pending_arc,
                            machine_name,
                            request_id,
                            approve,
                        ) {
                            eprintln!("Barge could not decide pairing for {machine_name}: {error}");
                        }
                        if let Ok(prompts) = pending_arc.lock().map(|store| store.snapshot()) {
                            if let Err(error) = app_handle.emit("pending-pairs-changed", &prompts) {
                                eprintln!("Barge could not emit pairing update: {error}");
                            }
                        }
                    }
                    Err(error) => {
                        eprintln!(
                            "Barge could not open machine registry for pairing action: {error}"
                        );
                    }
                },
            ));
            app.manage(commands::machines::NotifierState(Arc::new(notifier)));
            app.manage(store);
            app.manage(commands::machines::MachineState::default());
            app.manage(tray::MachinePoll::default());
            app.manage(pending_state);
            app.manage(commands::machines::PairSessionState::default());
            app.manage(commands::local::DoctorState::default());
            app.manage(commands::storage::HousekeepingPreviewState::default());
            app.manage(longhorn_tauri_settings::TauriSettingsState::new(
                std::sync::Arc::new(settings),
            ));
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);
            tray::start(app.handle(), tray_icon())?;
            // macOS can park the menu-bar item off-screen, so the window opens
            // on launch unless the operator turned that off.
            if show_window {
                commands::window::show_main(app.handle())?;
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            if window.label() == "main" && matches!(event, tauri::WindowEvent::Destroyed) {
                if let Some(state) =
                    window.try_state::<commands::storage::HousekeepingPreviewState>()
                {
                    state.cancel_active();
                }
            }
            #[cfg(target_os = "macos")]
            if window.label() == "main" && matches!(event, tauri::WindowEvent::Destroyed) {
                let _ = window
                    .app_handle()
                    .set_activation_policy(tauri::ActivationPolicy::Accessory);
            }
            #[cfg(not(target_os = "macos"))]
            let _ = (window, event);
        })
        .invoke_handler(tauri::generate_handler![
            commands::local::app_version,
            commands::local::doctor_status,
            commands::local::open_moonlight,
            commands::local::open_url,
            commands::machines::machines_list,
            commands::machines::machines_refresh,
            commands::machines::machines_discover,
            commands::machines::machines_pair_start,
            commands::machines::machines_pair_poll,
            commands::machines::machines_pair_cancel,
            commands::machines::machines_pending_pairs,
            commands::machines::machines_approve_pair,
            commands::machines::machines_deny_pair,
            commands::machines::machines_clients,
            commands::machines::machines_revoke_client,
            commands::machines::machines_remove,
            commands::machines::machines_begin,
            commands::machines::machines_action,
            commands::machines::machines_presence_allow,
            commands::machines::machines_presence_auto,
            commands::network::network_status,
            commands::storage::storage_overview,
            commands::storage::storage_areas,
            commands::storage::storage_cleanup_preview,
            commands::storage::storage_housekeeping_preview,
            commands::storage::storage_cancel_housekeeping_preview,
            commands::window::open_main_window,
            commands::window::quit_app,
            commands::work::work_status,
            commands::work::work_service_stop,
            commands::work::work_service_renew,
            commands::work::work_container_release,
            commands::work::work_container_release_preview,
            commands::preferences::preferences_get,
            commands::preferences::preferences_set,
            longhorn_tauri_settings::longhorn_settings_registry,
            longhorn_tauri_settings::longhorn_settings_load
        ])
        .build(tauri::generate_context!())?;
    app.run(|app, event| {
        // AppKit finishes launching after `setup`, and an unbundled binary's
        // finishLaunching resets the Dock icon to the generic executable one,
        // undoing the icon `show_main` set from `setup`. Set it again once
        // the app is ready (app.md, "Window on demand").
        #[cfg(target_os = "macos")]
        if matches!(event, tauri::RunEvent::Ready) {
            commands::window::refresh_dock_icon(app);
        }
        // A second launch reaches the running app here. Reopen the window
        // rather than leaving the operator with an unreachable app.
        #[cfg(target_os = "macos")]
        if let tauri::RunEvent::Reopen {
            has_visible_windows,
            ..
        } = event
        {
            if !has_visible_windows {
                let app = app.clone();
                // A window is built through the event loop, so build it from a
                // worker rather than from inside the loop's own callback.
                tauri::async_runtime::spawn(async move {
                    if let Err(error) = commands::window::show_main(&app) {
                        eprintln!("Barge could not reopen its window: {error}");
                    }
                });
            }
        }
        if let tauri::RunEvent::ExitRequested { api, code, .. } = &event {
            if should_prevent_exit(*code, !app.webview_windows().is_empty()) {
                api.prevent_exit();
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = (app, event);
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::should_prevent_exit;

    #[test]
    fn prevents_unrequested_exit_when_no_windows_are_open() {
        assert!(should_prevent_exit(None, false));
    }

    #[test]
    fn allows_unrequested_exit_when_a_window_is_open() {
        assert!(!should_prevent_exit(None, true));
    }

    #[test]
    fn allows_explicit_exit_when_no_windows_are_open() {
        assert!(!should_prevent_exit(Some(0), false));
    }

    #[test]
    fn allows_explicit_exit_when_a_window_is_open() {
        assert!(!should_prevent_exit(Some(0), true));
    }
}
