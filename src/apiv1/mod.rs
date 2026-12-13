use axum::extract::{DefaultBodyLimit, Path, Query, State};
mod afk;
mod manual;
mod notes;
mod perf;
mod reader;
mod rules;
mod totals;
use axum::http::{header, HeaderMap, StatusCode};
use axum::{Json, Router};
use axum::routing::{get, post};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use tower_http::cors::{Any, CorsLayer};
use crate::db::{AppState, device::Device, log::Log};
use crate::db::device::{generate_auth_token, get_device_by_raw_token, mark_log_received, update_last_sync_id, PubDevice};
use crate::{error, info};
use anyhow::Result;
use sqlx::Error as SqlxError;

pub async fn check() -> &'static str {
    "Time Tracker Backend v1"
}
#[derive(Deserialize)]
 struct RegisterPayload {
    name: String,
    #[serde(default)]
    role: crate::roles::Role,
}

#[derive(Serialize)]
struct RegisterReturn{
    uuid:String,
    token:String,
    is_active: bool,
    role: crate::roles::Role,
}

async fn register(State(state):State<AppState>,Json(pay_load):Json<RegisterPayload>)->Result<(StatusCode,Json<RegisterReturn>), (StatusCode, String)>{
    info!("Register request for device name={}", pay_load.name);
    let token = generate_auth_token().map_err(internal_error)?;
    let new_device = Device::new(pay_load.name, &token).map_err(internal_error)?;
    crate::roles::insert_registered(&state.pool, &new_device, pay_load.role).await.map_err(internal_error)?;
    info!("Registered device uuid={} name={}", new_device.uuid, new_device.name);
    Ok((StatusCode::OK, Json(RegisterReturn{
        uuid: new_device.uuid,
        token,
        is_active: new_device.is_active,
        role: pay_load.role,
        }))
    )

}

#[derive(Deserialize)]
 struct LogPayload {
     token: String,
     logs:Vec<Log>,
}


async fn upload_all_logs(State(state): State<AppState>, Json(payload): Json<LogPayload>) -> Result<StatusCode, (StatusCode, String)> {
    let device = authenticate_writable(&state.pool, payload.token).await?;
    require_logger(&state.pool, &device).await?;
    let device_uuid = device.uuid;
    let logs = payload.logs;
    if logs.is_empty() {
        return Err(bad_request("no logs provided"));
    }

    let logs_len = logs.len();
    let highest_log_id = logs.iter().map(|log| log.id).max().unwrap();

    let mut tx = state.pool.begin_with("BEGIN IMMEDIATE").await.map_err(internal_error)?;

    for log in logs {
        sqlx::query(
            "INSERT INTO logs
         (id, device_uuid, app, timestamp, duration)
         VALUES (?, ?, ?, ?, ?)
         ON CONFLICT(device_uuid, id) DO UPDATE SET
             app = excluded.app,
             timestamp = excluded.timestamp,
             duration = excluded.duration",
        )
            .bind(log.id)
            .bind(&device_uuid)
            .bind(log.app)
            .bind(log.timestamp)
            .bind(log.duration)
            .execute(&mut *tx)
            .await
            .map_err(internal_error)?;
    }

    update_last_sync_id(&mut *tx, &device_uuid, highest_log_id)
        .await
        .map_err(internal_error)?;
    mark_log_received(&mut *tx, &device_uuid)
        .await
        .map_err(internal_error)?;

    tx.commit().await.map_err(internal_error)?;

    info!(
        "upload_all_logs device={} inserted={} highest_log_id={}",
        device_uuid,
        logs_len,
        highest_log_id
    );
    Ok(StatusCode::OK)
}


#[derive(Debug, Serialize, Deserialize)]
struct SyncPayload{
    token:String,
    logs:Vec<Log>,
    deleted_log_ids:Vec<i64>,
}
async fn sync(
    State(state): State<AppState>,
    Json(payload): Json<SyncPayload>,
) -> Result<StatusCode, (StatusCode, String)> {
    let device = authenticate_writable(&state.pool, payload.token).await?;

    require_logger(&state.pool, &device).await?;
    let device_uuid = device.uuid;
    info!(
        "sync device={} incoming_logs={} deleted_ids={}",
        device_uuid,
        payload.logs.len(),
        payload.deleted_log_ids.len()
    );
    if payload.logs.is_empty() && payload.deleted_log_ids.is_empty() {
        info!("sync complete device={} (no log updates)", device_uuid);
        return Ok(StatusCode::OK);
    }

    let highest_log_id = payload.logs.iter().map(|log| log.id).max();

    let mut tx = state.pool.begin_with("BEGIN IMMEDIATE").await.map_err(internal_error)?;

    for log in payload.logs {
        sqlx::query(
            "INSERT INTO logs
             (id, device_uuid, app, timestamp, duration)
             VALUES (?, ?, ?, ?, ?)
             ON CONFLICT(device_uuid, id) DO UPDATE SET
                 app = excluded.app,
                 timestamp = excluded.timestamp,
                 duration = excluded.duration",
        )
            .bind(log.id)
            .bind(&device_uuid)
            .bind(log.app)
            .bind(log.timestamp)
            .bind(log.duration)
            .execute(&mut *tx)
            .await
            .map_err(internal_error)?;
    }

    for id in payload.deleted_log_ids {
        sqlx::query(
            "DELETE FROM logs
             WHERE id = ? AND device_uuid = ?",
        )
            .bind(id)
            .bind(&device_uuid)
            .execute(&mut *tx)
            .await
            .map_err(internal_error)?;
    }

    if let Some(highest_log_id) = highest_log_id {
        update_last_sync_id(&mut *tx, &device_uuid, highest_log_id)
            .await
            .map_err(internal_error)?;
        mark_log_received(&mut *tx, &device_uuid)
            .await
            .map_err(internal_error)?;
    }

    tx.commit().await.map_err(internal_error)?;

    if let Some(highest_log_id) = highest_log_id {
        info!("sync complete device={} last_sync_id={}", device_uuid, highest_log_id);
    } else {
        info!("sync complete device={} (no log updates)", device_uuid);
    }

    Ok(StatusCode::OK)
}



async fn require_logger(pool: &SqlitePool, device: &Device) -> Result<(), (StatusCode, String)> {
    if !crate::roles::is_logger(pool, &device.uuid).await.map_err(internal_error)? {
        return Err((StatusCode::FORBIDDEN, "Only logger devices can upload activity".into()));
    }
    Ok(())
}

async fn get_devices(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<(StatusCode, Json<Vec<crate::roles::ListedDevice>>), (StatusCode, String)> {
    authenticate_active_bearer(&state.pool, &headers).await?;
    let devices = crate::roles::list(&state.pool, true).await.map_err(internal_error)?;
    info!("get_devices returned {} device(s)", devices.len());
    Ok((StatusCode::OK, Json(devices)))
}
#[derive(Deserialize)]
struct DeviceLogsQuery {
    after: Option<i64>,
}

async fn get_device_logs(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(device_uuid): Path<String>,
    Query(query): Query<DeviceLogsQuery>,
) -> Result<(StatusCode, Json<Vec<Log>>), (StatusCode, String)> {
    authenticate_active_bearer(&state.pool, &headers).await?;
    let exists: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM devices WHERE uuid = ? AND is_active = 1 AND role = 'logger' AND NOT is_ai_assistant LIMIT 1",
    )
        .bind(&device_uuid)
        .fetch_optional(&state.pool)
        .await
        .map_err(internal_error)?;

    if exists.is_none() {
        error!("get_device_logs device={} not found", device_uuid);
        return Err((StatusCode::NOT_FOUND, "device not found".to_string()));
    }

    let logs: Vec<Log> = if let Some(after) = query.after {
        sqlx::query_as::<_, Log>(
            "SELECT * FROM logs WHERE device_uuid = ? AND id > ? ORDER BY id ASC",
        )
        .bind(&device_uuid)
        .bind(after)
        .fetch_all(&state.pool)
        .await
        .map_err(internal_error)?
    } else {
        sqlx::query_as::<_, Log>("SELECT * FROM logs WHERE device_uuid = ?")
            .bind(&device_uuid)
            .fetch_all(&state.pool)
            .await
            .map_err(internal_error)?
    };

    info!("get_device_logs device={} returned {} log(s)", device_uuid, logs.len());
    Ok((StatusCode::OK, Json(logs)))
}


async fn get_devices_logs(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(devices):Json<Vec<PubDevice>>
) -> Result<(StatusCode, Json<Vec<Log>>), (StatusCode, String)> {
    authenticate_active_bearer(&state.pool, &headers).await?;
    let mut logs:Vec<Log> = vec![];
    for device in &devices{


        logs.extend(sqlx::query_as::<_, Log>(
        "SELECT logs.* FROM logs
         JOIN devices ON devices.uuid = logs.device_uuid
         WHERE logs.device_uuid = ? AND logs.id > ? AND devices.is_active = 1 AND devices.role = 'logger' AND NOT devices.is_ai_assistant")
        .bind(&device.uuid)
        .bind(&device.last_sync_id)
        .fetch_all(&state.pool)
        .await
        .map_err(internal_error)?);
    }

    info!("get_device_logs devices={:?} returned {} log(s)",devices.into_iter().map(|device| device.name), logs.len());
    Ok((StatusCode::OK, Json(logs)))
}


/// A raw, filtered activity block. `start` and `end` use Unix seconds and the
/// end boundary is exclusive, so adjacent date-range requests do not duplicate
/// blocks.
#[derive(Deserialize)]
struct AiTimeBlocksQuery {
    start: i64,
    end: i64,
    device_uuid: Option<String>,
    app_contains: Option<String>,
}

#[derive(Serialize, sqlx::FromRow)]
struct AiTimeBlock {
    device_uuid: String,
    device_name: String,
    app: String,
    started_at: i64,
    duration_seconds: i64,
}

/// Private export for the local Codex assistant. It requires a separately
/// marked AI device token; ordinary approved devices are refused.
async fn get_ai_time_blocks(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<AiTimeBlocksQuery>,
) -> Result<Json<Vec<AiTimeBlock>>, (StatusCode, String)> {
    authenticate_ai_assistant_bearer(&state.pool, &headers).await?;
    if query.end <= query.start {
        return Err(bad_request("end must be greater than start"));
    }
    const MAX_BLOCKS: i64 = 100_000;
    let device_uuid = query.device_uuid.unwrap_or_default();
    let app_contains = query.app_contains.unwrap_or_default();
    let blocks = sqlx::query_as::<_, AiTimeBlock>(
        "SELECT logs.device_uuid,
                devices.name AS device_name,
                logs.app,
                logs.timestamp AS started_at,
                logs.duration AS duration_seconds
         FROM logs
         JOIN devices ON devices.uuid = logs.device_uuid
         WHERE devices.is_active = 1
           AND logs.timestamp >= ?
           AND logs.timestamp < ?
           AND (? = '' OR logs.device_uuid = ?)
           AND (? = '' OR instr(lower(logs.app), lower(?)) > 0)
         ORDER BY logs.timestamp ASC, logs.device_uuid ASC, logs.id ASC
         LIMIT ?",
    )
    .bind(query.start)
    .bind(query.end)
    .bind(&device_uuid)
    .bind(&device_uuid)
    .bind(&app_contains)
    .bind(&app_contains)
    .bind(MAX_BLOCKS)
    .fetch_all(&state.pool)
    .await
    .map_err(internal_error)?;

    info!("ai_time_blocks start={} end={} returned={}", query.start, query.end, blocks.len());
    Ok(Json(blocks))
}

pub fn v1_router(db:SqlitePool)->Router{
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any);
    Router::new()
        .route("/check", get(check))
        .route("/info", get(crate::roles::info))
        .route("/register", post(register))
        .route("/status", post(device_status))
        .route("/upload_all_logs", post(upload_all_logs))
        .route("/sync", post(sync))
        .route("/afk", post(afk::upload))
        .route("/afk/{device_uuid}", get(afk::download))
        .route("/manual/timer", get(manual::get_timer).put(manual::put_timer).delete(manual::cancel_timer))
        .route("/manual/entries", get(manual::entries).post(manual::finish))
        .route("/manual/projects", get(manual::get_projects).put(manual::put_projects))
        .route("/ws", get(manual::websocket))
        .route("/devices", get(get_devices))
        .route("/devices/", get(get_devices_logs).post(get_devices_logs))
        .route("/devices/{device_uuid}", get(get_device_logs))
        .route("/ai/time-blocks", get(get_ai_time_blocks))
        .route("/reader/time-blocks", get(reader::time_blocks))
        .route("/reader/category-totals", get(totals::category_totals))
        .route("/rules", get(rules::download).post(rules::upload))
        .layer(cors)
        .route("/notes", get(notes::download).post(notes::upload))
        .route("/perf", get(perf::report).post(perf::upload))
        .layer(DefaultBodyLimit::max(100 * 1024 * 1024))
        .with_state(AppState { pool: db })

}

fn internal_error<E: std::fmt::Display>(err: E) -> (StatusCode, String) {
    error!("internal server error: {}", err);
    (StatusCode::INTERNAL_SERVER_ERROR, err.to_string())
}

fn bad_request(message: &str) -> (StatusCode, String) {
    error!("bad request: {}", message);
    (StatusCode::BAD_REQUEST, message.to_string())
}

async fn authenticate(pool: &SqlitePool, token: String) -> Result<Device, (StatusCode, String)> {
    get_device_by_raw_token(pool, token)
        .await
        .map_err(|err| {
            if matches!(err, SqlxError::RowNotFound) {
                error!("invalid auth token");
                (StatusCode::UNAUTHORIZED, "invalid token".to_string())
            } else {
                internal_error(err)
            }
        })
}

async fn authenticate_active(pool: &SqlitePool, token: String) -> Result<Device, (StatusCode, String)> {
    let device = authenticate(pool, token).await?;
    if !device.is_active {
        error!("inactive device attempted a protected sync action uuid={}", device.uuid);
        return Err((
            StatusCode::FORBIDDEN,
            "device is waiting for admin approval".to_string(),
        ));
    }
    Ok(device)
}

async fn authenticate_active_bearer(
    pool: &SqlitePool,
    headers: &HeaderMap,
) -> Result<Device, (StatusCode, String)> {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .filter(|token| !token.is_empty())
        .ok_or_else(|| (StatusCode::UNAUTHORIZED, "missing bearer token".to_string()))?;
    let device = authenticate_active(pool, token.to_string()).await?;
    if device.read_only
        && headers.get("x-device-uuid").and_then(|v| v.to_str().ok()) != Some(device.uuid.as_str())
    {
        return Err((StatusCode::FORBIDDEN, "reader UUID does not match token".into()));
    }
    Ok(device)
}

fn require_writable(device: Device) -> Result<Device, (StatusCode, String)> {
    if device.read_only {
        return Err((StatusCode::FORBIDDEN, "read-only device cannot upload or modify data".into()));
    }
    Ok(device)
}

async fn authenticate_writable(pool: &SqlitePool, token: String) -> Result<Device, (StatusCode, String)> {
    require_writable(authenticate_active(pool, token).await?)
}

async fn authenticate_writable_bearer(pool: &SqlitePool, headers: &HeaderMap) -> Result<Device, (StatusCode, String)> {
    require_writable(authenticate_active_bearer(pool, headers).await?)
}

async fn authenticate_ai_assistant_bearer(
    pool: &SqlitePool,
    headers: &HeaderMap,
) -> Result<Device, (StatusCode, String)> {
    let device = authenticate_active_bearer(pool, headers).await?;
    if !device.is_ai_assistant {
        error!("non-AI device attempted local AI export uuid={}", device.uuid);
        return Err((StatusCode::FORBIDDEN, "AI assistant token required".to_string()));
    }
    Ok(device)
}

#[derive(Deserialize)]
struct StatusPayload {
    token: String,
}

#[derive(Serialize)]
struct StatusReturn {
    uuid: String,
    name: String,
    is_active: bool,
}

async fn device_status(
    State(state): State<AppState>,
    Json(payload): Json<StatusPayload>,
) -> Result<Json<StatusReturn>, (StatusCode, String)> {
    let device = authenticate(&state.pool, payload.token).await?;
    Ok(Json(StatusReturn {
        uuid: device.uuid,
        name: device.name,
        is_active: device.is_active,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::device::insert_device;
    use crate::db::{check_state, device::Device};
    use sqlx::sqlite::SqlitePoolOptions;

    async fn test_state() -> (AppState, String, String) {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        check_state(&pool).await.unwrap();

        let token = "test-token".to_string();
        let device = Device::new("desktop".to_string(), &token).unwrap();
        let uuid = device.uuid.clone();
        insert_device(&pool, device).await.unwrap();
        sqlx::query("UPDATE devices SET is_active = 1 WHERE uuid = ?")
            .bind(&uuid)
            .execute(&pool)
            .await
            .unwrap();
        (AppState { pool }, token, uuid)
    }

    async fn insert_test_log(state: &AppState, uuid: &str, id: i64) {
        sqlx::query(
            "INSERT INTO logs (id, device_uuid, app, timestamp, duration)
             VALUES (?, ?, 'Editor', 100, 15)",
        )
        .bind(id)
        .bind(&uuid)
        .execute(&state.pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn deletion_only_sync_is_accepted_and_idempotent() {
        let (state, token, uuid) = test_state().await;
        insert_test_log(&state, &uuid, 7).await;

        for _ in 0..2 {
            let result = sync(
                State(state.clone()),
                Json(SyncPayload {
                    token: token.clone(),
                    logs: vec![],
                    deleted_log_ids: vec![7],
                }),
            )
            .await;
            assert_eq!(result.unwrap(), StatusCode::OK);
        }

        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM logs WHERE device_uuid = ? AND id = 7")
                .bind(uuid)
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn sync_updates_an_existing_log_after_its_duration_changes() {
        let (state, token, uuid) = test_state().await;
        insert_test_log(&state, &uuid, 7).await;

        let result = sync(
            State(state.clone()),
            Json(SyncPayload {
                token,
                logs: vec![Log {
                    id: 7,
                    device_uuid: uuid.clone(),
                    app: "Editor".to_string(),
                    timestamp: 100,
                    duration: 45,
                }],
                deleted_log_ids: vec![],
            }),
        )
        .await;

        assert_eq!(result.unwrap(), StatusCode::OK);
        let duration: i64 = sqlx::query_scalar(
            "SELECT duration FROM logs WHERE device_uuid = ? AND id = 7",
        )
        .bind(&uuid)
        .fetch_one(&state.pool)
        .await
        .unwrap();
        assert_eq!(duration, 45);

        let last_log_received_at: Option<i64> = sqlx::query_scalar(
            "SELECT last_log_received_at FROM devices WHERE uuid = ?",
        )
        .bind(uuid)
        .fetch_one(&state.pool)
        .await
        .unwrap();
        assert!(last_log_received_at.is_some());
    }

    #[tokio::test]
    async fn invalid_token_cannot_insert_or_delete_logs() {
        let (state, _token, uuid) = test_state().await;
        insert_test_log(&state, &uuid, 7).await;

        let result = sync(
            State(state.clone()),
            Json(SyncPayload {
                token: "invalid".to_string(),
                logs: vec![Log {
                    id: 8,
                    device_uuid: uuid.clone(),
                    app: "Browser".to_string(),
                    timestamp: 200,
                    duration: 20,
                }],
                deleted_log_ids: vec![7],
            }),
        )
        .await;

        assert_eq!(result.unwrap_err().0, StatusCode::UNAUTHORIZED);
        let ids: Vec<i64> =
            sqlx::query_scalar("SELECT id FROM logs WHERE device_uuid = ? ORDER BY id")
                .bind(uuid)
                .fetch_all(&state.pool)
                .await
                .unwrap();
        assert_eq!(ids, vec![7]);
    }

    #[tokio::test]
    async fn deleted_device_token_is_rejected() {
        let (state, token, uuid) = test_state().await;
        sqlx::query("DELETE FROM devices WHERE uuid = ?")
            .bind(uuid)
            .execute(&state.pool)
            .await
            .unwrap();

        let result = sync(
            State(state),
            Json(SyncPayload {
                token,
                logs: vec![],
                deleted_log_ids: vec![],
            }),
        )
        .await;
        assert_eq!(result.unwrap_err().0, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn pending_device_can_check_status_but_cannot_sync() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        check_state(&pool).await.unwrap();
        let token = "pending-token".to_string();
        let device = Device::new("pending-desktop".to_string(), &token).unwrap();
        insert_device(&pool, device).await.unwrap();
        let state = AppState { pool };

        let Json(status) = device_status(
            State(state.clone()),
            Json(StatusPayload {
                token: token.clone(),
            }),
        )
        .await
        .unwrap();
        assert!(!status.is_active);

        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        let view_result = get_devices(State(state.clone()), headers).await;
        assert_eq!(view_result.unwrap_err().0, StatusCode::FORBIDDEN);

        let result = sync(
            State(state),
            Json(SyncPayload {
                token,
                logs: vec![],
                deleted_log_ids: vec![],
            }),
        )
        .await;
        assert_eq!(result.unwrap_err().0, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn post_devices_logs_and_after_query_return_incremental_active_logs() {
        use axum::{body::{Body, to_bytes}, http::Request};
        use tower::ServiceExt;

        let (state, token, active_uuid) = test_state().await;
        for id in [1, 2, 3] {
            insert_test_log(&state, &active_uuid, id).await;
        }
        let inactive = Device::new("inactive".to_string(), &"inactive-token".to_string()).unwrap();
        let inactive_uuid = inactive.uuid.clone();
        insert_device(&state.pool, inactive).await.unwrap();
        insert_test_log(&state, &inactive_uuid, 1).await;

        let requester = Device::new("phone".to_string(), &"phone-token".to_string()).unwrap();
        let requester_uuid = requester.uuid.clone();
        insert_device(&state.pool, requester).await.unwrap();
        sqlx::query("UPDATE devices SET is_active = 1 WHERE uuid = ?")
            .bind(&requester_uuid)
            .execute(&state.pool)
            .await
            .unwrap();

        let app = v1_router(state.pool.clone());

        let req_body = serde_json::json!([
            {
                "uuid": active_uuid,
                "name": "desktop",
                "last_sync_id": 1,
                "last_log_received_at": null,
                "is_active": true
            },
            {
                "uuid": inactive_uuid,
                "name": "inactive",
                "last_sync_id": 0,
                "last_log_received_at": null,
                "is_active": true
            }
        ]);
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/devices/")
                    .header("Authorization", "Bearer phone-token")
                    .header("content-type", "application/json")
                    .body(Body::from(req_body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let logs: Vec<Log> =
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(logs.iter().map(|l| l.id).collect::<Vec<_>>(), vec![2, 3]);
        assert!(logs.iter().all(|l| l.device_uuid == active_uuid));

        let after_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/devices/{active_uuid}?after=2"))
                    .header("Authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(after_response.status(), StatusCode::OK);
        let after_logs: Vec<Log> = serde_json::from_slice(
            &to_bytes(after_response.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(after_logs.iter().map(|l| l.id).collect::<Vec<_>>(), vec![3]);

        let all_response = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/devices/{active_uuid}"))
                    .header("Authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(all_response.status(), StatusCode::OK);
        let all_logs: Vec<Log> = serde_json::from_slice(
            &to_bytes(all_response.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(all_logs.len(), 3);
    }
}
