use std::time::Duration;

use gridforge_domain::{DeviceState, NewEvent, OrgScope};
use sea_orm::DatabaseConnection;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;

use crate::device;
use crate::error::StoreError;
use crate::events::{self, RecentEvent};
use crate::migrations::MIGRATOR;

const SERVE_MAX_CONNECTIONS: u32 = 5;
const SERVE_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(2);
const MIGRATE_MAX_CONNECTIONS: u32 = 1;

#[derive(Clone)]
pub struct Db {
    pool: PgPool,
    orm: DatabaseConnection,
}

impl Db {
    pub fn from_pool(pool: PgPool) -> Self {
        let orm = DatabaseConnection::from(pool.clone());
        Self { pool, orm }
    }

    pub async fn lazy(database_url: &str) -> Result<Self, StoreError> {
        let pool = PgPoolOptions::new()
            .max_connections(SERVE_MAX_CONNECTIONS)
            .acquire_timeout(SERVE_ACQUIRE_TIMEOUT)
            .connect_lazy(database_url)
            .map_err(StoreError::Connect)?;

        Ok(Self::from_pool(pool))
    }

    pub async fn connect(database_url: &str) -> Result<Self, StoreError> {
        let pool = PgPoolOptions::new()
            .max_connections(MIGRATE_MAX_CONNECTIONS)
            .connect(database_url)
            .await?;

        Ok(Self::from_pool(pool))
    }

    pub async fn migrate(&self) -> Result<(), StoreError> {
        MIGRATOR.run(&self.pool).await?;
        Ok(())
    }

    pub async fn close(&self) {
        self.pool.close().await;
    }

    pub async fn probe(&self) -> bool {
        sqlx::query_scalar::<_, i32>("SELECT 1")
            .fetch_one(&self.pool)
            .await
            .is_ok()
    }

    pub async fn insert_event(&self, org: OrgScope, event: &NewEvent) -> Result<(), StoreError> {
        events::insert_event(&self.orm, org, event).await
    }

    pub async fn upsert_device_state(
        &self,
        org: OrgScope,
        state: &DeviceState,
    ) -> Result<(), StoreError> {
        device::upsert_device_state(&self.pool, org, state).await
    }

    pub async fn device_states(
        &self,
        org: OrgScope,
        limit: i64,
    ) -> Result<Vec<device::DeviceStateRow>, StoreError> {
        device::device_states(&self.pool, org, limit).await
    }

    pub async fn device_staleness(
        &self,
        org: OrgScope,
        stale_after_seconds: i64,
    ) -> Result<(Option<f64>, i64), StoreError> {
        device::device_staleness(&self.pool, org, stale_after_seconds).await
    }

    pub async fn recent_events(
        &self,
        org: OrgScope,
        limit: i64,
    ) -> Result<Vec<RecentEvent>, StoreError> {
        events::recent_events(&self.pool, org, limit).await
    }

    pub async fn insert_events_batch(
        &self,
        org: OrgScope,
        events: &[NewEvent],
    ) -> Result<(), StoreError> {
        events::insert_events_batch(&self.pool, org, events).await
    }

    pub async fn gap_report(
        &self,
        org: OrgScope,
    ) -> Result<Vec<crate::gaps::GapReport>, StoreError> {
        crate::gaps::gap_report(&self.pool, org).await
    }

    pub async fn maintain_partitions(
        &self,
        now: chrono::DateTime<chrono::Utc>,
        retention_months: i32,
        future_partitions: u32,
        legacy_grace_months: i32,
    ) -> Result<crate::partitions::PartitionReport, StoreError> {
        crate::partitions::maintain_partitions(
            &self.pool,
            now,
            retention_months,
            future_partitions,
            legacy_grace_months,
        )
        .await
    }

    pub async fn future_partition_count(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<i64, StoreError> {
        crate::partitions::future_partition_count(&self.pool, now).await
    }

    pub async fn device_history(
        &self,
        org: OrgScope,
        device_id: &str,
        limit: i64,
    ) -> Result<Vec<crate::history::DeviceHistoryRow>, StoreError> {
        crate::history::device_history(&self.pool, org, device_id, limit).await
    }

    pub async fn device_exists(&self, org: OrgScope, device_id: &str) -> Result<bool, StoreError> {
        crate::history::device_exists(&self.pool, org, device_id).await
    }
}
