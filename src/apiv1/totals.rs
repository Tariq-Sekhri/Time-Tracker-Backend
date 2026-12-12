//! Read-only per-category totals, classified on the server with the synced
//! rules so every integration agrees with Time Tracker's statistics.
//!
//! Mirrors the desktop statistics pipeline: skipped apps are dropped, each
//! title takes the first matching rule ordered by category priority (a
//! subcategory competes inside its parent's slot and rolls up into it), and
//! unmatched titles fall back to Miscellaneous. Manual entries count toward
//! their top-level project, or "Uncategorized" without one. Overlapping
//! samples are summed as-is, like the desktop does; every sample is clipped
//! to the bucket edges.
use super::{authenticate_active_bearer, bad_request, internal_error};
use crate::db::{AppState, rules::{self, RulesPayload}};
use axum::{extract::{RawQuery, State}, http::{HeaderMap, StatusCode}, Json};
use regex::Regex;
use serde::Serialize;
use std::{cmp::Reverse, collections::{BTreeMap, HashMap}};

pub const MAX_BUCKETS: usize = 400;
pub const MAX_SPAN_SECONDS: i64 = 400 * 86_400;
const MAX_CATEGORY_FILTERS: usize = 100;
const FALLBACK_CATEGORY: &str = "Miscellaneous";
const UNCATEGORIZED_MANUAL: &str = "Uncategorized";

pub struct Classifier {
    rules: Vec<(Regex, String)>,
    skipped: Vec<Regex>,
}

impl Classifier {
    pub fn new(payload: &RulesPayload) -> Self {
        let priority = |parent: Option<&str>, name: &str| {
            payload.categories.iter()
                .find(|c| c.parent_name.as_deref() == parent && c.name == name)
                .map(|c| c.priority)
        };
        let mut ordered = Vec::with_capacity(payload.category_rules.len());
        for rule in &payload.category_rules {
            let Ok(regex) = Regex::new(&rule.regex) else { continue };
            let Some(own) = priority(rule.parent_name.as_deref(), &rule.category_name) else { continue };
            let (order, top) = match rule.parent_name.as_deref() {
                Some(parent) => {
                    let Some(parent_priority) = priority(None, parent) else { continue };
                    ((Reverse(parent_priority), false, Reverse(own)), parent.to_owned())
                }
                None => ((Reverse(own), true, Reverse(0)), rule.category_name.clone()),
            };
            ordered.push((order, regex, top));
        }
        // Stable: equal-priority rules keep the snapshot order, as on the desktop.
        ordered.sort_by_key(|(order, _, _)| *order);
        Self {
            rules: ordered.into_iter().map(|(_, regex, top)| (regex, top)).collect(),
            skipped: payload.skipped_apps.iter().filter_map(|p| Regex::new(p).ok()).collect(),
        }
    }

    pub fn is_skipped(&self, app: &str) -> bool {
        self.skipped.iter().any(|r| r.is_match(app))
    }

    pub fn category(&self, app: &str) -> &str {
        self.rules.iter().find(|(r, _)| r.is_match(app)).map_or(FALLBACK_CATEGORY, |(_, c)| c.as_str())
    }
}

/// Manual subprojects sync as "Parent › Child"; totals use the parent.
pub fn manual_category(project_name: Option<&str>) -> String {
    project_name
        .and_then(|p| p.split('\u{203a}').next())
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .unwrap_or(UNCATEGORIZED_MANUAL)
        .to_owned()
}

#[derive(Debug, PartialEq)]
pub struct Params {
    pub boundaries: Vec<i64>,
    pub categories: Option<Vec<String>>,
    pub include_manual: bool,
}

pub fn parse(query: &str) -> Result<Params, &'static str> {
    let pairs: Vec<(String, String)> = serde_urlencoded::from_str(query).map_err(|_| "invalid query string")?;
    let mut boundaries = None;
    let mut categories: Vec<String> = Vec::new();
    let mut include_manual = true;
    for (key, value) in pairs {
        match key.as_str() {
            "boundaries" => {
                if boundaries.is_some() { return Err("boundaries must be given once"); }
                let parsed = value.split(',').map(|v| v.trim().parse::<i64>())
                    .collect::<Result<Vec<_>, _>>().map_err(|_| "boundaries must be unix-second integers")?;
                boundaries = Some(parsed);
            }
            "category" => {
                let name = value.trim();
                if name.is_empty() || name.chars().count() > 200 { return Err("invalid category name"); }
                categories.push(name.to_owned());
            }
            "manual" => include_manual = match value.as_str() {
                "true" | "1" => true,
                "false" | "0" => false,
                _ => return Err("manual must be true or false"),
            },
            _ => return Err("unknown query parameter"),
        }
    }
    let boundaries = boundaries.ok_or("boundaries is required")?;
    if boundaries.len() < 2 || boundaries.len() > MAX_BUCKETS + 1 {
        return Err("boundaries must hold between 2 and 401 timestamps");
    }
    if boundaries[0] < 0 || boundaries.windows(2).any(|w| w[1] <= w[0]) {
        return Err("boundaries must be non-negative and strictly ascending");
    }
    if boundaries[boundaries.len() - 1] - boundaries[0] > MAX_SPAN_SECONDS {
        return Err("boundaries span more than 400 days");
    }
    if categories.len() > MAX_CATEGORY_FILTERS { return Err("too many category filters"); }
    Ok(Params { boundaries, categories: (!categories.is_empty()).then_some(categories), include_manual })
}

#[derive(Serialize, Debug)]
pub struct Bucket {
    pub start: i64,
    pub end: i64,
    pub categories: BTreeMap<String, i64>,
}

#[derive(Serialize, Debug)]
pub struct Totals {
    pub buckets: Vec<Bucket>,
    pub synced_through: Option<i64>,
    pub rules_revision: i64,
}

/// Adds the part of `[start, end)` inside each bucket.
fn add_clipped(buckets: &mut [Bucket], boundaries: &[i64], category: &str, start: i64, end: i64) {
    if end <= start { return; }
    // First bucket whose end lies after `start`.
    let first = boundaries[1..].partition_point(|&b| b <= start);
    for bucket in buckets[first..].iter_mut() {
        if bucket.start >= end { break; }
        let seconds = end.min(bucket.end) - start.max(bucket.start);
        if seconds > 0 {
            *bucket.categories.entry(category.to_owned()).or_insert(0) += seconds;
        }
    }
}

pub fn aggregate(
    classifier: &Classifier,
    params: &Params,
    logs: impl IntoIterator<Item = (String, i64, i64)>,
    manual: impl IntoIterator<Item = (Option<String>, i64, i64)>,
) -> Vec<Bucket> {
    let b = &params.boundaries;
    let mut buckets: Vec<Bucket> = b.windows(2)
        .map(|w| Bucket { start: w[0], end: w[1], categories: BTreeMap::new() }).collect();
    let mut memo: HashMap<String, Option<String>> = HashMap::new();
    for (app, start, duration) in logs {
        let category = memo.entry(app).or_insert_with_key(|app| {
            (!classifier.is_skipped(app)).then(|| classifier.category(app).to_owned())
        });
        if let Some(category) = category {
            add_clipped(&mut buckets, b, category, start, start.saturating_add(duration));
        }
    }
    if params.include_manual {
        for (project, start, end) in manual {
            add_clipped(&mut buckets, b, &manual_category(project.as_deref()), start, end);
        }
    }
    if let Some(wanted) = &params.categories {
        for bucket in &mut buckets {
            bucket.categories.retain(|name, _| wanted.iter().any(|w| w.eq_ignore_ascii_case(name)));
        }
    }
    buckets
}

const LOGS_QUERY: &str =
    "SELECT l.app, l.timestamp, l.duration
     FROM logs l JOIN devices d ON d.uuid=l.device_uuid
     WHERE l.rowid IN (
         SELECT rowid FROM logs INDEXED BY idx_logs_end_time
         WHERE timestamp+duration>?1 AND timestamp<?2 AND duration>0
     )
       AND d.is_active=1 AND d.is_ai_assistant=0 AND d.read_only=0";

pub(super) async fn category_totals(
    State(state): State<AppState>, headers: HeaderMap, RawQuery(query): RawQuery,
) -> Result<Json<Totals>, (StatusCode, String)> {
    let device = authenticate_active_bearer(&state.pool, &headers).await?;
    if !device.read_only {
        return Err((StatusCode::FORBIDDEN, "read-only integration credential required".into()));
    }
    let params = parse(query.as_deref().unwrap_or("")).map_err(bad_request)?;
    let (start, end) = (params.boundaries[0], params.boundaries[params.boundaries.len() - 1]);

    let snapshot = rules::current(&state.pool).await.map_err(internal_error)?;
    let classifier = Classifier::new(&snapshot.payload);
    let logs: Vec<(String, i64, i64)> = sqlx::query_as(LOGS_QUERY)
        .bind(start).bind(end).fetch_all(&state.pool).await.map_err(internal_error)?;
    let manual: Vec<(Option<String>, i64, i64)> = if params.include_manual {
        sqlx::query_as("SELECT project_name, start_time, end_time FROM manual_entries WHERE end_time>?1 AND start_time<?2")
            .bind(start).bind(end).fetch_all(&state.pool).await.map_err(internal_error)?
    } else { Vec::new() };
    let synced_through: Option<i64> = sqlx::query_scalar(
        "SELECT MAX(l.timestamp+l.duration) FROM logs l JOIN devices d ON d.uuid=l.device_uuid
         WHERE d.is_active=1 AND d.is_ai_assistant=0 AND d.read_only=0",
    ).fetch_one(&state.pool).await.map_err(internal_error)?;

    let buckets = aggregate(&classifier, &params, logs, manual);
    Ok(Json(Totals { buckets, synced_through, rules_revision: snapshot.revision }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{apiv1::v1_router, db::{check_state, device::{Device, insert_device}, rules::{SyncedCategory, SyncedCategoryRule}}};
    use axum::{body::{Body, to_bytes}, http::Request};
    use tower::ServiceExt;

    fn cat(name: &str, parent: Option<&str>, priority: i32) -> SyncedCategory {
        SyncedCategory { name: name.into(), parent_name: parent.map(Into::into), color: None, priority,
            regex_enabled: true, is_visible: true, in_stats: true }
    }
    fn rule(name: &str, parent: Option<&str>, regex: &str) -> SyncedCategoryRule {
        SyncedCategoryRule { category_name: name.into(), parent_name: parent.map(Into::into), regex: regex.into() }
    }
    fn payload() -> RulesPayload {
        let mut p = RulesPayload {
            categories: vec![cat("Social", None, 700), cat("School", None, 900), cat("Homework", Some("School"), 9999),
                cat("Music", None, 1000), cat("Browsing", None, 200)],
            category_rules: vec![rule("Browsing", None, "Edge"), rule("School", None, "Desmos"),
                rule("Homework", Some("School"), "Khan Academy"), rule("Social", None, "Discord"),
                rule("Music", None, "Spotify")],
            skipped_apps: vec!["^Search$".into()],
            ..Default::default()
        };
        p.normalize();
        p
    }
    fn params(boundaries: &[i64]) -> Params {
        Params { boundaries: boundaries.to_vec(), categories: None, include_manual: true }
    }
    fn logs(rows: &[(&str, i64, i64)]) -> Vec<(String, i64, i64)> {
        rows.iter().map(|(a, s, d)| (a.to_string(), *s, *d)).collect()
    }

    #[test]
    fn classification_matches_desktop_priority_and_rolls_up_subcategories() {
        let c = Classifier::new(&payload());
        assert_eq!(c.category("Desmos - Edge"), "School");
        assert_eq!(c.category("Khan Academy - Edge"), "School");
        assert_eq!(c.category("Edge"), "Browsing");
        // A huge subcategory priority never outranks a higher top-level category.
        assert_eq!(c.category("Khan Academy Spotify"), "Music");
        assert_eq!(c.category("Discord Khan Academy"), "School");
        assert_eq!(c.category("Unknown"), "Miscellaneous");
        assert!(c.is_skipped("Search"));
        assert!(!c.is_skipped("Search engine"));
    }

    #[test]
    fn clips_to_bucket_edges_sums_overlaps_and_skips() {
        let c = Classifier::new(&payload());
        let b = aggregate(&c, &params(&[100, 200, 300]), logs(&[
            ("Desmos", 50, 100),     // 50 before, 50 in bucket 0
            ("Desmos", 180, 50),     // 20 in bucket 0, 30 in bucket 1
            ("Spotify", 150, 100),   // overlaps the Desmos sample; both count
            ("Desmos", 290, 1000),   // 10 in bucket 1, rest after the range
            ("Search", 120, 30),     // skipped app
            ("Khan Academy", 210, 5),
        ]), Vec::new());
        assert_eq!(b[0].categories, BTreeMap::from([("School".into(), 70), ("Music".into(), 50)]));
        assert_eq!(b[1].categories, BTreeMap::from([("School".into(), 45), ("Music".into(), 50)]));
        assert_eq!((b[1].start, b[1].end), (200, 300));
    }

    #[test]
    fn manual_entries_use_top_level_project_and_can_be_excluded() {
        let c = Classifier::new(&payload());
        let manual = vec![
            (Some("School \u{203a} Homework".to_string()), 100, 160),
            (Some("Music".to_string()), 190, 230),
            (None, 250, 260),
        ];
        let b = aggregate(&c, &params(&[100, 200, 300]), Vec::new(), manual.clone());
        assert_eq!(b[0].categories, BTreeMap::from([("School".into(), 60), ("Music".into(), 10)]));
        assert_eq!(b[1].categories, BTreeMap::from([("Music".into(), 30), ("Uncategorized".into(), 10)]));
        let mut p = params(&[100, 300]);
        p.include_manual = false;
        assert!(aggregate(&c, &p, Vec::new(), manual)[0].categories.is_empty());
    }

    #[test]
    fn category_filter_is_case_insensitive() {
        let c = Classifier::new(&payload());
        let mut p = params(&[0, 100]);
        p.categories = Some(vec!["school".into(), "MUSIC".into()]);
        let b = aggregate(&c, &p, logs(&[("Desmos", 0, 10), ("Spotify", 0, 5), ("Discord", 0, 7)]), Vec::new());
        assert_eq!(b[0].categories, BTreeMap::from([("School".into(), 10), ("Music".into(), 5)]));
    }

    #[test]
    fn rejects_bad_input() {
        for query in [
            "", "boundaries=", "boundaries=100", "boundaries=200,100", "boundaries=100,100",
            "boundaries=-1,5", "boundaries=1,x", "boundaries=0,100&boundaries=100,200",
            "boundaries=0,34560001", "boundaries=0,1&category=", "boundaries=0,1&manual=maybe",
            "boundaries=0,1&start=0",
        ] {
            assert!(parse(query).is_err(), "{query}");
        }
        let too_many = (0..=MAX_BUCKETS as i64 + 1).map(|i| i.to_string()).collect::<Vec<_>>().join(",");
        assert!(parse(&format!("boundaries={too_many}")).is_err());
        let max = (0..=MAX_BUCKETS as i64).map(|i| i.to_string()).collect::<Vec<_>>().join(",");
        assert_eq!(parse(&format!("boundaries={max}")).unwrap().boundaries.len(), MAX_BUCKETS + 1);
        assert_eq!(parse("boundaries=0,%2034560000&category=MCR3U&category=Music%20X&manual=false").unwrap(), Params {
            boundaries: vec![0, MAX_SPAN_SECONDS], categories: Some(vec!["MCR3U".into(), "Music X".into()]), include_manual: false,
        });
    }

    #[tokio::test]
    async fn endpoint_is_reader_only_and_never_writes() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1)
            .connect("sqlite::memory:").await.unwrap();
        check_state(&pool).await.unwrap();
        let mut reader = Device::new("Reader".into(), &"reader-token".into()).unwrap();
        reader.is_active = true;
        reader.read_only = true;
        let reader_uuid = reader.uuid.clone();
        insert_device(&pool, reader).await.unwrap();
        let mut tracker = Device::new("Tracker".into(), &"tracker-token".into()).unwrap();
        tracker.is_active = true;
        let tracker_uuid = tracker.uuid.clone();
        insert_device(&pool, tracker).await.unwrap();
        let inactive = Device::new("Inactive".into(), &"inactive-token".into()).unwrap();
        let inactive_uuid = inactive.uuid.clone();
        insert_device(&pool, inactive).await.unwrap();
        sqlx::query("INSERT INTO rules_revisions(payload_json, device_uuid, operation_id) VALUES (?, 'desktop', 'op')")
            .bind(serde_json::to_string(&payload()).unwrap()).execute(&pool).await.unwrap();
        for (id, uuid, app, ts, dur) in [(1, &tracker_uuid, "Desmos", 90, 30), (2, &tracker_uuid, "Spotify", 150, 100),
            (1, &inactive_uuid, "Desmos", 100, 50)] {
            sqlx::query("INSERT INTO logs(id,device_uuid,app,timestamp,duration) VALUES(?,?,?,?,?)")
                .bind(id).bind(uuid).bind(app).bind(ts).bind(dur).execute(&pool).await.unwrap();
        }
        sqlx::query("INSERT INTO manual_entries(session_id,title,project_name,start_time,end_time,device_uuid) VALUES('s','Essay','School',190,210,?)")
            .bind(&tracker_uuid).execute(&pool).await.unwrap();
        let counts = |pool: sqlx::SqlitePool| async move {
            sqlx::query_as::<_, (i64, i64, i64)>("SELECT (SELECT count(*) FROM logs),(SELECT count(*) FROM manual_entries),(SELECT count(*) FROM rules_revisions)")
                .fetch_one(&pool).await.unwrap()
        };
        let before = counts(pool.clone()).await;

        let app = v1_router(pool.clone());
        let get = |uri: &str, token: &str, uuid: &str| Request::builder().uri(uri)
            .header("Authorization", format!("Bearer {token}")).header("x-device-uuid", uuid).body(Body::empty()).unwrap();
        let response = app.clone().oneshot(get("/reader/category-totals?boundaries=100,200,300", "reader-token", &reader_uuid)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let data: serde_json::Value = serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_eq!(data, serde_json::json!({
            "buckets": [
                {"start": 100, "end": 200, "categories": {"School": 30, "Music": 50}},
                {"start": 200, "end": 300, "categories": {"School": 10, "Music": 50}},
            ],
            "synced_through": 250,
            "rules_revision": 1,
        }));

        let response = app.clone().oneshot(get("/reader/category-totals?boundaries=100,200&category=school&manual=false", "reader-token", &reader_uuid)).await.unwrap();
        let data: serde_json::Value = serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_eq!(data["buckets"][0]["categories"], serde_json::json!({"School": 20}));

        let response = app.clone().oneshot(get("/reader/category-totals?boundaries=200,100", "reader-token", &reader_uuid)).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        for (token, uuid, expected) in [
            ("tracker-token", tracker_uuid.as_str(), StatusCode::FORBIDDEN),
            ("reader-token", "wrong-uuid", StatusCode::FORBIDDEN),
            ("bad-token", reader_uuid.as_str(), StatusCode::UNAUTHORIZED),
        ] {
            let response = app.clone().oneshot(get("/reader/category-totals?boundaries=100,200", token, uuid)).await.unwrap();
            assert_eq!(response.status(), expected, "{token}");
        }
        let response = app.clone().oneshot(Request::builder().method("POST").uri("/reader/category-totals?boundaries=100,200")
            .header("Authorization", "Bearer reader-token").header("x-device-uuid", &reader_uuid)
            .body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(counts(pool).await, before);
    }
}
