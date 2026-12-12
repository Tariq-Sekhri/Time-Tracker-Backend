use std::{net::Ipv4Addr, path::Path};

use anyhow::Context;
use axum::{
    Json, Router,
    extract::{Path as RoutePath, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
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
    let local_api = if config.address == Ipv4Addr::LOCALHOST {
        None
    } else {
        Some(
            TcpListener::bind((Ipv4Addr::LOCALHOST, config.port))
                .await
                .context("Could not open the local sync port")?,
        )
    };
    let admin = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let db = SqlitePoolOptions::new()
        .max_connections(10)
        .connect_with(
            SqliteConnectOptions::new()
                .filename("server.db")
                .create_if_missing(true)
                .foreign_keys(true)
                .journal_mode(SqliteJournalMode::Wal)
                .synchronous(SqliteSynchronous::Normal)
                .busy_timeout(std::time::Duration::from_secs(15))
                .pragma("cache_size", "-16000"),
        )
        .await?;
    check_state(&db).await?;

    let (stop, stopped) = watch::channel(false);
    let api_routes = Router::new().nest("/v1", v1_router(db.clone()));
    let admin_routes = Router::new()
        .route("/health", get(health))
        .route("/devices", get(devices))
        .route("/devices/{uuid}", post(set_active))
        .route("/backup", post(backup))
        .route("/stop", post(shutdown))
        .with_state(Admin {
            server: AppState { pool: db },
            token: config.token,
            stop,
        });

    let ready = serde_json::to_vec(&Ready {
        admin_port: admin.local_addr()?.port(),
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
    Ok(if updated.rows_affected() == 0 {
        StatusCode::NOT_FOUND
    } else {
        StatusCode::NO_CONTENT
    })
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
