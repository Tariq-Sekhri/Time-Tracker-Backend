use super::{
    authenticate_active_bearer, authenticate_writable_bearer, bad_request, internal_error,
};
use crate::db::{
    AppState,
    rules::{self, Snapshot, Update},
};
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
};

pub(super) async fn download(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Snapshot>, (StatusCode, String)> {
    authenticate_active_bearer(&state.pool, &headers).await?;
    Ok(Json(
        rules::current(&state.pool).await.map_err(internal_error)?,
    ))
}

pub(super) async fn upload(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(update): Json<Update>,
) -> Result<Json<Snapshot>, (StatusCode, String)> {
    let device = authenticate_writable_bearer(&state.pool, &headers).await?;
    if update.base_revision < 0 || update.operation_id.is_empty() || update.operation_id.len() > 128
    {
        return Err(bad_request("invalid rules update"));
    }
    if let Err(reason) = update.payload.validate() {
        return Err(bad_request(reason));
    }
    let revision = rules::current(&state.pool)
        .await
        .map_err(internal_error)?
        .revision;
    if update.base_revision > revision {
        return Err(bad_request("rules revision belongs to a different server"));
    }
    Ok(Json(
        rules::update(&state.pool, &device.uuid, update)
            .await
            .map_err(internal_error)?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{
        check_state,
        device::{Device, insert_device},
        rules::{RulesPayload, SyncedAppGroup, SyncedCategory, SyncedCategoryRule, SyncedSettings},
    };

    fn headers(token: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert("Authorization", format!("Bearer {token}").parse().unwrap());
        h
    }

    #[tokio::test]
    async fn rules_endpoint_enforces_roles_read_only_and_validation() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        check_state(&pool).await.unwrap();

        let desktop = Device::new("desktop".into(), &"desktop-token".into()).unwrap();
        insert_device(&pool, desktop).await.unwrap();

        let consumer = Device::new("phone".into(), &"consumer-token".into()).unwrap();
        crate::roles::insert_registered(&pool, &consumer, crate::roles::Role::Consumer)
            .await
            .unwrap();

        let reader = Device::new("reader".into(), &"reader-token".into()).unwrap();
        let reader_uuid = reader.uuid.clone();
        insert_device(&pool, reader).await.unwrap();
        sqlx::query("UPDATE devices SET is_active = 1")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE devices SET read_only = 1, role = 'integration' WHERE uuid = ?")
            .bind(&reader_uuid)
            .execute(&pool)
            .await
            .unwrap();

        let state = AppState { pool };

        assert_eq!(
            download(State(state.clone()), headers("invalid"))
                .await
                .unwrap_err()
                .0,
            StatusCode::UNAUTHORIZED
        );

        let payload = RulesPayload {
            categories: vec![
                SyncedCategory {
                    name: "Coding".into(),
                    parent_name: None,
                    color: Some("#1100ff".into()),
                    priority: 400,
                    regex_enabled: true,
                    is_visible: true,
                    in_stats: true,
                },
                SyncedCategory {
                    name: "Rust".into(),
                    parent_name: Some("Coding".into()),
                    color: Some("#1100ff".into()),
                    priority: 10,
                    regex_enabled: true,
                    is_visible: true,
                    in_stats: true,
                },
            ],
            category_rules: vec![SyncedCategoryRule {
                category_name: "Rust".into(),
                parent_name: Some("Coding".into()),
                regex: " - PDF".into(),
            }],
            manual_rules: vec![],
            app_groups: vec![SyncedAppGroup {
                name: "YouTube".into(),
                regex: "YouTube".into(),
            }],
            skipped_apps: vec!["^Search$".into()],
            settings: Some(SyncedSettings {
                day_start_hour: 5,
                min_log_duration: 1,
                max_attach_distance: 400,
                lookahead_window: 500,
                min_timeblock_duration: 300,
            }),
        };

        let uploaded = upload(
            State(state.clone()),
            headers("desktop-token"),
            Json(Update {
                operation_id: "op-a".into(),
                base_revision: 0,
                payload: payload.clone(),
            }),
        )
        .await
        .unwrap()
        .0;
        assert_eq!(uploaded.revision, 1);

        // Consumer can download via GET /v1/rules.
        let consumer_snap = download(State(state.clone()), headers("consumer-token"))
            .await
            .unwrap()
            .0;
        assert_eq!(consumer_snap.revision, 1);
        assert!(
            consumer_snap
                .payload
                .category_rules
                .iter()
                .any(|r| r.regex == " - PDF")
        );

        let mut incompatible = payload.clone();
        incompatible.category_rules[0].regex = "(?=PDF)".into();
        let rejection = upload(
            State(state.clone()),
            headers("desktop-token"),
            Json(Update {
                operation_id: "op-incompatible".into(),
                base_revision: uploaded.revision,
                payload: incompatible,
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            rejection,
            (
                StatusCode::BAD_REQUEST,
                "invalid category rule pattern".into()
            )
        );
        assert_eq!(rules::current(&state.pool).await.unwrap(), uploaded);

        // Read-only integration device can GET with X-Device-UUID, but cannot POST.
        let mut reader_headers = headers("reader-token");
        reader_headers.insert("x-device-uuid", reader_uuid.parse().unwrap());
        let reader_snap = download(State(state.clone()), reader_headers.clone())
            .await
            .unwrap()
            .0;
        assert_eq!(reader_snap.revision, 1);
        assert_eq!(
            upload(
                State(state.clone()),
                reader_headers,
                Json(Update {
                    operation_id: "op-ro".into(),
                    base_revision: 1,
                    payload: payload.clone(),
                }),
            )
            .await
            .unwrap_err()
            .0,
            StatusCode::FORBIDDEN
        );

        // Future base revision is rejected.
        assert_eq!(
            upload(
                State(state.clone()),
                headers("desktop-token"),
                Json(Update {
                    operation_id: "op-bad-rev".into(),
                    base_revision: 99,
                    payload,
                }),
            )
            .await
            .unwrap_err()
            .0,
            StatusCode::BAD_REQUEST
        );

        // /v1/info advertises full_sync capability.
        let info = crate::roles::info(State(state)).await.unwrap().0;
        assert_eq!(info["full_sync"], serde_json::json!(true));
    }
}
