mod ipc;

use std::sync::Arc;

use ipc::{CoreClient, CoreStatus, default_data_dir, find_core_executable};
use serde_json::Value;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{Manager, State, WindowEvent};
use tauri_plugin_notification::NotificationExt;

const ALLOWED_METHODS: &[&str] = &[
    "search",
    "page.get",
    "index.add",
    "index.status",
    "index.domains",
    "index.pages",
    "index.forget",
    "index.clear",
    "index.excluded_domains",
    "dataset.list",
    "feedback.set",
    "feedback.reset",
    "history.list",
    "history.clear",
    "settings.get",
    "settings.update",
    "http.token",
    "http.rotate_token",
    "resources.get",
    "pins.list",
    "pins.add",
    "pins.remove",
    "crawl.queue",
    "tools.call",
    "providers.test",
    "models.status",
    "models.install",
];

const ALLOWED_MCP_CLIENTS: &[&str] = &["claude", "cursor", "opencode", "codex", "generic"];

fn is_method_allowed(method: &str) -> bool {
    ALLOWED_METHODS.contains(&method)
}

#[tauri::command]
async fn core_status(client: State<'_, Arc<CoreClient>>) -> Result<CoreStatus, String> {
    Ok(client.status().await)
}

#[tauri::command]
async fn rpc_call(
    client: State<'_, Arc<CoreClient>>,
    method: String,
    params: Value,
) -> Result<Value, String> {
    if !is_method_allowed(&method) {
        return Err(format!("method not allowed: {method}"));
    }
    client.call(&method, params).await
}

#[tauri::command]
async fn mcp_config(client: State<'_, Arc<CoreClient>>, target: String) -> Result<String, String> {
    if !ALLOWED_MCP_CLIENTS.contains(&target.as_str()) {
        return Err(format!("unsupported MCP client: {target}"));
    }
    let mut cmd = tokio::process::Command::new(client.executable());
    cmd.args(["mcp", "config", "--client", &target, "--dry-run"])
        .stdin(std::process::Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let output = cmd
        .output()
        .await
        .map_err(|e| format!("could not run mcp config: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(stderr.trim().to_string());
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

#[tauri::command]
fn notify_monitor(app: tauri::AppHandle, title: String, body: String) -> Result<(), String> {
    let clean = |s: &str, max: usize| -> String {
        s.chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .take(max)
            .collect()
    };
    app.notification()
        .builder()
        .title(clean(&title, 120))
        .body(clean(&body, 300))
        .show()
        .map_err(|e| e.to_string())
}

fn show_main_window(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let client = Arc::new(CoreClient::new(default_data_dir(), find_core_executable()));
    let shutdown_client = client.clone();

    tauri::Builder::default()
        .manage(client)
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_notification::init())
        .invoke_handler(tauri::generate_handler![
            core_status,
            rpc_call,
            mcp_config,
            notify_monitor
        ])
        .setup(move |app| {
            let show = MenuItem::with_id(app, "show", "Show Furrowly", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show, &quit])?;
            let quit_client = shutdown_client.clone();

            let mut tray = TrayIconBuilder::new()
                .menu(&menu)
                .tooltip("Furrowly")
                .on_menu_event(move |app, event| match event.id.as_ref() {
                    "show" => show_main_window(app),
                    "quit" => {
                        let qc = quit_client.clone();
                        let handle = app.clone();
                        tauri::async_runtime::spawn(async move {
                            qc.shutdown().await;
                            handle.exit(0);
                        });
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        show_main_window(tray.app_handle());
                    }
                });

            if let Some(icon) = app.default_window_icon() {
                tray = tray.icon(icon.clone());
            }
            let _ = tray.build(app);
            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running Furrowly");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn method_allowlist_blocks_unknown_methods() {
        assert!(is_method_allowed("search"));
        assert!(is_method_allowed("providers.test"));
        assert!(is_method_allowed("dataset.list"));
        assert!(!is_method_allowed("hello"));
        assert!(!is_method_allowed("shell.exec"));
    }
}
