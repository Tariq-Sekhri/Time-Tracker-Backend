pub mod log;
pub mod device;
pub mod afk;
pub mod manual;
pub mod notes;
pub mod rules;
pub mod perf;


use sqlx::{SqlitePool};
use crate::db::device::{create_devices_table, ensure_devices_schema};
use crate::db::log::{create_log_table, ensure_logs_schema};

pub static  DATABASE_URL:&str ="sqlite://server.db";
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
