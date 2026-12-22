#![cfg(feature = "db-tests")]

use sqlx::PgPool;

#[sqlx::test(migrator = "gridforge_store::migrations::MIGRATOR")]
async fn migration_fresh_database_creates_schema(pool: PgPool) {
    let table: Option<String> = sqlx::query_scalar("select to_regclass('public.events')::text")
        .fetch_one(&pool)
        .await
        .expect("query events table");
    assert_eq!(table.as_deref(), Some("events"));

    let index: Option<String> =
        sqlx::query_scalar("select to_regclass('public.events_recent_idx')::text")
            .fetch_one(&pool)
            .await
            .expect("query events index");
    assert_eq!(index.as_deref(), Some("events_recent_idx"));

    let check: Option<String> = sqlx::query_scalar(
        "select conname from pg_constraint
         where conrelid = 'events'::regclass
           and conname = 'events_payload_size_matches'",
    )
    .fetch_optional(&pool)
    .await
    .expect("query payload check");
    assert_eq!(check.as_deref(), Some("events_payload_size_matches"));
}

#[sqlx::test(migrator = "gridforge_store::migrations::MIGRATOR")]
async fn migration_is_idempotent(pool: PgPool) {
    gridforge_store::migrations::MIGRATOR
        .run(&pool)
        .await
        .expect("second migration run");
}

#[sqlx::test(migrator = "gridforge_store::migrations::MIGRATOR")]
async fn events_table_has_org_id(pool: PgPool) {
    let column: Option<(String, String)> = sqlx::query_as(
        "select data_type, is_nullable
         from information_schema.columns
         where table_schema = 'public'
           and table_name = 'events'
           and column_name = 'org_id'",
    )
    .fetch_optional(&pool)
    .await
    .expect("query org_id column");

    assert_eq!(column, Some(("uuid".to_owned(), "NO".to_owned())));
}

#[sqlx::test(migrator = "gridforge_store::migrations::MIGRATOR")]
async fn migration_down_drops_events(pool: PgPool) {
    gridforge_store::migrations::MIGRATOR
        .undo(&pool, 0)
        .await
        .expect("revert migrations");

    let table: Option<String> = sqlx::query_scalar("select to_regclass('public.events')::text")
        .fetch_one(&pool)
        .await
        .expect("query events table");
    assert_eq!(table, None);
}

#[sqlx::test(migrator = "gridforge_store::migrations::MIGRATOR")]
async fn device_state_upsert_is_idempotent(pool: PgPool) {
    use chrono::Utc;
    use gridforge_domain::{DeviceState, OrgScope};
    use uuid::Uuid;

    let org = OrgScope::new(Uuid::now_v7());
    let first = DeviceState {
        device_id: "dev-1".to_owned(),
        power: Some(1500.5),
        state_of_charge: Some(80.0),
        voltage: Some(230.1),
        boot_count: 3,
        seq: 42,
        last_seen_ts: Utc::now(),
        last_sent_seq: 42,
    };
    let second = DeviceState {
        device_id: first.device_id.clone(),
        power: Some(1400.0),
        state_of_charge: None,
        voltage: None,
        boot_count: 3,
        seq: 43,
        last_seen_ts: Utc::now(),
        last_sent_seq: 40,
    };

    let db = gridforge_store::Db::from_pool(pool.clone());
    db.upsert_device_state(org, &first)
        .await
        .expect("first upsert");
    db.upsert_device_state(org, &second)
        .await
        .expect("second upsert");

    let row: Option<(Option<f64>, Option<f64>, Option<f64>, i64, i64, Option<i64>)> =
        sqlx::query_as(
            "select power, state_of_charge, voltage, boot_count, seq, last_sent_seq \
         from device_state where org_id = $1 and device_id = 'dev-1'",
        )
        .bind(org.get())
        .fetch_optional(&pool)
        .await
        .expect("query device_state");

    assert_eq!(row, Some((Some(1400.0), None, None, 3, 43, Some(42))));

    let count: i64 = sqlx::query_scalar("select count(*) from device_state")
        .fetch_one(&pool)
        .await
        .expect("count device_state");
    assert_eq!(count, 1);
}

#[sqlx::test(migrator = "gridforge_store::migrations::MIGRATOR")]
async fn device_staleness_decodes_age_and_count(pool: PgPool) {
    use chrono::{Duration, Utc};
    use gridforge_domain::{DeviceState, OrgScope, STALE_AFTER_SECONDS};
    use uuid::Uuid;

    let org = OrgScope::new(Uuid::now_v7());
    let db = gridforge_store::Db::from_pool(pool.clone());

    let empty = db
        .device_staleness(org, STALE_AFTER_SECONDS)
        .await
        .expect("empty staleness");
    assert_eq!(empty, (None, 0));

    let state = DeviceState {
        device_id: "stale-1".to_owned(),
        power: None,
        state_of_charge: None,
        voltage: None,
        boot_count: 1,
        seq: 1,
        last_seen_ts: Utc::now() - Duration::seconds(240),
        last_sent_seq: 0,
    };
    db.upsert_device_state(org, &state)
        .await
        .expect("upsert stale device");

    let (age, stale) = db
        .device_staleness(org, STALE_AFTER_SECONDS)
        .await
        .expect("staleness");
    let age = age.expect("age present after upsert");
    assert!(age >= 240.0, "age {age} below the inserted 240 seconds");
    assert_eq!(stale, 1);
}
