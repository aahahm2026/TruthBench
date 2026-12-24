pub mod types;
pub mod paths;
pub mod detect;
pub mod runner;
pub mod telemetry;
pub mod history;
pub mod verdict;
pub mod pipeline;
#[cfg(windows)]
pub mod winctl;
pub mod webtest;
pub mod report;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}