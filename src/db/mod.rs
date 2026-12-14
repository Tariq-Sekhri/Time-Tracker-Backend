pub mod log;
pub mod device;
pub mod afk;
pub mod manual;
pub mod notes;
pub mod rules;
pub mod perf;


use std::str::FromStr;
use std::time::Duration;

use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use crate::db::device::{create_devices_table, ensure_devices_schema};
use crate::db::log::{create_log_table, ensure_logs_schema};

pub static  DATABASE_URL:&str ="sqlite://server.db";

/// Opens the server database. The waits are long because the disk is shared
/// with heavy workloads and can stall for two minutes; a write that waits
/// succeeds, while one that gives up after 15-30 seconds fails the client.
pub async fn open_pool() -> Result<SqlitePool, sqlx::Error> {
    let options = SqliteConnectOptions::from_str(DATABASE_URL)?
        .create_if_missing(true)
        .foreign_keys(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .busy_timeout(Duration::from_secs(120))
        .pragma("cache_size", "-16000");
    SqlitePoolOptions::new()
        .max_connections(10)
        .acquire_timeout(Duration::from_secs(150))
        .connect_with(options)
        .await
}
#[derive(Clone)]
pub struct AppState {
    pub pool: SqlitePool,
}


pub async fn check_state(pool: &SqlitePool)-> anyhow::Result<()> {
    create_devices_table(pool).await?;
    ensure_devices_schema(pool).await?;
    crate::roles::ensure_schema(pool).await?;
    create_log_table(pool).await?;
    ensure_logs_schema(pool).await?;
    afk::ensure_schema(pool).await?;
    manual::ensure_schema(pool).await?;
    notes::ensure_schema(pool).await?;
    rules::ensure_schema(pool).await?;
    perf::ensure_schema(pool).await?;
    Ok(())
}
