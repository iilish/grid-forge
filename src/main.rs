use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::net::TcpListener;
use tracing::info;
use tracing_subscriber::EnvFilter;

use grid_forge::config::Config;
use grid_forge::http;
use grid_forge::self_test;
use gridforge_app::{AppContext, Backoff, Db, EventSink, Metrics};
use gridforge_domain::OrgScope;
use gridforge_kafka::{KafkaConsumer, KafkaSink};

const PROCESSOR_GROUP: &str = "gridforge-processor";

#[tokio::main]
async fn main() -> Result<()> {
    init_tracing();

    let mut args = std::env::args().skip(1);
    let command = args.next().unwrap_or_else(|| "serve".to_string());

    match command.as_str() {
        "serve" => serve().await,
        "migrate" => migrate().await,
        "processor" => processor().await,
        "maintenance" => maintenance(args.next()).await,
        "self-test" => match self_test::run(args.next()).await {
            Ok(()) => Ok(()),
            Err(_) => std::process::exit(1),
        },
        other => {
            eprintln!(
                "usage: gridforge [serve|migrate|processor|maintenance <partitions|gaps>|self-test <name>]"
            );
            anyhow::bail!("unknown command: {other}");
        }
    }
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,gridforge=debug"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .json()
        .init();
}

async fn migrate() -> Result<()> {
    let database_url = std::env::var("DATABASE_URL").context("DATABASE_URL must be set")?;
    let db = Db::connect(&database_url)
        .await
        .context("connect to Postgres")?;

    db.migrate().await.context("run migrations")?;
    info!("migrations complete");
    db.close().await;
    Ok(())
}

async fn maintenance(subcommand: Option<String>) -> Result<()> {
    let database_url = std::env::var("DATABASE_URL").context("DATABASE_URL must be set")?;
    let db = Db::connect(&database_url)
        .await
        .context("connect to Postgres")?;

    match subcommand.unwrap_or_default().as_str() {
        "partitions" => {
            let retention_months: i32 = std::env::var("GRIDFORGE_RETENTION_MONTHS")
                .ok()
                .map(|value| value.parse())
                .transpose()
                .context("GRIDFORGE_RETENTION_MONTHS must be an integer")?
                .unwrap_or(12);
            let future_partitions: u32 = std::env::var("GRIDFORGE_FUTURE_PARTITIONS")
                .ok()
                .map(|value| value.parse())
                .transpose()
                .context("GRIDFORGE_FUTURE_PARTITIONS must be an integer")?
                .unwrap_or(3);
            let legacy_grace_months: i32 = std::env::var("GRIDFORGE_LEGACY_GRACE_MONTHS")
                .ok()
                .map(|value| value.parse())
                .transpose()
                .context("GRIDFORGE_LEGACY_GRACE_MONTHS must be an integer")?
                .unwrap_or(1);
            let report = db
                .maintain_partitions(
                    chrono::Utc::now(),
                    retention_months,
                    future_partitions,
                    legacy_grace_months,
                )
                .await
                .context("maintain partitions")?;
            for name in &report.created {
                println!("created {name}");
            }
            for name in &report.dropped {
                println!("dropped {name}");
            }
            for name in &report.purged {
                println!("purged {name}");
            }
            println!(
                "created={} dropped={} purged={} future_partitions={}",
                report.created.len(),
                report.dropped.len(),
                report.purged.len(),
                report.future_partitions
            );
        }
        "gaps" => {
            let config = Config::from_env()?;
            let reports = db
                .gap_report(OrgScope::from(config.org_id))
                .await
                .context("detect gaps")?;
            for report in reports {
                println!(
                    "device={} boot={} missing={} tail={}",
                    report.device_id, report.boot_count, report.missing, report.tail
                );
            }
        }
        other => anyhow::bail!("unknown maintenance command: {other} (use partitions or gaps)"),
    }

    db.close().await;
    Ok(())
}

async fn serve() -> Result<()> {
    let config = Config::from_env()?;
    let db = Db::lazy(&config.database_url)
        .await
        .context("create Postgres pool")?;

    let metrics = Arc::new(Metrics::default());
    let draining = Arc::new(AtomicBool::new(false));
    let sink: Arc<dyn EventSink> = Arc::new(
        KafkaSink::new(&config.kafka_brokers, &config.kafka_topic)
            .context("create Kafka producer")?,
    );

    let org = OrgScope::from(config.org_id);

    let ctx = AppContext::new(db.clone(), sink, metrics, org, draining.clone());
    let app = http::router(ctx.clone());
    let listener = TcpListener::bind(config.http_addr)
        .await
        .with_context(|| format!("bind {}", config.http_addr))?;

    info!(
        address = %listener.local_addr()?,
        build_sha = grid_forge::BUILD_SHA,
        "gridforge listening"
    );

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal(draining))
        .await
        .context("serve HTTP")?;

    drop(ctx);
    db.close().await;
    info!("gridforge stopped");
    Ok(())
}

async fn processor() -> Result<()> {
    let config = Config::from_env()?;
    let db = Db::lazy(&config.database_url)
        .await
        .context("create Postgres pool")?;
    let consumer = KafkaConsumer::new(&config.kafka_brokers, PROCESSOR_GROUP, &config.kafka_topic)
        .context("create Kafka consumer")?;

    let metrics = Arc::new(Metrics::default());
    let org = OrgScope::from(config.org_id);

    info!(
        topic = %config.kafka_topic,
        group = PROCESSOR_GROUP,
        "processor consuming"
    );
    let backoff = Backoff::new(
        Duration::from_secs(config.processor_backoff_base),
        Duration::from_secs(config.processor_backoff_max),
    );
    gridforge_app::run_processor(consumer, db, metrics, org, backoff).await;
    Ok(())
}

async fn shutdown_signal(draining: Arc<AtomicBool>) {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("install ctrl-c handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }

    draining.store(true, std::sync::atomic::Ordering::SeqCst);
    info!("shutdown requested");
}
