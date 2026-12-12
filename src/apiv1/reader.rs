//! Bounded, cursor-based activity export for approved read-only integrations.
use super::{authenticate_active_bearer, bad_request, internal_error};
use crate::db::AppState;
use axum::{extract::{Query, State}, http::{HeaderMap, StatusCode}, Json};
use serde::{Deserialize, Serialize};

const PAGE_SIZE: usize = 5000;

#[derive(Deserialize)]
pub(super) struct Range {
    start: i64,
    end: i64,
    #[serde(default)]
    after: i64,
}

#[derive(Serialize, sqlx::FromRow)]
pub(super) struct Block {
    cursor: i64,
    app: String,
    started_at: i64,
    duration_seconds: i64,
}

#[derive(Serialize)]
pub(super) struct Page {
    blocks: Vec<Block>,
    next_cursor: Option<i64>,
}

const TIME_BLOCKS_QUERY: &str =
    "SELECT l.rowid AS cursor, l.app, l.timestamp AS started_at, l.duration AS duration_seconds
     FROM logs l JOIN devices d ON d.uuid=l.device_uuid
     WHERE l.rowid IN (
         SELECT rowid FROM logs INDEXED BY idx_logs_end_time
         WHERE timestamp+duration>?1 AND timestamp<?2 AND duration>0 AND rowid>?3
     )
       AND d.is_active=1 AND d.is_ai_assistant=0 AND d.read_only=0
     ORDER BY l.rowid LIMIT ?4";

pub(super) async fn time_blocks(
    State(state): State<AppState>, headers: HeaderMap, Query(range): Query<Range>,
) -> Result<Json<Page>, (StatusCode, String)> {
    let device = authenticate_active_bearer(&state.pool, &headers).await?;
    if !device.read_only {
        return Err((StatusCode::FORBIDDEN, "read-only integration credential required".into()));
    }
    if range.start < 0 || range.end <= range.start || range.after < 0 {
        return Err(bad_request("invalid activity range or cursor"));
    }
    // Include blocks crossing the start boundary. A cursor avoids silent
    // truncation and remains stable when old logs are uploaded out of order.
    // Force the covering expression index so recent-window queries avoid
    // scanning the full logs table in rowid order.
    let blocks = sqlx::query_as::<_, Block>(TIME_BLOCKS_QUERY)
        .bind(range.start).bind(range.end).bind(range.after).bind(PAGE_SIZE as i64)
        .fetch_all(&state.pool).await.map_err(internal_error)?;
    let next_cursor = if blocks.len() == PAGE_SIZE { blocks.last().map(|b| b.cursor) } else { None };
    Ok(Json(Page { blocks, next_cursor }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{apiv1::v1_router, db::{check_state, device::{Device, insert_device}}};
    use axum::{body::{Body, to_bytes}, http::Request};
    use tower::ServiceExt;

    #[tokio::test]
    async fn reader_reads_history_but_every_mutation_is_forbidden() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1)
            .connect("sqlite::memory:").await.unwrap();
        check_state(&pool).await.unwrap();
        let mut reader = Device::new("Reader".into(), &"reader-token".into()).unwrap();
        reader.is_active = true;
        reader.read_only = true;
        let uuid = reader.uuid.clone();
        insert_device(&pool, reader).await.unwrap();
        let mut tracker = Device::new("Tracker".into(), &"tracker-token".into()).unwrap();
        tracker.is_active = true;
        let tracker_uuid = tracker.uuid.clone();
        insert_device(&pool, tracker).await.unwrap();
        // A block crossing the range start must be included.
        sqlx::query("INSERT INTO logs(id,device_uuid,app,timestamp,duration) VALUES(1,?,'Math',90,30)")
            .bind(&tracker_uuid).execute(&pool).await.unwrap();
        let app = v1_router(pool.clone());
        let response = app.clone().oneshot(Request::builder().uri("/reader/time-blocks?start=100&end=200")
            .header("Authorization", "Bearer reader-token").header("x-device-uuid", &uuid)
            .body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let data: serde_json::Value = serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_eq!(data["blocks"].as_array().unwrap().len(), 1);
        assert_eq!(data["blocks"][0]["duration_seconds"], 30);
        assert!(data["next_cursor"].is_null());

        for (method, path, body) in [
            ("POST", "/upload_all_logs", serde_json::json!({"token":"reader-token","logs":[]})),
            ("POST", "/sync", serde_json::json!({"token":"reader-token","logs":[],"deleted_log_ids":[1]})),
            ("POST", "/afk", serde_json::json!([])),
            ("PUT", "/manual/timer", serde_json::json!({"session_id":"test","title":"Test","project_name":null,"start_time":100})),
            ("DELETE", "/manual/timer", serde_json::json!({"session_id":"test"})),
            ("POST", "/manual/entries", serde_json::json!({"session_id":"test","title":"Test","project_name":null,"start_time":100,"end_time":120})),
            ("PUT", "/manual/projects", serde_json::json!([])),
            ("POST", "/notes", serde_json::json!({"operation_id":"test","base_revision":0,"text":"test"})),
        ] {
            let response = app.clone().oneshot(Request::builder().method(method).uri(path)
                .header("Authorization", "Bearer reader-token").header("x-device-uuid", &uuid)
                .header("content-type", "application/json").body(Body::from(body.to_string())).unwrap()).await.unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{method} {path}");
        }
        assert_eq!(sqlx::query_scalar::<_, i64>("SELECT count(*) FROM logs").fetch_one(&pool).await.unwrap(), 1);

        for (token, supplied_uuid, expected) in [
            ("reader-token", "wrong-uuid", StatusCode::FORBIDDEN),
            ("bad-token", uuid.as_str(), StatusCode::UNAUTHORIZED),
            ("tracker-token", tracker_uuid.as_str(), StatusCode::FORBIDDEN),
        ] {
            let response = app.clone().oneshot(Request::builder().uri("/reader/time-blocks?start=100&end=200")
                .header("Authorization", format!("Bearer {token}")).header("x-device-uuid", supplied_uuid)
                .body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(response.status(), expected);
        }
        // More than one page must be retrievable without dropping history.
        sqlx::query("WITH RECURSIVE n(x) AS (SELECT 10 UNION ALL SELECT x+1 FROM n WHERE x<5010)
            INSERT INTO logs(id,device_uuid,app,timestamp,duration) SELECT x,?,'Math',150,30 FROM n")
            .bind(&tracker_uuid).execute(&pool).await.unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("Authorization", "Bearer reader-token".parse().unwrap());
        headers.insert("x-device-uuid", uuid.parse().unwrap());
        let Json(first) = time_blocks(State(AppState { pool: pool.clone() }), headers.clone(), Query(Range { start:100, end:200, after:0 })).await.unwrap();
        assert_eq!(first.blocks.len(), PAGE_SIZE);
        let cursor = first.next_cursor.unwrap();
        let Json(second) = time_blocks(State(AppState { pool: pool.clone() }), headers, Query(Range { start:100, end:200, after:cursor })).await.unwrap();
        assert_eq!(second.blocks.len(), 2);
        assert!(second.blocks.iter().all(|b| b.cursor > cursor));
        assert!(second.next_cursor.is_none());
        sqlx::query("UPDATE devices SET is_active=0 WHERE uuid=?").bind(&uuid).execute(&pool).await.unwrap();
        let response = app.oneshot(Request::builder().uri("/reader/time-blocks?start=100&end=200")
            .header("Authorization", "Bearer reader-token").header("x-device-uuid", &uuid)
            .body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn reader_uses_covering_end_time_index_and_filters_devices() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1)
            .connect("sqlite::memory:").await.unwrap();
        check_state(&pool).await.unwrap();

        let explain = sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {TIME_BLOCKS_QUERY}"));
        let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(explain)
            .bind(100_i64).bind(200_i64).bind(0_i64).bind(PAGE_SIZE as i64)
            .fetch_all(&pool).await.unwrap();
        assert!(
            plan.iter().any(|(_, _, _, detail)| detail.contains("COVERING INDEX idx_logs_end_time")),
            "unexpected query plan: {plan:?}"
        );

        let mut reader = Device::new("Reader".into(), &"reader-token".into()).unwrap();
        reader.is_active = true;
        reader.read_only = true;
        let reader_uuid = reader.uuid.clone();
        insert_device(&pool, reader).await.unwrap();

        let mut active = Device::new("Active".into(), &"active-token".into()).unwrap();
        active.is_active = true;
        let active_uuid = active.uuid.clone();
        insert_device(&pool, active).await.unwrap();

        let inactive = Device::new("Inactive".into(), &"inactive-token".into()).unwrap();
        let inactive_uuid = inactive.uuid.clone();
        insert_device(&pool, inactive).await.unwrap();

        let mut ai = Device::new("AI".into(), &"ai-token".into()).unwrap();
        ai.is_active = true;
        ai.is_ai_assistant = true;
        let ai_uuid = ai.uuid.clone();
        sqlx::query("INSERT INTO devices (uuid, hash_token, name, is_active, is_ai_assistant, read_only) VALUES (?, ?, ?, 1, 1, 0)")
            .bind(&ai_uuid).bind(&ai.hash_token).bind(&ai.name).execute(&pool).await.unwrap();

        for (id, uuid, app, ts, dur) in [
            (1, active_uuid.as_str(), "Boundary", 90, 20),
            (2, active_uuid.as_str(), "Inside", 150, 30),
            (3, active_uuid.as_str(), "ZeroDur", 150, 0),
            (4, active_uuid.as_str(), "Before", 50, 50),
            (5, active_uuid.as_str(), "After", 200, 10),
            (1, inactive_uuid.as_str(), "InactiveApp", 150, 30),
            (1, ai_uuid.as_str(), "AiApp", 150, 30),
            (1, reader_uuid.as_str(), "ReaderApp", 150, 30),
        ] {
            sqlx::query("INSERT INTO logs(id,device_uuid,app,timestamp,duration) VALUES(?,?,?,?,?)")
                .bind(id).bind(uuid).bind(app).bind(ts).bind(dur).execute(&pool).await.unwrap();
        }

        let mut headers = HeaderMap::new();
        headers.insert("Authorization", "Bearer reader-token".parse().unwrap());
        headers.insert("x-device-uuid", reader_uuid.parse().unwrap());

        let Json(page1) = time_blocks(
            State(AppState { pool: pool.clone() }), headers.clone(), Query(Range { start: 100, end: 200, after: 0 }),
        ).await.unwrap();
        let apps: Vec<&str> = page1.blocks.iter().map(|b| b.app.as_str()).collect();
        assert_eq!(apps, vec!["Boundary", "Inside"]);
        assert!(page1.next_cursor.is_none());

        let Json(page2) = time_blocks(
            State(AppState { pool }), headers, Query(Range { start: 100, end: 200, after: page1.blocks[0].cursor }),
        ).await.unwrap();
        let apps2: Vec<&str> = page2.blocks.iter().map(|b| b.app.as_str()).collect();
        assert_eq!(apps2, vec!["Inside"]);
    }
}
