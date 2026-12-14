//! Last known answers for the reads that nearly every request makes.
//!
//! Each read goes to the database first. If the database has not answered
//! within `SLOW_DB`, for example because the disk is stalled, the last answer
//! it gave is used instead, so routine polls keep working. Without a stored
//! answer the request keeps waiting for the database. Device changes made by
//! the admin pages call `invalidate`, so a removed or deactivated device is
//! never let in from a stored answer.

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use sqlx::SqlitePool;

use crate::db::device::{Device, get_device_by_raw_token, hash_token};
use crate::roles::ListedDevice;

const SLOW_DB: Duration = Duration::from_secs(3);

static GENERATION: AtomicU64 = AtomicU64::new(0);
static DEVICES_BY_TOKEN: LazyLock<Mutex<HashMap<String, Device>>> = LazyLock::new(Default::default);
static LOGGERS: LazyLock<Mutex<HashMap<String, bool>>> = LazyLock::new(Default::default);
static ACTIVE_DEVICES: LazyLock<Mutex<HashMap<String, Vec<ListedDevice>>>> = LazyLock::new(Default::default);
static SERVER_ID: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Default::default);

/// Forgets every stored device answer. Call after changing a device.
pub fn invalidate() {
    GENERATION.fetch_add(1, Ordering::SeqCst);
    DEVICES_BY_TOKEN.lock().unwrap().clear();
    LOGGERS.lock().unwrap().clear();
    ACTIVE_DEVICES.lock().unwrap().clear();
}

/// The device for a raw token. The stored copy's sync counters can be out of
/// date; callers use it only for identity and permissions.
pub async fn device_by_token(pool: &SqlitePool, token: String) -> Result<Device, sqlx::Error> {
    let key = hash_token(&token);
    read_through(&DEVICES_BY_TOKEN, key, get_device_by_raw_token(pool, token)).await
}

pub async fn is_logger(pool: &SqlitePool, uuid: &str) -> Result<bool, sqlx::Error> {
    read_through(&LOGGERS, uuid.to_string(), crate::roles::is_logger(pool, uuid)).await
}

pub async fn active_devices(pool: &SqlitePool) -> Result<Vec<ListedDevice>, sqlx::Error> {
    read_through(&ACTIVE_DEVICES, String::new(), crate::roles::list(pool, true)).await
}

pub async fn server_id(pool: &SqlitePool) -> Result<String, sqlx::Error> {
    read_through(
        &SERVER_ID,
        String::new(),
        sqlx::query_scalar("SELECT id FROM server_identity").fetch_one(pool),
    )
    .await
}

async fn read_through<T: Clone>(
    store: &Mutex<HashMap<String, T>>,
    key: String,
    query: impl Future<Output = Result<T, sqlx::Error>>,
) -> Result<T, sqlx::Error> {
    let generation = GENERATION.load(Ordering::SeqCst);
    let mut query = std::pin::pin!(query);
    let result = match tokio::time::timeout(SLOW_DB, &mut query).await {
        Ok(result) => result,
        Err(_) => {
            if let Some(stored) = store.lock().unwrap().get(&key).cloned() {
                return Ok(stored);
            }
            query.await
        }
    };
    let mut stored = store.lock().unwrap();
    match &result {
        // An answer read before an invalidation must not be stored after it.
        Ok(value) if GENERATION.load(Ordering::SeqCst) == generation => {
            stored.insert(key, value.clone());
        }
        Err(sqlx::Error::RowNotFound) => {
            stored.remove(&key);
        }
        _ => {}
    }
    result
}
