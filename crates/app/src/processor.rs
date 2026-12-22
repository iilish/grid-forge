use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use gridforge_contracts::Message;
use gridforge_domain::{DeviceState, NewEvent, OrgScope};
use gridforge_kafka::{ConsumedMessage, KafkaConsumer, KafkaError};
use gridforge_store::Db;
use prost::Message as _;
use prost_types::Timestamp;
use serde_json::Value;
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::error::ValidationError;
use crate::ingest::{EnvelopeExt, EventStamp};
use crate::metrics::Metrics;

const RETRY_BACKOFF: Duration = Duration::from_secs(1);
const STALL_HEARTBEAT: Duration = Duration::from_secs(30);
const JSON_PAYLOAD_TYPE: &str = "application/json";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Backoff {
    base: Duration,
    max: Duration,
}

impl Backoff {
    pub const fn new(base: Duration, max: Duration) -> Self {
        Self { base, max }
    }

    pub fn delay(&self, attempt: u32) -> Duration {
        let shift = attempt.saturating_sub(1).min(16);
        self.base.saturating_mul(1u32 << shift).min(self.max)
    }
}

#[derive(Debug, PartialEq)]
enum Reject {
    Undecodable,
    MissingEnvelope,
    ForeignOrg,
    InvalidId,
    InvalidEnvelope(ValidationError),
}

impl Reject {
    fn reason(&self) -> &'static str {
        match self {
            Self::Undecodable => "undecodable message",
            Self::MissingEnvelope => "missing envelope",
            Self::ForeignOrg => "foreign org",
            Self::InvalidId => "invalid id",
            Self::InvalidEnvelope(_) => "invalid envelope",
        }
    }
}

#[derive(Debug)]
enum ProcessError {
    Reject(Reject),
    SeekBack { source: KafkaError },
    Commit { source: KafkaError },
}

pub async fn run(
    consumer: KafkaConsumer,
    db: Db,
    metrics: Arc<Metrics>,
    org: OrgScope,
    backoff: Backoff,
) {
    loop {
        let consumed = match consumer.recv().await {
            Ok(consumed) => consumed,
            Err(consume_error) => {
                warn!(error = %consume_error, "consume failed; retrying");
                tokio::time::sleep(RETRY_BACKOFF).await;
                continue;
            }
        };

        if let Err(process_error) =
            process(&consumer, &db, &metrics, org, &consumed, &backoff).await
        {
            report(&consumer, &consumed, process_error);
        }
    }
}

async fn process(
    consumer: &KafkaConsumer,
    db: &Db,
    metrics: &Metrics,
    org: OrgScope,
    consumed: &ConsumedMessage,
    backoff: &Backoff,
) -> Result<(), ProcessError> {
    let event = plan_event(org, consumed).map_err(ProcessError::Reject)?;

    let state = device_state(&event);
    let mut attempt: u32 = 1;
    let mut stalled_since: Option<Instant> = None;
    loop {
        match persist(db, org, &event, &state).await {
            Ok(()) => {
                if let Some(since) = stalled_since {
                    metrics.processor_db_stalled(false);
                    info!(
                        attempt,
                        stalled_s = since.elapsed().as_secs(),
                        "database writes recovered"
                    );
                }
                break;
            }
            Err(store_error) => {
                metrics.write_failed();
                match stalled_since {
                    None => {
                        metrics.processor_db_stalled(true);
                        stalled_since = Some(Instant::now());
                        warn!(
                            error = %store_error,
                            attempt,
                            offset = consumed.offset,
                            "persist failed; stopping progress until the database recovers"
                        );
                        if let Err(source) = consumer.seek_back(consumed.partition, consumed.offset)
                        {
                            return Err(ProcessError::SeekBack { source });
                        }
                    }
                    Some(since) => {
                        if since.elapsed() >= STALL_HEARTBEAT {
                            warn!(
                                error = %store_error,
                                attempt,
                                stalled_s = since.elapsed().as_secs(),
                                offset = consumed.offset,
                                "database still unavailable; retrying"
                            );
                        }
                    }
                }
                tokio::time::sleep(backoff.delay(attempt)).await;
                attempt += 1;
            }
        }
    }

    consumer
        .commit(consumed.partition, consumed.offset)
        .map_err(|source| ProcessError::Commit { source })?;
    metrics.event_persisted();
    Ok(())
}

async fn persist(
    db: &Db,
    org: OrgScope,
    event: &NewEvent,
    state: &DeviceState,
) -> Result<(), gridforge_store::StoreError> {
    db.insert_event(org, event).await?;
    db.upsert_device_state(org, state).await?;
    Ok(())
}

fn plan_event(org: OrgScope, consumed: &ConsumedMessage) -> Result<NewEvent, Reject> {
    let message = Message::decode(&consumed.payload[..]).map_err(|_| Reject::Undecodable)?;
    let envelope = message.envelope.as_ref().ok_or(Reject::MissingEnvelope)?;
    let message_org = Uuid::parse_str(&message.org_id)
        .ok()
        .filter(|message_org| *message_org == org.get())
        .ok_or(Reject::ForeignOrg)?;
    let id = Uuid::parse_str(&message.id).map_err(|_| Reject::InvalidId)?;
    let now = message
        .ingest_ts
        .as_ref()
        .and_then(timestamp_to_datetime)
        .unwrap_or_else(Utc::now);

    let stamp = EventStamp::new(now, id, message_org);
    envelope.to_event(&stamp).map_err(Reject::InvalidEnvelope)
}

fn timestamp_to_datetime(timestamp: &Timestamp) -> Option<DateTime<Utc>> {
    DateTime::from_timestamp(timestamp.seconds, timestamp.nanos as u32)
}

fn device_state(event: &NewEvent) -> DeviceState {
    let (power, state_of_charge, voltage) = if event.payload_type == JSON_PAYLOAD_TYPE {
        parse_probe(&event.payload)
    } else {
        (None, None, None)
    };

    DeviceState {
        device_id: event.device_id.clone(),
        power,
        state_of_charge,
        voltage,
        boot_count: event.boot_count,
        seq: event.seq,
        last_seen_ts: event.device_ts,
        last_sent_seq: event.last_sent_seq,
    }
}

fn parse_probe(payload: &[u8]) -> (Option<f64>, Option<f64>, Option<f64>) {
    let Ok(value) = serde_json::from_slice::<Value>(payload) else {
        return (None, None, None);
    };

    (
        number(&value, "power_w"),
        number(&value, "soc"),
        number(&value, "voltage"),
    )
}

fn number(value: &Value, key: &str) -> Option<f64> {
    value.get(key)?.as_f64()
}

fn report(consumer: &KafkaConsumer, consumed: &ConsumedMessage, error: ProcessError) {
    match error {
        ProcessError::Reject(reject) => {
            match &reject {
                Reject::InvalidEnvelope(validation) => warn!(
                    topic = %consumed.topic,
                    partition = consumed.partition,
                    offset = consumed.offset,
                    reason = reject.reason(),
                    detail = %validation.detail,
                    "skipping message"
                ),
                _ => warn!(
                    topic = %consumed.topic,
                    partition = consumed.partition,
                    offset = consumed.offset,
                    reason = reject.reason(),
                    "skipping message"
                ),
            }

            if let Err(commit_error) = consumer.commit(consumed.partition, consumed.offset) {
                warn!(error = %commit_error, "commit failed for skipped message");
            }
        }
        ProcessError::SeekBack { source } => error!(
            topic = %consumed.topic,
            partition = consumed.partition,
            offset = consumed.offset,
            error = %source,
            "seek back failed; offset not retried this session"
        ),
        ProcessError::Commit { source } => warn!(
            topic = %consumed.topic,
            partition = consumed.partition,
            offset = consumed.offset,
            error = %source,
            "commit failed; message will be reprocessed"
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use chrono::TimeZone;
    use gridforge_contracts::Envelope;
    use prost_types::Timestamp;

    use super::*;

    const ORG: Uuid = Uuid::from_u128(1);

    #[test]
    fn backoff_first_delay_is_base() {
        let backoff = Backoff::new(Duration::from_secs(1), Duration::from_secs(60));

        assert_eq!(backoff.delay(1), Duration::from_secs(1));
    }

    #[test]
    fn backoff_doubles_per_attempt() {
        let backoff = Backoff::new(Duration::from_secs(1), Duration::from_secs(60));

        assert_eq!(backoff.delay(2), Duration::from_secs(2));
        assert_eq!(backoff.delay(3), Duration::from_secs(4));
        assert_eq!(backoff.delay(4), Duration::from_secs(8));
    }

    #[test]
    fn backoff_caps_at_max() {
        let backoff = Backoff::new(Duration::from_secs(1), Duration::from_secs(60));

        assert_eq!(backoff.delay(6), Duration::from_secs(32));
        assert_eq!(backoff.delay(7), Duration::from_secs(60));
        assert_eq!(backoff.delay(100), Duration::from_secs(60));
    }

    fn consumed_with(message: &Message) -> ConsumedMessage {
        ConsumedMessage {
            key: vec![],
            payload: message.encode_to_vec(),
            topic: "telemetry.v1".to_string(),
            partition: 0,
            offset: 0,
        }
    }

    fn envelope(device_id: &str) -> Envelope {
        Envelope {
            schema_ver: 1,
            org_id: ORG.to_string(),
            device_id: device_id.to_string(),
            boot_count: 3,
            seq: 42,
            device_ts: Some(Timestamp {
                seconds: 1_700_000_000,
                nanos: 0,
            }),
            payload: b"{}".to_vec(),
            payload_type: "application/json".to_string(),
            last_sent_seq: 0,
        }
    }

    fn message(id: Uuid, envelope: Envelope) -> Message {
        Message {
            envelope: Some(envelope),
            org_id: ORG.to_string(),
            id: id.to_string(),
            ingest_ts: Some(Timestamp {
                seconds: 1_700_000_100,
                nanos: 0,
            }),
        }
    }

    fn datetime(seconds: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(seconds, 0).unwrap()
    }

    #[test]
    fn plan_event_builds_event_from_message() {
        let id = Uuid::now_v7();
        let event = plan_event(
            OrgScope::new(ORG),
            &consumed_with(&message(id, envelope("device-1"))),
        )
        .unwrap();

        assert_eq!(event.id, id);
        assert_eq!(event.device_id, "device-1");
        assert_eq!(event.ingest_ts, datetime(1_700_000_100));
        assert_eq!(event.device_ts, datetime(1_700_000_000));
    }

    #[test]
    fn plan_event_rejects_foreign_org() {
        let mut foreign = message(Uuid::now_v7(), envelope("device-1"));
        foreign.org_id = Uuid::from_u128(2).to_string();

        assert_eq!(
            plan_event(OrgScope::new(ORG), &consumed_with(&foreign)).unwrap_err(),
            Reject::ForeignOrg
        );
    }

    #[test]
    fn plan_event_rejects_invalid_id() {
        let mut invalid = message(Uuid::now_v7(), envelope("device-1"));
        invalid.id = "not-a-uuid".to_string();

        assert_eq!(
            plan_event(OrgScope::new(ORG), &consumed_with(&invalid)).unwrap_err(),
            Reject::InvalidId
        );
    }

    #[test]
    fn plan_event_rejects_missing_envelope() {
        let mut invalid = message(Uuid::now_v7(), envelope("device-1"));
        invalid.envelope = None;

        assert_eq!(
            plan_event(OrgScope::new(ORG), &consumed_with(&invalid)).unwrap_err(),
            Reject::MissingEnvelope
        );
    }

    #[test]
    fn plan_event_rejects_invalid_envelope_with_detail() {
        let invalid = message(Uuid::now_v7(), envelope(""));

        let reject = plan_event(OrgScope::new(ORG), &consumed_with(&invalid)).unwrap_err();

        assert!(matches!(reject, Reject::InvalidEnvelope(_)));
        let Reject::InvalidEnvelope(validation) = reject else {
            unreachable!();
        };
        assert!(validation.detail.contains("device_id"));
    }

    #[test]
    fn plan_event_rejects_undecodable_payload() {
        let consumed = ConsumedMessage {
            key: vec![],
            payload: b"not-protobuf".to_vec(),
            topic: "telemetry.v1".to_string(),
            partition: 0,
            offset: 0,
        };

        assert_eq!(
            plan_event(OrgScope::new(ORG), &consumed).unwrap_err(),
            Reject::Undecodable
        );
    }

    #[test]
    fn parse_probe_reads_power_soc_and_voltage() {
        let payload = br#"{"power_w": 1500.5, "soc": 88.2, "voltage": 230.1}"#;

        let (power, state_of_charge, voltage) = parse_probe(payload);

        assert_eq!(power, Some(1500.5));
        assert_eq!(state_of_charge, Some(88.2));
        assert_eq!(voltage, Some(230.1));
    }

    #[test]
    fn parse_probe_ignores_malformed_json() {
        let (power, state_of_charge, voltage) = parse_probe(b"not json");

        assert_eq!(power, None);
        assert_eq!(state_of_charge, None);
        assert_eq!(voltage, None);
    }

    #[test]
    fn device_state_carries_device_ts_as_last_seen() {
        let id = Uuid::now_v7();
        let mut enveloped = envelope("device-1");
        enveloped.payload = br#"{"power_w": 1.0}"#.to_vec();
        let event =
            plan_event(OrgScope::new(ORG), &consumed_with(&message(id, enveloped))).unwrap();

        let state = device_state(&event);

        assert_eq!(state.device_id, "device-1");
        assert_eq!(state.power, Some(1.0));
        assert_eq!(state.state_of_charge, None);
        assert_eq!(state.boot_count, 3);
        assert_eq!(state.seq, 42);
        assert_eq!(state.last_seen_ts, datetime(1_700_000_000));
    }
}
