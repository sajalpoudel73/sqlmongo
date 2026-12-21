use std::sync::Arc;
use sqlmongo::{redact_uri, seed, serve, AppState};

fn usage() {
    println!(
        "sqlmongo - run SQL against MongoDB (web UI embedded)\n\n\
         USAGE: sqlmongo [--addr 127.0.0.1:8080] [--uri mongodb://...] [--db name] [--seed [--seed-db demo]]\n\n\
         Env: MONGODB_URI, PORT.  --seed loads demo collections (users, products, orders, order_items)."
    );
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let get = |flag: &str| args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1).cloned());
    if args.iter().any(|a| a == "-h" || a == "--help") {
        usage();
        return Ok(());
    }
    let port = std::env::var("PORT").ok();
    let addr = get("--addr")
        .or_else(|| port.map(|p| format!("127.0.0.1:{p}")))
        .unwrap_or_else(|| "127.0.0.1:8080".to_string());
    let uri_given = get("--uri").or_else(|| std::env::var("MONGODB_URI").ok());
    let uri = uri_given.clone().unwrap_or_else(|| "mongodb://localhost:27017".to_string());
    let state = Arc::new(AppState::new(uri.clone()));

    if args.iter().any(|a| a == "--seed") {
        let dbname = get("--seed-db").or_else(|| get("--db")).unwrap_or_else(|| "demo".into());
        let conn = state.connect(&uri, Some(&dbname)).await?;
        seed::seed(&conn.client, &dbname).await?;
        println!("Seeded demo data into database '{dbname}'.");
    } else if uri_given.is_some() {
        match state.connect(&uri, get("--db").as_deref()).await {
            Ok(c) => println!("Connected to {} (database '{}')", redact_uri(&uri), c.db_name),
            Err(e) => eprintln!("Warning: could not connect at startup: {e}"),
        }
    }

    println!("sqlmongo listening on http://{addr}");
    serve(&addr, state).await
}
