// No console window in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;
mod hub;
mod web;

use hub::Hub;
use serde_json::Value;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, RunEvent, State, WindowEvent};

struct AppState {
    hub: Arc<Hub>,
    quitting: AtomicBool,
}

fn str_of<'a>(b: &'a Value, k: &str) -> &'a str {
    b.get(k).and_then(Value::as_str).unwrap_or("")
}

/// Every button in the window ends up here. `path` names the action (the same names the
/// browser version used), `body` carries its arguments.
#[tauri::command]
async fn action(state: State<'_, AppState>, path: String, body: Value) -> Result<(), String> {
    let hub = state.hub.clone();
    let id = str_of(&body, "account").to_string();
    match path.as_str() {
        "/api/login" => hub.login(str_of(&body, "username"), str_of(&body, "password")),
        "/api/guard" => hub.submit_guard(str_of(&body, "code")),
        "/api/qr-login" => hub.start_qr(),
        "/api/cancel-login" => {
            hub.cancel_login();
            Ok(())
        }
        "/api/remove-account" => hub.remove_account(&id),
        "/api/start-all" => hub.start_all().await,
        "/api/stop-all" => {
            hub.stop_all();
            Ok(())
        }
        "/api/start" => hub.start(&id).await,
        "/api/stop" => hub.stop(&id),
        "/api/mode" => hub.set_mode(&id, str_of(&body, "mode")),
        "/api/settings" => hub.update_settings(&id, &body),
        "/api/idle-apps" => {
            let list = body.get("appids").and_then(Value::as_array).cloned().ok_or("Expected a list of app IDs.")?;
            hub.set_idle_apps(&id, &list)
        }
        "/api/check-now" => hub.check_now(&id).await,
        "/api/persona" => {
            let p = body.get("persona").and_then(Value::as_u64).ok_or("Unknown status.")?;
            hub.set_persona(&id, u8::try_from(p).map_err(|_| "Unknown status.")?)
        }
        "/api/redeem" => {
            let keys: Vec<String> = body
                .get("keys")
                .and_then(Value::as_array)
                .ok_or("Expected a list of keys.")?
                .iter()
                .map(|k| k.as_str().map(String::from).unwrap_or_else(|| k.to_string()))
                .collect();
            hub.redeem_keys(&id, &keys)
        }
        "/api/redeem-clear" => hub.clear_redeem(&id),
        _ => Err("Unknown action.".into()),
    }
}

#[tauri::command]
fn state(state: State<'_, AppState>) -> Value {
    state.hub.snapshot()
}

fn show_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
    }
}

fn quit(app: &AppHandle) {
    let st = app.state::<AppState>();
    if st.quitting.swap(true, Ordering::SeqCst) {
        return;
    }
    let hub = st.hub.clone();
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        hub.shutdown().await;
        app.exit(0);
    });
}

fn main() {
    let (hub, _import_note) = Hub::new();

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| show_window(app)))
        .manage(AppState { hub: hub.clone(), quitting: AtomicBool::new(false) })
        .invoke_handler(tauri::generate_handler![action, state])
        .setup(move |app| {
            let handle = app.handle().clone();

            // The window is built here rather than from the config so its browser cache goes to
            // C:\SteamIdler\webview instead of AppData.
            let win_cfg = app.config().app.windows.iter().find(|w| w.label == "main").cloned().expect("main window config");
            tauri::WebviewWindowBuilder::from_config(app, &win_cfg)?
                .data_directory(config::webview_dir())
                .build()?;

            // Tray icon: closing the window while games run keeps idling in the background.
            let show = MenuItem::with_id(app, "show", "Open Steam Idler", true, None::<&str>)?;
            let start_all = MenuItem::with_id(app, "start-all", "Start all", true, None::<&str>)?;
            let stop_all = MenuItem::with_id(app, "stop-all", "Stop all", true, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let sep = PredefinedMenuItem::separator(app)?;
            let sep2 = PredefinedMenuItem::separator(app)?;
            let menu = Menu::with_items(app, &[&show, &sep, &start_all, &stop_all, &sep2, &quit_item])?;
            let tray = TrayIconBuilder::with_id("tray")
                .icon(app.default_window_icon().cloned().expect("window icon"))
                .tooltip("Steam Idler")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| {
                    let hub = app.state::<AppState>().hub.clone();
                    match event.id().as_ref() {
                        "show" => show_window(app),
                        "start-all" => {
                            tauri::async_runtime::spawn(async move {
                                let _ = hub.start_all().await;
                            });
                        }
                        "stop-all" => hub.stop_all(),
                        "quit" => quit(app),
                        _ => {}
                    }
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                        show_window(tray.app_handle());
                    }
                })
                .build(app)?;

            // Push the state to the window whenever something changes (at most every 80 ms).
            let h = hub.clone();
            let emit_handle = handle.clone();
            tauri::async_runtime::spawn(async move {
                let mut last_tip = String::new();
                loop {
                    h.wait_changed().await;
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    let _ = emit_handle.emit("state", h.snapshot());
                    let (accounts, games) = h.summary();
                    let tip = if accounts == 0 {
                        "Steam Idler".to_string()
                    } else {
                        format!("Steam Idler: {games} game{} running", if games == 1 { "" } else { "s" })
                    };
                    if tip != last_tip {
                        let _ = tray.set_tooltip(Some(&tip));
                        last_tip = tip;
                    }
                }
            });

            hub.sign_in_saved();
            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                let app = window.app_handle();
                let st = app.state::<AppState>();
                if st.quitting.load(Ordering::SeqCst) {
                    return;
                }
                api.prevent_close();
                if st.hub.any_running() {
                    // Keep idling in the background; the tray icon brings the window back.
                    let _ = window.hide();
                } else {
                    quit(app);
                }
            }
        })
        .build(tauri::generate_context!())
        .expect("error while starting Steam Idler")
        .run(|app, event| {
            if let RunEvent::ExitRequested { api, code, .. } = event {
                // Sign out cleanly before the process ends.
                if code.is_none() && !app.state::<AppState>().quitting.load(Ordering::SeqCst) {
                    api.prevent_exit();
                    quit(app);
                }
            }
        });
}
