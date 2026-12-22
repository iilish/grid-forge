use gridforge_domain::OrgScope;
use sqlx::PgPool;

use crate::error::StoreError;

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct GapReport {
    pub device_id: String,
    pub boot_count: i64,
    pub missing: i64,
    pub tail: i64,
}

pub async fn gap_report(pool: &PgPool, org: OrgScope) -> Result<Vec<GapReport>, StoreError> {
    sqlx::query_as::<_, GapReport>(
        r#"
        SELECT
            events.device_id,
            events.boot_count,
            (MAX(events.seq) - MIN(events.seq) + 1) - COUNT(DISTINCT events.seq) AS missing,
            GREATEST(COALESCE(device_state.last_sent_seq, 0) - MAX(events.seq), 0) AS tail
        FROM events
        LEFT JOIN device_state
            ON device_state.org_id = events.org_id
            AND device_state.device_id = events.device_id
        WHERE events.org_id = $1
        GROUP BY events.device_id, events.boot_count, device_state.last_sent_seq
        ORDER BY events.device_id, events.boot_count
        "#,
    )
    .bind(org.get())
    .fetch_all(pool)
    .await
    .map_err(StoreError::Query)
}
