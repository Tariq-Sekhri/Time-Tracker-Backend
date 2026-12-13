use super::{authenticate_active_bearer, authenticate_writable_bearer, bad_request, internal_error};
use crate::db::{perf::{self, Filter, Report, Upload, UploadResult}, AppState};
use crate::info;
use axum::{
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    Json,
};

/// Devices report their own timings; read-only readers are rejected so test
/// emulators cannot pollute the real phone's numbers.
pub(super) async fn upload(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(upload): Json<Upload>,
) -> Result<Json<UploadResult>, (StatusCode, String)> {
    let device = authenticate_writable_bearer(&state.pool, &headers).await?;
    if upload.metrics.len() > perf::MAX_BATCH {
        return Err(bad_request("too many metrics in one upload"));
    }
    for metric in &upload.metrics {
        perf::validate(metric).map_err(bad_request)?;
    }
    let result = perf::insert(&state.pool, &device.uuid, &upload.metrics)
        .await
        .map_err(internal_error)?;
    info!("perf upload device={} accepted={} duplicates={}", device.uuid, result.accepted, result.duplicates);
    Ok(Json(result))
}

pub(super) async fn report(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(filter): Query<Filter>,
) -> Result<Json<Report>, (StatusCode, String)> {
    authenticate_active_bearer(&state.pool, &headers).await?;
    Ok(Json(perf::report(&state.pool, &filter).await.map_err(internal_error)?))
}
