use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use std::{
    collections::{HashMap, HashSet},
    hash::Hash,
};

const MAX_CATEGORIES: usize = 2_000;
const MAX_CATEGORY_RULES: usize = 50_000;
const MAX_MANUAL_RULES: usize = 10_000;
const MAX_APP_GROUPS: usize = 5_000;
const MAX_SKIPPED_APPS: usize = 5_000;
const MAX_PATTERN_BYTES: usize = 2_000;
const FALLBACK_CATEGORY: &str = "Miscellaneous";

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SyncedCategory {
    pub name: String,
    #[serde(default)]
    pub parent_name: Option<String>,
    #[serde(default)]
    pub color: Option<String>,
    #[serde(default)]
    pub priority: i32,
    #[serde(default = "default_true")]
    pub regex_enabled: bool,
    #[serde(default = "default_true")]
    pub is_visible: bool,
    #[serde(default = "default_true")]
    pub in_stats: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SyncedCategoryRule {
    pub category_name: String,
    #[serde(default)]
    pub parent_name: Option<String>,
    pub regex: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SyncedManualRule {
    pub category_path: String,
    pub regex: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SyncedAppGroup {
    pub name: String,
    pub regex: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SyncedSettings {
    pub day_start_hour: i32,
    pub min_log_duration: i32,
    pub max_attach_distance: i32,
    pub lookahead_window: i32,
    pub min_timeblock_duration: i32,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct RulesPayload {
    #[serde(default)]
    pub categories: Vec<SyncedCategory>,
    #[serde(default)]
    pub category_rules: Vec<SyncedCategoryRule>,
    #[serde(default)]
    pub manual_rules: Vec<SyncedManualRule>,
    #[serde(default)]
    pub app_groups: Vec<SyncedAppGroup>,
    #[serde(default)]
    pub skipped_apps: Vec<String>,
    #[serde(default)]
    pub settings: Option<SyncedSettings>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub revision: i64,
    pub payload: RulesPayload,
}

#[derive(Debug, Deserialize)]
pub struct Update {
    pub operation_id: String,
    pub base_revision: i64,
    pub payload: RulesPayload,
}

fn is_valid_hex_color(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 7 && bytes[0] == b'#' && bytes[1..].iter().all(|b| b.is_ascii_hexdigit())
}

fn normalize_opt_trimmed(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

impl RulesPayload {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.categories.len() > MAX_CATEGORIES
            || self.category_rules.len() > MAX_CATEGORY_RULES
            || self.manual_rules.len() > MAX_MANUAL_RULES
            || self.app_groups.len() > MAX_APP_GROUPS
            || self.skipped_apps.len() > MAX_SKIPPED_APPS
        {
            return Err("rules payload exceeds size limit");
        }

        let mut top_level_names = HashSet::new();
        for cat in &self.categories {
            let name = cat.name.trim();
            if name.is_empty() || name.chars().count() > 200 {
                return Err("invalid category name");
            }
            if let Some(parent) = &cat.parent_name {
                let p = parent.trim();
                if p.is_empty() || p.chars().count() > 200 {
                    return Err("invalid parent category name");
                }
                if name == FALLBACK_CATEGORY {
                    return Err("Miscellaneous cannot be a subcategory");
                }
            } else {
                top_level_names.insert(name);
            }
            if let Some(color) = &cat.color {
                let trimmed = color.trim();
                if !trimmed.is_empty() && !is_valid_hex_color(trimmed) {
                    return Err("invalid category color");
                }
            }
        }
        for cat in &self.categories {
            if let Some(parent) = &cat.parent_name {
                if !top_level_names.contains(parent.trim()) {
                    return Err("subcategory parent category does not exist");
                }
            }
        }

        for rule in &self.category_rules {
            let cat_name = rule.category_name.trim();
            if cat_name.is_empty() || cat_name.chars().count() > 200 {
                return Err("invalid category rule target");
            }
            if let Some(parent) = &rule.parent_name {
                let p = parent.trim();
                if p.is_empty() || p.chars().count() > 200 {
                    return Err("invalid category rule parent");
                }
            }
            if !is_compatible_pattern(&rule.regex) {
                return Err("invalid category rule pattern");
            }
        }

        for rule in &self.manual_rules {
            let path = rule.category_path.trim();
            if path.is_empty() || path.chars().count() > 250 {
                return Err("invalid manual rule category path");
            }
            if !is_compatible_pattern(&rule.regex) {
                return Err("invalid manual rule pattern");
            }
        }

        for group in &self.app_groups {
            let name = group.name.trim();
            if name.is_empty() || name.chars().count() > 200 {
                return Err("invalid app group name");
            }
            if !is_compatible_pattern(&group.regex) {
                return Err("invalid app group pattern");
            }
        }

        for pattern in &self.skipped_apps {
            if !is_compatible_pattern(pattern) {
                return Err("invalid skipped app pattern");
            }
        }

        if let Some(settings) = &self.settings {
            if !(0..=23).contains(&settings.day_start_hour)
                || !(1..=86_400).contains(&settings.min_log_duration)
                || !(0..=86_400).contains(&settings.max_attach_distance)
                || !(0..=86_400).contains(&settings.lookahead_window)
                || !(1..=86_400).contains(&settings.min_timeblock_duration)
            {
                return Err("invalid grouping settings");
            }
        }

        Ok(())
    }

    pub fn normalize(&mut self) {
        let mut seen_cats = HashSet::new();
        let mut cleaned_cats = Vec::with_capacity(self.categories.len());
        for mut cat in std::mem::take(&mut self.categories) {
            cat.name = cat.name.trim().to_owned();
            cat.parent_name = normalize_opt_trimmed(cat.parent_name.as_deref());
            cat.color = normalize_opt_trimmed(cat.color.as_deref()).map(|c| c.to_ascii_lowercase());
            if cat.name.is_empty() {
                continue;
            }
            if cat.name == FALLBACK_CATEGORY && cat.parent_name.is_some() {
                continue;
            }
            if cat.name == FALLBACK_CATEGORY && cat.parent_name.is_none() {
                cat.priority = 0;
            }
            if seen_cats.insert((cat.parent_name.clone(), cat.name.clone())) {
                cleaned_cats.push(cat);
            }
        }
        if !cleaned_cats.is_empty()
            && !cleaned_cats
                .iter()
                .any(|c| c.parent_name.is_none() && c.name == FALLBACK_CATEGORY)
        {
            cleaned_cats.push(SyncedCategory {
                name: FALLBACK_CATEGORY.to_owned(),
                parent_name: None,
                color: Some("#9c9c9c".to_owned()),
                priority: 0,
                regex_enabled: true,
                is_visible: true,
                in_stats: true,
            });
        }
        let top_level: HashSet<String> = cleaned_cats
            .iter()
            .filter(|c| c.parent_name.is_none())
            .map(|c| c.name.clone())
            .collect();
        cleaned_cats.retain(|c| {
            c.parent_name
                .as_ref()
                .is_none_or(|parent| top_level.contains(parent))
        });
        cleaned_cats.sort_by(|a, b| {
            (
                a.parent_name.is_some(),
                a.parent_name.as_deref().unwrap_or(""),
                a.name.as_str(),
            )
                .cmp(&(
                    b.parent_name.is_some(),
                    b.parent_name.as_deref().unwrap_or(""),
                    b.name.as_str(),
                ))
        });
        let valid_cats: HashSet<(Option<String>, String)> = cleaned_cats
            .iter()
            .map(|c| (c.parent_name.clone(), c.name.clone()))
            .collect();
        self.categories = cleaned_cats;

        let mut seen_rules = HashSet::new();
        let mut cleaned_rules = Vec::with_capacity(self.category_rules.len());
        for mut rule in std::mem::take(&mut self.category_rules) {
            rule.category_name = rule.category_name.trim().to_owned();
            rule.parent_name = normalize_opt_trimmed(rule.parent_name.as_deref());
            // Intentionally preserve regex whitespace (e.g. " - PDF").
            if rule.regex.trim().is_empty() {
                continue;
            }
            let key = (
                rule.parent_name.clone(),
                rule.category_name.clone(),
                rule.regex.clone(),
            );
            if valid_cats.contains(&(rule.parent_name.clone(), rule.category_name.clone()))
                && seen_rules.insert(key)
            {
                cleaned_rules.push(rule);
            }
        }
        if !self.categories.is_empty()
            && !cleaned_rules.iter().any(|r| {
                r.parent_name.is_none() && r.category_name == FALLBACK_CATEGORY && r.regex == ".*"
            })
        {
            cleaned_rules.push(SyncedCategoryRule {
                category_name: FALLBACK_CATEGORY.to_owned(),
                parent_name: None,
                regex: ".*".to_owned(),
            });
        }
        // Both clients use the snapshot order to break ties between matching rules.
        self.category_rules = cleaned_rules;

        let mut seen_manual = HashSet::new();
        let mut cleaned_manual = Vec::with_capacity(self.manual_rules.len());
        for mut rule in std::mem::take(&mut self.manual_rules) {
            rule.category_path = rule.category_path.trim().to_owned();
            if rule.category_path.is_empty() || rule.regex.trim().is_empty() {
                continue;
            }
            if seen_manual.insert((rule.category_path.clone(), rule.regex.clone())) {
                cleaned_manual.push(rule);
            }
        }
        self.manual_rules = cleaned_manual;

        let mut seen_groups = HashSet::new();
        let mut cleaned_groups = Vec::with_capacity(self.app_groups.len());
        for mut group in std::mem::take(&mut self.app_groups) {
            group.name = group.name.trim().to_owned();
            if group.name.is_empty() || group.regex.trim().is_empty() {
                continue;
            }
            if seen_groups.insert(group.regex.clone()) {
                cleaned_groups.push(group);
            }
        }
        self.app_groups = cleaned_groups;

        let mut seen_skipped = HashSet::new();
        let mut cleaned_skipped = Vec::with_capacity(self.skipped_apps.len());
        for pattern in std::mem::take(&mut self.skipped_apps) {
            if pattern.trim().is_empty() {
                continue;
            }
            if seen_skipped.insert(pattern.clone()) {
                cleaned_skipped.push(pattern);
            }
        }
        cleaned_skipped.sort();
        self.skipped_apps = cleaned_skipped;
    }
}

fn is_compatible_pattern(pattern: &str) -> bool {
    !pattern.trim().is_empty()
        && pattern.len() <= MAX_PATTERN_BYTES
        && regex::Regex::new(pattern).is_ok()
}

fn merge_rows<T: Clone + Eq, K: Eq + Hash>(
    base: &[T],
    current: &[T],
    incoming: &[T],
    key: impl Fn(&T) -> K,
) -> Vec<T> {
    if current == base {
        return incoming.to_vec();
    }
    let base_rows: HashMap<_, _> = base.iter().map(|row| (key(row), row)).collect();
    let incoming_rows: HashMap<_, _> = incoming.iter().map(|row| (key(row), row)).collect();
    let mut merged = Vec::new();
    for row in current {
        let id = key(row);
        if base_rows.get(&id).copied() == Some(row) {
            // This row is unchanged on the server. Accept the incoming edit or deletion.
            merged.extend(incoming_rows.get(&id).map(|row| (*row).clone()));
        } else {
            merged.push(row.clone());
        }
    }
    let current_keys: HashSet<_> = current.iter().map(&key).collect();
    // An item missing from the server but present in the base was deleted.
    merged.extend(
        incoming
            .iter()
            .filter(|row| {
                let id = key(row);
                !current_keys.contains(&id) && !base_rows.contains_key(&id)
            })
            .cloned(),
    );
    merged
}

fn merge(base: &RulesPayload, current: &RulesPayload, incoming: &RulesPayload) -> RulesPayload {
    let mut merged = RulesPayload {
        categories: merge_rows(
            &base.categories,
            &current.categories,
            &incoming.categories,
            |row| (row.parent_name.clone(), row.name.clone()),
        ),
        category_rules: merge_rows(
            &base.category_rules,
            &current.category_rules,
            &incoming.category_rules,
            |row| {
                (
                    row.parent_name.clone(),
                    row.category_name.clone(),
                    row.regex.clone(),
                )
            },
        ),
        manual_rules: merge_rows(
            &base.manual_rules,
            &current.manual_rules,
            &incoming.manual_rules,
            |row| (row.category_path.clone(), row.regex.clone()),
        ),
        app_groups: merge_rows(
            &base.app_groups,
            &current.app_groups,
            &incoming.app_groups,
            |row| row.regex.clone(),
        ),
        skipped_apps: merge_rows(
            &base.skipped_apps,
            &current.skipped_apps,
            &incoming.skipped_apps,
            String::clone,
        ),
        settings: merge_settings(&base.settings, &current.settings, &incoming.settings),
    };
    merged.normalize();
    merged
}

fn merge_settings(
    base: &Option<SyncedSettings>,
    current: &Option<SyncedSettings>,
    incoming: &Option<SyncedSettings>,
) -> Option<SyncedSettings> {
    if current == base {
        return incoming.clone();
    }
    let (Some(base), Some(current), Some(incoming)) = (base, current, incoming) else {
        return current.clone();
    };
    let pick = |base, current, incoming| if current == base { incoming } else { current };
    Some(SyncedSettings {
        day_start_hour: pick(
            base.day_start_hour,
            current.day_start_hour,
            incoming.day_start_hour,
        ),
        min_log_duration: pick(
            base.min_log_duration,
            current.min_log_duration,
            incoming.min_log_duration,
        ),
        max_attach_distance: pick(
            base.max_attach_distance,
            current.max_attach_distance,
            incoming.max_attach_distance,
        ),
        lookahead_window: pick(
            base.lookahead_window,
            current.lookahead_window,
            incoming.lookahead_window,
        ),
        min_timeblock_duration: pick(
            base.min_timeblock_duration,
            current.min_timeblock_duration,
            incoming.min_timeblock_duration,
        ),
    })
}

pub async fn ensure_schema(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS rules_revisions (
            revision INTEGER PRIMARY KEY AUTOINCREMENT,
            payload_json TEXT NOT NULL,
            device_uuid TEXT NOT NULL,
            operation_id TEXT NOT NULL,
            UNIQUE(device_uuid, operation_id)
        )",
    )
    .execute(pool)
    .await?;
    Ok(())
}

async fn read_latest(conn: &mut sqlx::SqliteConnection) -> Result<Snapshot, sqlx::Error> {
    let row: Option<(i64, String)> = sqlx::query_as(
        "SELECT revision, payload_json FROM rules_revisions ORDER BY revision DESC LIMIT 1",
    )
    .fetch_optional(&mut *conn)
    .await?;
    match row {
        Some((revision, raw)) => {
            let mut payload: RulesPayload =
                serde_json::from_str(&raw).map_err(|e| sqlx::Error::Decode(Box::new(e)))?;
            payload.normalize();
            Ok(Snapshot { revision, payload })
        }
        None => Ok(Snapshot {
            revision: 0,
            payload: RulesPayload::default(),
        }),
    }
}

pub async fn current(pool: &SqlitePool) -> Result<Snapshot, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    read_latest(&mut conn).await
}

pub async fn update(
    pool: &SqlitePool,
    device: &str,
    mut update: Update,
) -> Result<Snapshot, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let current = read_latest(&mut tx).await?;
    let replay: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM rules_revisions WHERE device_uuid = ? AND operation_id = ?)",
    )
    .bind(device)
    .bind(&update.operation_id)
    .fetch_one(&mut *tx)
    .await?;
    if replay {
        tx.commit().await?;
        return Ok(current);
    }

    update.payload.normalize();
    let next_payload = if update.base_revision == current.revision {
        update.payload
    } else {
        let base = if update.base_revision == 0 {
            RulesPayload::default()
        } else {
            let raw: String =
                sqlx::query_scalar("SELECT payload_json FROM rules_revisions WHERE revision = ?")
                    .bind(update.base_revision)
                    .fetch_one(&mut *tx)
                    .await?;
            let mut base: RulesPayload =
                serde_json::from_str(&raw).map_err(|e| sqlx::Error::Decode(Box::new(e)))?;
            base.normalize();
            base
        };
        merge(&base, &current.payload, &update.payload)
    };
    let payload_json =
        serde_json::to_string(&next_payload).map_err(|e| sqlx::Error::Encode(Box::new(e)))?;
    let revision = sqlx::query(
        "INSERT INTO rules_revisions(payload_json, device_uuid, operation_id) VALUES (?, ?, ?)",
    )
    .bind(&payload_json)
    .bind(device)
    .bind(update.operation_id)
    .execute(&mut *tx)
    .await?
    .last_insert_rowid();
    tx.commit().await?;
    Ok(Snapshot {
        revision,
        payload: next_payload,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn pool() -> SqlitePool {
        let p = SqlitePool::connect("sqlite::memory:").await.unwrap();
        ensure_schema(&p).await.unwrap();
        p
    }

    fn cat(name: &str, parent_name: Option<&str>, priority: i32) -> SyncedCategory {
        SyncedCategory {
            name: name.into(),
            parent_name: parent_name.map(str::to_owned),
            color: Some("#112233".into()),
            priority,
            regex_enabled: true,
            is_visible: true,
            in_stats: true,
        }
    }

    fn rule(category_name: &str, parent_name: Option<&str>, regex: &str) -> SyncedCategoryRule {
        SyncedCategoryRule {
            category_name: category_name.into(),
            parent_name: parent_name.map(str::to_owned),
            regex: regex.into(),
        }
    }

    #[tokio::test]
    async fn fast_forward_replay_and_conflict_merge_behave_correctly() {
        let p = pool().await;
        let initial = current(&p).await.unwrap();
        assert_eq!(initial.revision, 0);
        assert!(initial.payload.categories.is_empty());

        let mut desktop_payload = RulesPayload {
            categories: vec![
                cat("Miscellaneous", None, 99),
                cat("Coding", None, 400),
                cat("Rust", Some("Coding"), 100),
            ],
            category_rules: vec![
                rule("Coding", None, "Visual Studio Code"),
                rule("Rust", Some("Coding"), "cargo"),
                rule("Coding", None, " - PDF"),
            ],
            manual_rules: vec![SyncedManualRule {
                category_path: "Work › Client".into(),
                regex: "invoice".into(),
            }],
            app_groups: vec![SyncedAppGroup {
                name: "YouTube".into(),
                regex: "(?i)youtube".into(),
            }],
            skipped_apps: vec!["^Search$".into()],
            settings: Some(SyncedSettings {
                day_start_hour: 5,
                min_log_duration: 2,
                max_attach_distance: 300,
                lookahead_window: 450,
                min_timeblock_duration: 180,
            }),
        };

        let rev1 = update(
            &p,
            "desktop",
            Update {
                operation_id: "op-1".into(),
                base_revision: 0,
                payload: desktop_payload.clone(),
            },
        )
        .await
        .unwrap();
        assert_eq!(rev1.revision, 1);
        // Intentional leading space preserved and Miscellaneous priority forced to 0.
        assert!(
            rev1.payload
                .category_rules
                .iter()
                .any(|r| r.regex == " - PDF")
        );
        assert!(
            rev1.payload
                .category_rules
                .iter()
                .any(|r| r.category_name == "Miscellaneous" && r.regex == ".*")
        );
        assert_eq!(
            rev1.payload
                .categories
                .iter()
                .find(|c| c.name == "Miscellaneous")
                .unwrap()
                .priority,
            0
        );

        // Concurrent stale base_revision=0 from phone merges both sides cleanly.
        let phone_payload = RulesPayload {
            categories: vec![cat("Gaming", None, 500)],
            category_rules: vec![rule("Gaming", None, "Steam")],
            skipped_apps: vec!["^Task View$".into()],
            ..Default::default()
        };
        let rev2 = update(
            &p,
            "phone",
            Update {
                operation_id: "op-1".into(),
                base_revision: 0,
                payload: phone_payload.clone(),
            },
        )
        .await
        .unwrap();
        assert_eq!(rev2.revision, 2);
        assert!(rev2.payload.categories.iter().any(|c| c.name == "Coding"));
        assert!(rev2.payload.categories.iter().any(|c| c.name == "Gaming"));
        assert!(
            rev2.payload
                .categories
                .iter()
                .any(|c| c.name == "Rust" && c.parent_name.as_deref() == Some("Coding"))
        );
        assert_eq!(rev2.payload.skipped_apps, vec!["^Search$", "^Task View$"]);

        // Replay of the exact same (device, operation_id) is idempotent.
        let replay = update(
            &p,
            "phone",
            Update {
                operation_id: "op-1".into(),
                base_revision: 0,
                payload: phone_payload,
            },
        )
        .await
        .unwrap();
        assert_eq!(replay, rev2);

        // Fast-forward at current revision applies deletions cleanly.
        desktop_payload.skipped_apps.clear();
        let rev3 = update(
            &p,
            "desktop",
            Update {
                operation_id: "op-2".into(),
                base_revision: rev2.revision,
                payload: desktop_payload,
            },
        )
        .await
        .unwrap();
        assert_eq!(rev3.revision, 3);
        assert!(rev3.payload.skipped_apps.is_empty());
        assert!(!rev3.payload.categories.iter().any(|c| c.name == "Gaming"));
    }

    #[test]
    fn validation_rejects_bad_inputs() {
        let mut p = RulesPayload::default();
        assert!(p.validate().is_ok());

        p.categories.push(cat("Sub", Some("MissingParent"), 10));
        assert!(p.validate().is_err());

        p.categories = vec![
            cat("Coding", None, 10),
            cat("Miscellaneous", Some("Coding"), 0),
        ];
        assert!(p.validate().is_err());

        p.categories = vec![SyncedCategory {
            color: Some("red".into()),
            ..cat("Coding", None, 10)
        }];
        assert!(p.validate().is_err());

        p.categories = vec![cat("Coding", None, 10)];
        p.category_rules = vec![rule("Coding", None, "   ")];
        assert!(p.validate().is_err());

        p.category_rules.clear();
        p.settings = Some(SyncedSettings {
            day_start_hour: 24,
            min_log_duration: 1,
            max_attach_distance: 0,
            lookahead_window: 0,
            min_timeblock_duration: 1,
        });
        assert!(p.validate().is_err());
    }
}
