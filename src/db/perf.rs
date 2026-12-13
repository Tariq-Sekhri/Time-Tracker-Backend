//! Performance metrics reported by client devices (the Android app first). Rows are kept
//! forever; one row is one timed operation with optional stage timings and context notes.
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sqlx::SqlitePool;

pub const MAX_BATCH: usize = 1000;
const MAX_NAME: usize = 160;
const MAX_ID: usize = 128;
const MAX_JSON: usize = 8 * 1024;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Metric {
    /// Client-generated id, unique per device; retries of the same batch are ignored.
    pub id: String,
    pub name: String,
    /// When the operation started, Unix milliseconds on the device clock.
    pub at_ms: i64,
    pub total_ms: f64,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub app_version: Option<String>,
    #[serde(default)]
    pub stages: Map<String, Value>,
    #[serde(default)]
    pub notes: Map<String, Value>,
}

#[derive(Deserialize)]
pub struct Upload {
    pub metrics: Vec<Metric>,
}

#[derive(Serialize, Debug, PartialEq)]
pub struct UploadResult {
    pub accepted: usize,
    pub duplicates: usize,
}

pub async fn ensure_schema(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS perf_metrics (
            rowid_pk INTEGER PRIMARY KEY AUTOINCREMENT,
            device_uuid TEXT NOT NULL,
            client_id TEXT NOT NULL,
            name TEXT NOT NULL,
            at_ms INTEGER NOT NULL,
            total_ms REAL NOT NULL,
            status TEXT,
            app_version TEXT,
            stages TEXT NOT NULL DEFAULT '{}',
            notes TEXT NOT NULL DEFAULT '{}',
            received_at_ms INTEGER NOT NULL,
            UNIQUE(device_uuid, client_id)
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS perf_metrics_name_at ON perf_metrics(name, at_ms)")
        .execute(pool)
        .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS perf_metrics_device_at ON perf_metrics(device_uuid, at_ms)")
        .execute(pool)
        .await?;
    Ok(())
}

pub fn validate(metric: &Metric) -> Result<(), &'static str> {
    if metric.id.is_empty() || metric.id.len() > MAX_ID {
        return Err("invalid metric id");
    }
    if metric.name.trim().is_empty() || metric.name.len() > MAX_NAME {
        return Err("invalid metric name");
    }
    if !metric.total_ms.is_finite() || metric.total_ms < 0.0 || metric.at_ms <= 0 {
        return Err("invalid metric timing");
    }
    if metric.status.as_ref().is_some_and(|s| s.len() > 64)
        || metric.app_version.as_ref().is_some_and(|v| v.len() > 64)
    {
        return Err("invalid metric status or version");
    }
    if serde_json::to_string(&metric.stages).map_or(true, |s| s.len() > MAX_JSON)
        || serde_json::to_string(&metric.notes).map_or(true, |s| s.len() > MAX_JSON)
    {
        return Err("metric stages or notes too large");
    }
    Ok(())
}

pub async fn insert(pool: &SqlitePool, device_uuid: &str, metrics: &[Metric]) -> Result<UploadResult, sqlx::Error> {
    let now = chrono_now_ms();
    let mut tx = pool.begin().await?;
    let mut accepted = 0;
    for m in metrics {
        let done = sqlx::query(
            "INSERT OR IGNORE INTO perf_metrics
                (device_uuid, client_id, name, at_ms, total_ms, status, app_version, stages, notes, received_at_ms)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(device_uuid)
        .bind(&m.id)
        .bind(m.name.trim())
        .bind(m.at_ms)
        .bind(m.total_ms)
        .bind(&m.status)
        .bind(&m.app_version)
        .bind(Value::Object(m.stages.clone()).to_string())
        .bind(Value::Object(m.notes.clone()).to_string())
        .bind(now)
        .execute(&mut *tx)
        .await?;
        accepted += done.rows_affected() as usize;
    }
    tx.commit().await?;
    Ok(UploadResult { accepted, duplicates: metrics.len() - accepted })
}

fn chrono_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Default, Deserialize)]
pub struct Filter {
    pub since_ms: Option<i64>,
    pub until_ms: Option<i64>,
    pub device_uuid: Option<String>,
    /// Exact name, or a prefix when it ends with `*`.
    pub name: Option<String>,
    pub limit: Option<i64>,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Row {
    pub device_uuid: String,
    pub device_name: Option<String>,
    pub name: String,
    pub at_ms: i64,
    pub total_ms: f64,
    pub status: Option<String>,
    pub app_version: Option<String>,
    pub stages: String,
    pub notes: String,
}

#[derive(Debug, Serialize)]
pub struct Summary {
    pub name: String,
    pub device_name: String,
    pub count: usize,
    pub failed: usize,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub max_ms: f64,
    pub last_at_ms: i64,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub summary: Vec<Summary>,
    pub slowest: Vec<Row>,
    pub recent: Vec<Row>,
}

#[derive(Clone, Copy)]
enum Order { Recent, Slowest }

async fn rows(pool: &SqlitePool, filter: &Filter, order: Order, limit: i64) -> Result<Vec<Row>, sqlx::Error> {
    let (name_exact, name_prefix) = match filter.name.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
        Some(n) if n.ends_with('*') => (None, Some(format!("{}%", n.trim_end_matches('*').replace('%', "\\%").replace('_', "\\_")))),
        Some(n) => (Some(n.to_string()), None),
        None => (None, None),
    };
    macro_rules! select {
        ($order:literal) => {
            concat!(
                "SELECT p.device_uuid, d.name AS device_name, p.name, p.at_ms, p.total_ms, p.status, p.app_version, p.stages, p.notes \
                 FROM perf_metrics p LEFT JOIN devices d ON d.uuid = p.device_uuid \
                 WHERE p.at_ms >= ?1 AND p.at_ms < ?2 \
                   AND (?3 IS NULL OR p.device_uuid = ?3) \
                   AND (?4 IS NULL OR p.name = ?4) \
                   AND (?5 IS NULL OR p.name LIKE ?5 ESCAPE '\\') \
                 ORDER BY ", $order, " LIMIT ?6"
            )
        };
    }
    let sql = match order {
        Order::Recent => select!("p.at_ms DESC"),
        Order::Slowest => select!("p.total_ms DESC"),
    };
    sqlx::query_as(sql)
        .bind(filter.since_ms.unwrap_or(0))
        .bind(filter.until_ms.unwrap_or(i64::MAX))
        .bind(&filter.device_uuid)
        .bind(name_exact)
        .bind(name_prefix)
        .bind(limit)
        .fetch_all(pool)
        .await
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let rank = ((p / 100.0) * (sorted.len() - 1) as f64).round() as usize;
    sorted[rank.min(sorted.len() - 1)]
}

pub async fn report(pool: &SqlitePool, filter: &Filter) -> Result<Report, sqlx::Error> {
    let limit = filter.limit.unwrap_or(100).clamp(1, 2000);
    // Summaries cover every matching row in the window; at most 500k rows are scanned.
    let all = rows(pool, filter, Order::Recent, 500_000).await?;
    let mut groups: std::collections::BTreeMap<(String, String), (Vec<f64>, usize, i64)> = Default::default();
    for r in &all {
        let device = r.device_name.clone().unwrap_or_else(|| r.device_uuid.clone());
        let entry = groups.entry((r.name.clone(), device)).or_default();
        entry.0.push(r.total_ms);
        if r.status.as_deref().is_some_and(|s| s != "ok") {
            entry.1 += 1;
        }
        entry.2 = entry.2.max(r.at_ms);
    }
    let mut summary: Vec<Summary> = groups
        .into_iter()
        .map(|((name, device_name), (mut times, failed, last_at_ms))| {
            times.sort_by(|a, b| a.total_cmp(b));
            Summary {
                name,
                device_name,
                count: times.len(),
                failed,
                p50_ms: percentile(&times, 50.0),
                p95_ms: percentile(&times, 95.0),
                max_ms: *times.last().unwrap_or(&0.0),
                last_at_ms,
            }
        })
        .collect();
    summary.sort_by(|a, b| b.p95_ms.total_cmp(&a.p95_ms));
    let recent = all.into_iter().take(limit as usize).collect();
    let slowest = rows(pool, filter, Order::Slowest, limit).await?;
    Ok(Report { summary, slowest, recent })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn metric(id: &str, name: &str, ms: f64) -> Metric {
        serde_json::from_value(json!({"id": id, "name": name, "at_ms": 1_700_000_000_000i64, "total_ms": ms,
            "status": "ok", "stages": {"query": ms / 2.0}, "notes": {"rows": 3}})).unwrap()
    }

    #[tokio::test]
    async fn stores_dedupes_and_summarizes() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::db::check_state(&pool).await.unwrap();
        let first = insert(&pool, "dev", &[metric("a", "ui.calendar", 10.0), metric("b", "ui.calendar", 30.0)]).await.unwrap();
        assert_eq!(first, UploadResult { accepted: 2, duplicates: 0 });
        let retry = insert(&pool, "dev", &[metric("b", "ui.calendar", 30.0), metric("c", "native.logs", 5.0)]).await.unwrap();
        assert_eq!(retry, UploadResult { accepted: 1, duplicates: 1 });

        let all = report(&pool, &Filter::default()).await.unwrap();
        assert_eq!(all.summary.len(), 2);
        assert_eq!(all.summary[0].name, "ui.calendar");
        assert_eq!(all.summary[0].count, 2);
        assert_eq!(all.summary[0].max_ms, 30.0);
        assert_eq!(all.slowest[0].total_ms, 30.0);

        let prefix = report(&pool, &Filter { name: Some("native.*".into()), ..Default::default() }).await.unwrap();
        assert_eq!(prefix.summary.len(), 1);
        assert_eq!(prefix.summary[0].name, "native.logs");
    }

    #[test]
    fn rejects_bad_metrics() {
        assert!(validate(&metric("a", "x", 1.0)).is_ok());
        assert!(validate(&metric("", "x", 1.0)).is_err());
        assert!(validate(&metric("a", " ", 1.0)).is_err());
        assert!(validate(&metric("a", "x", -1.0)).is_err());
    }
}
