use axum::{Json, extract::State, http::StatusCode};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use crate::db::{AppState, device::Device};

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    #[default]
    Logger,
    Consumer,
}

impl Role {
    fn as_str(self) -> &'static str {
        match self {
            Self::Logger => "logger",
            Self::Consumer => "consumer",
        }
    }
}

#[derive(Clone, Debug, Serialize, sqlx::FromRow)]
pub struct ListedDevice {
    pub uuid: String,
    pub name: String,
    pub last_sync_id: i64,
    pub last_log_received_at: Option<i64>,
    pub is_active: bool,
    pub role: String,
}

pub async fn ensure_schema(pool: &SqlitePool) -> anyhow::Result<()> {
    let columns: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info('devices')")
        .fetch_all(pool)
        .await?;
    if !columns.iter().any(|name| name == "role") {
        sqlx::query(
            "ALTER TABLE devices ADD COLUMN role TEXT NOT NULL DEFAULT 'logger'
             CHECK (role IN ('logger', 'consumer', 'integration'))",
        )
        .execute(pool)
        .await?;
    }
    if columns.iter().any(|name| name == "read_only") {
        sqlx::query(
            "UPDATE devices SET role = 'integration' WHERE read_only = 1 AND role != 'integration'",
        )
        .execute(pool)
        .await?;
        sqlx::query(
            "CREATE TRIGGER IF NOT EXISTS reader_device_role AFTER INSERT ON devices
             WHEN NEW.read_only = 1 AND NEW.role != 'integration'
             BEGIN UPDATE devices SET role = 'integration' WHERE uuid = NEW.uuid; END",
        )
        .execute(pool)
        .await?;
    }
    sqlx::query("CREATE TABLE IF NOT EXISTS server_identity (id TEXT NOT NULL PRIMARY KEY)")
        .execute(pool)
        .await?;
    sqlx::query("INSERT INTO server_identity (id) SELECT ? WHERE NOT EXISTS (SELECT 1 FROM server_identity)")
        .bind(uuid::Uuid::new_v4().to_string())
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn insert_registered(
    pool: &SqlitePool,
    device: &Device,
    role: Role,
) -> anyhow::Result<()> {
    sqlx::query("INSERT INTO devices (uuid, hash_token, name, role) VALUES (?, ?, ?, ?)")
        .bind(&device.uuid)
        .bind(&device.hash_token)
        .bind(&device.name)
        .bind(role.as_str())
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn is_logger(pool: &SqlitePool, uuid: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT role = 'logger' AND NOT is_ai_assistant FROM devices WHERE uuid = ?")
        .bind(uuid)
        .fetch_one(pool)
        .await
}

pub async fn list(pool: &SqlitePool, active_only: bool) -> Result<Vec<ListedDevice>, sqlx::Error> {
    sqlx::query_as(
        "SELECT uuid, name, last_sync_id, last_log_received_at, is_active,
                CASE WHEN is_ai_assistant THEN 'integration' ELSE role END AS role
         FROM devices WHERE NOT ? OR is_active = 1 ORDER BY is_active, name, uuid",
    )
    .bind(active_only)
    .fetch_all(pool)
    .await
}

pub async fn info(State(state): State<AppState>) -> Result<Json<serde_json::Value>, StatusCode> {
    let id = crate::cache::server_id(&state.pool)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(serde_json::json!({
        "id": id,
        "version": env!("CARGO_PKG_VERSION"),
        "device_roles": true,
        "full_sync": true
    })))
}
