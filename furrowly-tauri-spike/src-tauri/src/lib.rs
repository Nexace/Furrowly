use serde::Serialize;

#[derive(Serialize)]
struct Hit {
    title: String,
    url: String,
    snippet: String,
    source: &'static str,
}

// shortcut: fake results so the spike measures the UI shell only; replace with the real core in Phase 4.
#[tauri::command]
fn search(query: &str) -> Vec<Hit> {
    (1..=10)
        .map(|i| Hit {
            title: format!("{query} — result {i}"),
            url: format!("https://example.com/{i}"),
            snippet: format!("Sample passage {i} mentioning {query}."),
            source: if i % 2 == 0 { "local index" } else { "live" },
        })
        .collect()
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .invoke_handler(tauri::generate_handler![search])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
