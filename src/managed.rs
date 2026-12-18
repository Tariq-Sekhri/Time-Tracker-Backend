use std::{net::Ipv4Addr, path::Path};

use anyhow::Context;
use axum::{
    Json, Router,
    extract::{Path as RoutePath, Query, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use tokio::{net::TcpListener, sync::watch};

use crate::{
    apiv1::v1_router,
    db::{AppState, check_state},
    roles,
};

#[derive(Deserialize)]
struct Config {
    token: String,
    address: Ipv4Addr,
    port: u16,
}

#[derive(Clone)]
struct Admin {
    server: AppState,
    token: String,
    stop: watch::Sender<bool>,
}

impl Admin {
    fn authorize(&self, headers: &HeaderMap) -> Result<(), StatusCode> {
        let supplied = headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .unwrap_or_default();
        if supplied.len() == self.token.len()
            && constant_time_eq::constant_time_eq(supplied.as_bytes(), self.token.as_bytes())
        {
            Ok(())
        } else {
            Err(StatusCode::UNAUTHORIZED)
        }
    }
}

#[derive(Serialize)]
struct Ready {
    admin_port: u16,
    version: &'static str,
}

pub async fn run() -> anyhow::Result<()> {
    crate::log::init()?;
    let config: Config = serde_json::from_slice(&std::fs::read("managed.json")?)?;
    anyhow::ensure!(
        config.token.len() >= 32 && config.port != 0,
        "Invalid managed server setup"
    );
    let api = TcpListener::bind((config.address, config.port))
        .await
        .context("Could not open the sync port on the selected network interface")?;
    let local_api = if config.address == Ipv4Addr::LOCALHOST || config.address.is_unspecified() {
        None
    } else {
        Some(
            TcpListener::bind((Ipv4Addr::LOCALHOST, config.port))
                .await
                .context("Could not open the local sync port")?,
        )
    };
    let admin = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let db = crate::db::open_pool().await?;
    check_state(&db).await?;
    crate::memory::reserve();

    let (stop, stopped) = watch::channel(false);
    let api_routes = Router::new().nest("/v1", v1_router(db.clone()));
    let admin_routes = Router::new()
        .route("/health", get(health))
        .route("/devices", get(devices))
        .route("/devices/{uuid}", post(set_active).delete(delete_device))
        .route("/devices/{uuid}/update", post(update_device))
        .route("/logs", get(list_logs))
        .route("/logs/{device_uuid}/{id}", post(update_log).delete(delete_log))
        .route("/perf", get(perf_report))
        .route("/backup", post(backup))
        .route("/stop", post(shutdown))
        .with_state(Admin {
            server: AppState { pool: db },
            token: config.token,
            stop,
        });

    let ready = serde_json::to_vec(&Ready {
        admin_port: admin.local_addr()?.port(),
        version: env!("CARGO_PKG_VERSION"),
    })?;
    std::fs::write("ready.tmp", ready)?;
    std::fs::rename("ready.tmp", "ready.json")?;
    let result = tokio::try_join!(
        serve(api, api_routes.clone(), stopped.clone()),
        serve(admin, admin_routes, stopped.clone()),
        async {
            if let Some(listener) = local_api {
                serve(listener, api_routes, stopped).await?;
            }
            Ok(())
        },
    );
    let _ = std::fs::remove_file("ready.json");
    result?;
    Ok(())
}

async fn serve(
    listener: TcpListener,
    routes: Router,
    mut stopped: watch::Receiver<bool>,
) -> std::io::Result<()> {
    axum::serve(listener, routes)
        .with_graceful_shutdown(async move {
            let _ = stopped.wait_for(|value| *value).await;
        })
        .await
}

async fn health(State(admin): State<Admin>, headers: HeaderMap) -> Result<StatusCode, StatusCode> {
    admin.authorize(&headers)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn devices(
    State(admin): State<Admin>,
    headers: HeaderMap,
) -> Result<Json<Vec<roles::ListedDevice>>, StatusCode> {
    admin.authorize(&headers)?;
    Ok(Json(
        roles::list(&admin.server.pool, false)
            .await
            .map_err(internal_error)?,
    ))
}

#[derive(Deserialize)]
struct Approval {
    active: bool,
}

async fn set_active(
    State(admin): State<Admin>,
    headers: HeaderMap,
    RoutePath(uuid): RoutePath<String>,
    Json(approval): Json<Approval>,
) -> Result<StatusCode, StatusCode> {
    admin.authorize(&headers)?;
    let updated = sqlx::query("UPDATE devices SET is_active = ? WHERE uuid = ?")
        .bind(approval.active)
        .bind(uuid)
        .execute(&admin.server.pool)
        .await
        .map_err(internal_error)?;
    crate::cache::invalidate();
    Ok(if updated.rows_affected() == 0 {
        StatusCode::NOT_FOUND
    } else {
        StatusCode::NO_CONTENT
    })
}

#[derive(Deserialize)]
struct DeviceUpdate {
    name: String,
    last_sync_id: i64,
}

async fn update_device(
    State(admin): State<Admin>,
    headers: HeaderMap,
    RoutePath(uuid): RoutePath<String>,
    Json(update): Json<DeviceUpdate>,
) -> Result<StatusCode, StatusCode> {
    admin.authorize(&headers)?;
    let name = update.name.trim();
    if name.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let updated = sqlx::query("UPDATE devices SET name = ?, last_sync_id = ? WHERE uuid = ?")
        .bind(name)
        .bind(update.last_sync_id)
        .bind(uuid)
        .execute(&admin.server.pool)
        .await
        .map_err(internal_error)?;
    crate::cache::invalidate();
    Ok(if updated.rows_affected() == 0 {
        StatusCode::NOT_FOUND
    } else {
        StatusCode::NO_CONTENT
    })
}

async fn delete_device(
    State(admin): State<Admin>,
    headers: HeaderMap,
    RoutePath(uuid): RoutePath<String>,
) -> Result<StatusCode, StatusCode> {
    admin.authorize(&headers)?;
    let mut tx = admin
        .server
        .pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(internal_error)?;
    sqlx::query("DELETE FROM logs WHERE device_uuid = ?")
        .bind(&uuid)
        .execute(&mut *tx)
        .await
        .map_err(internal_error)?;
    let deleted = sqlx::query("DELETE FROM devices WHERE uuid = ?")
        .bind(&uuid)
        .execute(&mut *tx)
        .await
        .map_err(internal_error)?;
    if deleted.rows_affected() == 0 {
        return Err(StatusCode::NOT_FOUND);
    }
    tx.commit().await.map_err(internal_error)?;
    crate::cache::invalidate();
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct LogsQuery {
    device_uuid: Option<String>,
    limit: Option<i64>,
}

async fn list_logs(
    State(admin): State<Admin>,
    headers: HeaderMap,
    Query(query): Query<LogsQuery>,
) -> Result<Json<Vec<crate::db::log::Log>>, StatusCode> {
    admin.authorize(&headers)?;
    let limit = query.limit.unwrap_or(200).clamp(1, 2000);
    let logs: Vec<crate::db::log::Log> =
        if let Some(device_uuid) = query.device_uuid.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            sqlx::query_as(
                "SELECT id, device_uuid, app, timestamp, duration FROM logs \
                 WHERE device_uuid = ? ORDER BY timestamp DESC LIMIT ?",
            )
            .bind(device_uuid)
            .bind(limit)
            .fetch_all(&admin.server.pool)
            .await
            .map_err(internal_error)?
        } else {
            sqlx::query_as(
                "SELECT id, device_uuid, app, timestamp, duration FROM logs \
                 ORDER BY timestamp DESC LIMIT ?",
            )
            .bind(limit)
            .fetch_all(&admin.server.pool)
            .await
            .map_err(internal_error)?
        };
    Ok(Json(logs))
}

#[derive(Deserialize)]
struct LogUpdate {
    app: String,
    timestamp: i64,
    duration: i64,
}

async fn update_log(
    State(admin): State<Admin>,
    headers: HeaderMap,
    RoutePath((device_uuid, id)): RoutePath<(String, i64)>,
    Json(update): Json<LogUpdate>,
) -> Result<StatusCode, StatusCode> {
    admin.authorize(&headers)?;
    let app = update.app.trim();
    if app.is_empty() || update.duration < 0 {
        return Err(StatusCode::BAD_REQUEST);
    }
    let updated = sqlx::query(
        "UPDATE logs SET app = ?, timestamp = ?, duration = ? WHERE device_uuid = ? AND id = ?",
    )
    .bind(app)
    .bind(update.timestamp)
    .bind(update.duration)
    .bind(&device_uuid)
    .bind(id)
    .execute(&admin.server.pool)
    .await
    .map_err(internal_error)?;
    Ok(if updated.rows_affected() == 0 {
        StatusCode::NOT_FOUND
    } else {
        StatusCode::NO_CONTENT
    })
}

async fn delete_log(
    State(admin): State<Admin>,
    headers: HeaderMap,
    RoutePath((device_uuid, id)): RoutePath<(String, i64)>,
) -> Result<StatusCode, StatusCode> {
    admin.authorize(&headers)?;
    let deleted = sqlx::query("DELETE FROM logs WHERE device_uuid = ? AND id = ?")
        .bind(&device_uuid)
        .bind(id)
        .execute(&admin.server.pool)
        .await
        .map_err(internal_error)?;
    Ok(if deleted.rows_affected() == 0 {
        StatusCode::NOT_FOUND
    } else {
        StatusCode::NO_CONTENT
    })
}

#[derive(Deserialize)]
struct PerfQuery {
    hours: Option<i64>,
    name: Option<String>,
    device_uuid: Option<String>,
    limit: Option<i64>,
}

async fn perf_report(
    State(admin): State<Admin>,
    headers: HeaderMap,
    Query(query): Query<PerfQuery>,
) -> Result<Json<crate::db::perf::Report>, StatusCode> {
    admin.authorize(&headers)?;
    let hours = query.hours.unwrap_or(24).clamp(1, 24 * 365);
    let since_ms = Utc::now().timestamp_millis() - hours * 3_600_000;
    let limit = query.limit.unwrap_or(50).clamp(1, 500);
    let filter = crate::db::perf::Filter {
        since_ms: Some(since_ms),
        until_ms: None,
        device_uuid: query.device_uuid.filter(|d| !d.trim().is_empty()),
        name: query.name.filter(|n| !n.trim().is_empty()),
        limit: Some(limit),
    };
    let report = crate::db::perf::report(&admin.server.pool, &filter)
        .await
        .map_err(internal_error)?;
    Ok(Json(report))
}

async fn backup(
    State(admin): State<Admin>,
    headers: HeaderMap,
) -> Result<Json<String>, StatusCode> {
    admin.authorize(&headers)?;
    std::fs::create_dir_all("backups").map_err(internal_error)?;
    let name = format!("time-tracker-{}.db", uuid::Uuid::new_v4());
    let path = Path::new("backups").join(&name);
    if let Err(error) = sqlx::query("VACUUM INTO ?")
        .bind(path.to_string_lossy().as_ref())
        .execute(&admin.server.pool)
        .await
    {
        let _ = std::fs::remove_file(path);
        return Err(internal_error(error));
    }
    Ok(Json(name))
}

async fn shutdown(
    State(admin): State<Admin>,
    headers: HeaderMap,
) -> Result<StatusCode, StatusCode> {
    admin.authorize(&headers)?;
    let _ = admin.stop.send(true);
    Ok(StatusCode::NO_CONTENT)
}

fn internal_error(error: impl std::fmt::Display) -> StatusCode {
    crate::error!("Managed server error: {error}");
    StatusCode::INTERNAL_SERVER_ERROR
}
