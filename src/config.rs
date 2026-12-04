use std::env;
use std::fmt;
use std::net::SocketAddr;

use uuid::Uuid;

const DEFAULT_ORG_ID: &str = "00000000-0000-0000-0000-000000000001";
const DEFAULT_HTTP_ADDR: &str = "0.0.0.0:8080";
const DEFAULT_KAFKA_BROKERS: &str = "localhost:9092";
const DEFAULT_KAFKA_TOPIC: &str = "telemetry.v1";
const DEFAULT_BACKOFF_BASE: u64 = 1;
const DEFAULT_BACKOFF_MAX: u64 = 60;

#[derive(Debug)]
pub enum ConfigError {
    DatabaseUrlMissing,
    InvalidHttpAddr,
    InvalidOrgId,
    InvalidBackoff,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DatabaseUrlMissing => write!(f, "DATABASE_URL must be set"),
            Self::InvalidHttpAddr => write!(f, "GRIDFORGE_HTTP_ADDR must be a socket address"),
            Self::InvalidOrgId => write!(f, "GRIDFORGE_ORG_ID must be a UUID"),
            Self::InvalidBackoff => write!(
                f,
                "GRIDFORGE_PROCESSOR_BACKOFF_BASE and _MAX must be seconds with base <= max"
            ),
        }
    }
}

impl std::error::Error for ConfigError {}

#[derive(Debug, Clone)]
pub struct Config {
    pub database_url: String,
    pub http_addr: SocketAddr,
    pub org_id: Uuid,
    pub kafka_brokers: String,
    pub kafka_topic: String,
    pub processor_backoff_base: u64,
    pub processor_backoff_max: u64,
}

impl Config {
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_raw(
            env::var("DATABASE_URL").ok(),
            env::var("GRIDFORGE_HTTP_ADDR").ok(),
            env::var("GRIDFORGE_ORG_ID").ok(),
            env::var("GRIDFORGE_KAFKA_BROKERS").ok(),
            env::var("GRIDFORGE_KAFKA_TOPIC").ok(),
            env::var("GRIDFORGE_PROCESSOR_BACKOFF_BASE").ok(),
            env::var("GRIDFORGE_PROCESSOR_BACKOFF_MAX").ok(),
        )
    }

    pub fn from_raw(
        database_url: Option<String>,
        http_addr: Option<String>,
        org_id: Option<String>,
        kafka_brokers: Option<String>,
        kafka_topic: Option<String>,
        processor_backoff_base: Option<String>,
        processor_backoff_max: Option<String>,
    ) -> Result<Self, ConfigError> {
        let database_url = database_url.ok_or(ConfigError::DatabaseUrlMissing)?;
        let http_addr = http_addr
            .unwrap_or_else(|| DEFAULT_HTTP_ADDR.to_string())
            .parse()
            .map_err(|_| ConfigError::InvalidHttpAddr)?;
        let org_id = org_id
            .unwrap_or_else(|| DEFAULT_ORG_ID.to_string())
            .parse()
            .map_err(|_| ConfigError::InvalidOrgId)?;
        let kafka_brokers = kafka_brokers.unwrap_or_else(|| DEFAULT_KAFKA_BROKERS.to_string());
        let kafka_topic = kafka_topic.unwrap_or_else(|| DEFAULT_KAFKA_TOPIC.to_string());
        let processor_backoff_base = parse_seconds(&processor_backoff_base, DEFAULT_BACKOFF_BASE)
            .map_err(|_| ConfigError::InvalidBackoff)?;
        let processor_backoff_max = parse_seconds(&processor_backoff_max, DEFAULT_BACKOFF_MAX)
            .map_err(|_| ConfigError::InvalidBackoff)?;
        if processor_backoff_base == 0
            || processor_backoff_max == 0
            || processor_backoff_base > processor_backoff_max
        {
            return Err(ConfigError::InvalidBackoff);
        }

        Ok(Self {
            database_url,
            http_addr,
            org_id,
            kafka_brokers,
            kafka_topic,
            processor_backoff_base,
            processor_backoff_max,
        })
    }
}

fn parse_seconds(raw: &Option<String>, default: u64) -> Result<u64, ()> {
    match raw {
        None => Ok(default),
        Some(raw) => raw.trim().parse::<u64>().map_err(|_| ()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_raw_applies_defaults() {
        let config = Config::from_raw(
            Some("postgres://localhost/gridforge".to_string()),
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();

        assert_eq!(config.database_url, "postgres://localhost/gridforge");
        assert_eq!(
            config.http_addr,
            DEFAULT_HTTP_ADDR.parse::<SocketAddr>().unwrap()
        );
        assert_eq!(config.org_id, DEFAULT_ORG_ID.parse::<Uuid>().unwrap());
        assert_eq!(config.kafka_brokers, DEFAULT_KAFKA_BROKERS);
        assert_eq!(config.kafka_topic, DEFAULT_KAFKA_TOPIC);
        assert_eq!(config.processor_backoff_base, DEFAULT_BACKOFF_BASE);
        assert_eq!(config.processor_backoff_max, DEFAULT_BACKOFF_MAX);
    }

    #[test]
    fn from_raw_rejects_a_missing_database_url() {
        let error = Config::from_raw(None, None, None, None, None, None, None).unwrap_err();
        assert_eq!(error.to_string(), "DATABASE_URL must be set");
    }

    #[test]
    fn from_raw_rejects_invalid_values() {
        let error = Config::from_raw(
            Some("postgres://localhost/gridforge".to_string()),
            Some("not-a-socket-addr".to_string()),
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "GRIDFORGE_HTTP_ADDR must be a socket address"
        );

        let error = Config::from_raw(
            Some("postgres://localhost/gridforge".to_string()),
            None,
            Some("not-a-uuid".to_string()),
            None,
            None,
            None,
            None,
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "GRIDFORGE_ORG_ID must be a UUID");
    }

    #[test]
    fn from_raw_rejects_invalid_backoff() {
        let error = Config::from_raw(
            Some("postgres://localhost/gridforge".to_string()),
            None,
            None,
            None,
            None,
            Some("not-a-number".to_string()),
            None,
        )
        .unwrap_err();
        assert!(error.to_string().contains("GRIDFORGE_PROCESSOR_BACKOFF"));

        let error = Config::from_raw(
            Some("postgres://localhost/gridforge".to_string()),
            None,
            None,
            None,
            None,
            Some("120".to_string()),
            Some("60".to_string()),
        )
        .unwrap_err();
        assert!(error.to_string().contains("base <= max"));
    }

    #[test]
    fn from_raw_accepts_custom_backoff() {
        let config = Config::from_raw(
            Some("postgres://localhost/gridforge".to_string()),
            None,
            None,
            None,
            None,
            Some("2".to_string()),
            Some("300".to_string()),
        )
        .unwrap();

        assert_eq!(config.processor_backoff_base, 2);
        assert_eq!(config.processor_backoff_max, 300);
    }
}
