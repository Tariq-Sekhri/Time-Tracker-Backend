mod managed;
mod roles;
mod db;
mod apiv1;
mod admin;
mod log;

use axum::{Router};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use std::net::SocketAddr;
use std::str::FromStr;
use std::time::Duration;
use anyhow::{Context, Result};

use crate::admin::router as admin_router;
use crate::apiv1::v1_router;
use crate::db::{check_state, AppState, DATABASE_URL};

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::args().nth(1).as_deref() == Some("--managed") {
        return managed::run().await;
    }
    log::init()?;
    info!("Logger initialized (logs/info.log, logs/error.log)");

    info!("Connecting to database at {}", DATABASE_URL);
    let db_options = SqliteConnectOptions::from_str(DATABASE_URL)?
        .create_if_missing(true)
        .foreign_keys(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .busy_timeout(Duration::from_secs(15))
        .pragma("cache_size", "-16000");
    let db = SqlitePoolOptions::new()
        .max_connections(10)
        .connect_with(db_options)
        .await?;
    info!("Database connection pool ready (max_connections=10)");
    check_state(&db).await?;
    info!("Database schema verified");

    // Local administrator provisioning; integration credentials never receive
    // admin access and cannot self-approve or change their permissions.
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--provision-reader") {
        let path = args.get(2).context("usage: --provision-reader <credential-file>")?;
        let mut output = std::fs::OpenOptions::new().write(true).create_new(true).open(path)?;
        let token = db::device::generate_auth_token()?;
        let mut device = db::device::Device::new("Life Game (read-only)".into(), &token)?;
        device.is_active = true;
        device.read_only = true;
        let credentials = serde_json::json!({
            "base_url": "http://127.0.0.1:8765/v1",
            "uuid": device.uuid,
            "token": token
        });
        if let Err(error) = db::device::insert_device(&db, device).await {
            drop(output);
            let _ = std::fs::remove_file(path);
            return Err(error);
        }
        use std::io::Write;
        output.write_all(serde_json::to_string_pretty(&credentials)?.as_bytes())?;
        info!("Provisioned read-only integration; credentials saved to the supplied file");
        return Ok(());
    }

    let admin_password = std::env::var("TIME_TRACKER_ADMIN_PASSWORD")
        .context("TIME_TRACKER_ADMIN_PASSWORD must be set before starting the backend")?;
    if admin_password.trim().is_empty() {
        anyhow::bail!("TIME_TRACKER_ADMIN_PASSWORD cannot be empty");
    }

    let app_state = AppState { pool: db };
    let app = Router::new()
        .nest("/v1", v1_router(app_state.pool.clone()))
        .nest("/admin", admin_router(app_state, admin_password).await?);

    let addr = SocketAddr::from(([0, 0, 0, 0], 8765));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    info!("Listening on http://{}", addr);
    info!("Admin panel: http://localhost:8765/admin");

    axum::serve(listener, app).await?;
    Ok(())
}
