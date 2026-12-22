use chrono::{DateTime, Datelike, Utc};
use sqlx::PgPool;

use crate::error::StoreError;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PartitionReport {
    pub created: Vec<String>,
    pub dropped: Vec<String>,
    pub purged: Vec<String>,
    pub future_partitions: i64,
}

fn add_months(year: i32, month: u32, delta: i32) -> (i32, u32) {
    let total = year * 12 + (month as i32 - 1) + delta;
    (total.div_euclid(12), (total.rem_euclid(12) + 1) as u32)
}

fn month_index(year: i32, month: u32) -> i32 {
    year * 12 + month as i32 - 1
}

pub fn month_name(year: i32, month: u32) -> String {
    format!("events_{year:04}_{month:02}")
}

pub fn partition_bounds(year: i32, month: u32) -> (String, String) {
    let (next_year, next_month) = add_months(year, month, 1);
    (
        format!("{year:04}-{month:02}-01"),
        format!("{next_year:04}-{next_month:02}-01"),
    )
}

pub fn parse_month(name: &str) -> Option<(i32, u32)> {
    let suffix = name.strip_prefix("events_")?;
    let (year, month) = suffix.split_once('_')?;
    let year = year.parse().ok()?;
    let month = month.parse().ok()?;
    if (1..=12).contains(&month) {
        Some((year, month))
    } else {
        None
    }
}

pub fn create_month_names(now: DateTime<Utc>, future_partitions: u32) -> Vec<String> {
    let mut names = Vec::with_capacity(future_partitions as usize + 1);
    for offset in 0..=future_partitions as i32 {
        let (year, month) = add_months(now.year(), now.month(), offset);
        names.push(month_name(year, month));
    }
    names
}

pub fn expired_partition_names(
    existing: &[String],
    now: DateTime<Utc>,
    retention_months: i32,
) -> Vec<String> {
    let keep = retention_months.max(1);
    let (year, month) = add_months(now.year(), now.month(), -(keep - 1));
    let earliest = month_index(year, month);
    existing
        .iter()
        .filter(|name| match parse_month(name) {
            Some((year, month)) => month_index(year, month) < earliest,
            None => false,
        })
        .cloned()
        .collect()
}

pub fn count_future_partitions(existing: &[String], now: DateTime<Utc>) -> i64 {
    let current = month_index(now.year(), now.month());
    existing
        .iter()
        .filter(|name| match parse_month(name) {
            Some((year, month)) => month_index(year, month) > current,
            None => false,
        })
        .count() as i64
}

async fn list_partition_names(pool: &PgPool) -> Result<Vec<String>, StoreError> {
    let rows: Vec<(String,)> = sqlx::query_as(
        r#"
        SELECT child.relname
        FROM pg_inherits
        JOIN pg_class parent ON parent.oid = pg_inherits.inhparent
        JOIN pg_class child ON child.oid = pg_inherits.inhrelid
        WHERE parent.relname = 'events'
        ORDER BY child.relname
        "#,
    )
    .fetch_all(pool)
    .await
    .map_err(StoreError::Query)?;
    Ok(rows.into_iter().map(|(name,)| name).collect())
}

pub async fn future_partition_count(pool: &PgPool, now: DateTime<Utc>) -> Result<i64, StoreError> {
    let existing = list_partition_names(pool).await?;
    Ok(count_future_partitions(&existing, now))
}

pub async fn maintain_partitions(
    pool: &PgPool,
    now: DateTime<Utc>,
    retention_months: i32,
    future_partitions: u32,
    legacy_grace_months: i32,
) -> Result<PartitionReport, StoreError> {
    let existing = list_partition_names(pool).await?;

    let mut created = Vec::new();
    for name in create_month_names(now, future_partitions) {
        if existing.contains(&name) {
            continue;
        }
        let Some((year, month)) = parse_month(&name) else {
            continue;
        };
        let (from, to) = partition_bounds(year, month);
        let sql = format!(
            "CREATE TABLE IF NOT EXISTS {name} PARTITION OF events \
             FOR VALUES FROM ('{from}') TO ('{to}')"
        );
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .execute(pool)
            .await
            .map_err(StoreError::Query)?;
        created.push(name);
    }

    let mut dropped = Vec::new();
    for name in expired_partition_names(&existing, now, retention_months) {
        let detach = format!("ALTER TABLE events DETACH PARTITION {name} CONCURRENTLY");
        sqlx::query(sqlx::AssertSqlSafe(detach))
            .execute(pool)
            .await
            .map_err(StoreError::Query)?;
        let legacy = name.replacen("events_", "events_legacy_", 1);
        let rename = format!("ALTER TABLE {name} RENAME TO {legacy}");
        sqlx::query(sqlx::AssertSqlSafe(rename))
            .execute(pool)
            .await
            .map_err(StoreError::Query)?;
        dropped.push(name);
    }

    let legacy_existing = list_legacy_partition_names(pool).await?;
    let mut purged = Vec::new();
    for name in legacy_partition_names_to_drop(&legacy_existing, now, legacy_grace_months) {
        let drop_sql = format!("DROP TABLE IF EXISTS {name}");
        sqlx::query(sqlx::AssertSqlSafe(drop_sql))
            .execute(pool)
            .await
            .map_err(StoreError::Query)?;
        purged.push(name);
    }

    let existing = list_partition_names(pool).await?;
    Ok(PartitionReport {
        created,
        dropped,
        purged,
        future_partitions: count_future_partitions(&existing, now),
    })
}

fn parse_legacy_month(name: &str) -> Option<(i32, u32)> {
    let suffix = name.strip_prefix("events_legacy_")?;
    parse_month(&format!("events_{suffix}"))
}

pub fn legacy_partition_names_to_drop(
    legacy: &[String],
    now: DateTime<Utc>,
    grace_months: i32,
) -> Vec<String> {
    let (cutoff_year, cutoff_month) = add_months(now.year(), now.month(), -grace_months.max(0));
    let cutoff = month_index(cutoff_year, cutoff_month);
    legacy
        .iter()
        .filter(|name| match parse_legacy_month(name) {
            Some((year, month)) => month_index(year, month) < cutoff,
            None => false,
        })
        .cloned()
        .collect()
}

async fn list_legacy_partition_names(pool: &PgPool) -> Result<Vec<String>, StoreError> {
    sqlx::query_scalar::<_, String>(
        "SELECT c.relname \
         FROM pg_class c \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE c.relkind = 'r' AND c.relname LIKE 'events_legacy_%' \
         ORDER BY c.relname",
    )
    .fetch_all(pool)
    .await
    .map_err(StoreError::Query)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(year: i32, month: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(year, month, 15, 0, 0, 0).unwrap()
    }

    #[test]
    fn month_names_round_trip() {
        assert_eq!(month_name(2027, 1), "events_2027_01");
        assert_eq!(parse_month("events_2027_01"), Some((2027, 1)));
        assert_eq!(parse_month("events_default"), None);
        assert_eq!(parse_month("events_2027_13"), None);
    }

    #[test]
    fn bounds_cross_year_boundaries() {
        assert_eq!(
            partition_bounds(2026, 12),
            ("2026-12-01".to_string(), "2027-01-01".to_string())
        );
    }

    #[test]
    fn creates_current_and_future_months() {
        let names = create_month_names(at(2026, 12), 3);
        assert_eq!(
            names,
            vec![
                "events_2026_12",
                "events_2027_01",
                "events_2027_02",
                "events_2027_03"
            ]
        );
    }

    #[test]
    fn expired_keeps_the_retention_window() {
        let existing: Vec<String> = [
            "events_2026_01",
            "events_2026_06",
            "events_2026_11",
            "events_2026_12",
            "events_2027_01",
        ]
        .iter()
        .map(|name| name.to_string())
        .collect();
        assert_eq!(
            expired_partition_names(&existing, at(2026, 12), 3),
            vec!["events_2026_01".to_string(), "events_2026_06".to_string()]
        );
        assert_eq!(
            expired_partition_names(&existing, at(2026, 12), 1),
            vec![
                "events_2026_01".to_string(),
                "events_2026_06".to_string(),
                "events_2026_11".to_string()
            ]
        );
    }

    #[test]
    fn counts_only_future_partitions() {
        let existing: Vec<String> = ["events_2026_11", "events_2026_12", "events_2027_01"]
            .iter()
            .map(|name| name.to_string())
            .collect();
        assert_eq!(count_future_partitions(&existing, at(2026, 12)), 1);
    }

    #[test]
    fn legacy_drop_respects_grace_window() {
        let legacy: Vec<String> = [
            "events_legacy_2026_09",
            "events_legacy_2026_10",
            "events_legacy_2026_11",
        ]
        .iter()
        .map(|name| name.to_string())
        .collect();
        assert_eq!(
            legacy_partition_names_to_drop(&legacy, at(2026, 12), 1),
            vec![
                "events_legacy_2026_09".to_string(),
                "events_legacy_2026_10".to_string()
            ]
        );
        assert_eq!(
            legacy_partition_names_to_drop(&legacy, at(2026, 12), 0),
            vec![
                "events_legacy_2026_09".to_string(),
                "events_legacy_2026_10".to_string(),
                "events_legacy_2026_11".to_string()
            ]
        );
    }
}
