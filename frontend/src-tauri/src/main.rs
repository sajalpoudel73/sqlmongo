#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::sync::Arc;
use sqlmongo::AppState;

fn main() {
    tauri::Builder::default()
        .setup(|_app| {
            let state = Arc::new(AppState::new("mongodb://localhost:27017".to_string()));
            let listener = std::net::TcpListener::bind("127.0.0.1:18080")?;
            tauri::async_runtime::spawn(async move {
                if let Err(error) = sqlmongo::serve_listener(listener, state).await {
                    eprintln!("SQLMongo desktop API server failed: {error}");
                }
            });
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running SQLMongo desktop application");
}
