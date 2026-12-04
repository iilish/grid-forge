use std::fmt;

use async_trait::async_trait;
use tokio::sync::mpsc;

use gridforge_domain::{NewEvent, OrgScope};
use gridforge_kafka::KafkaSink;
use gridforge_store::{Db, StoreError};
use prost::Message as _;

use crate::telemetry::NewEventExt;

use std::future::Future;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SinkError {
    Full,
    Closed,
    Broker(String),
}

impl SinkError {
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Full => "channel_full",
            Self::Closed => "channel_closed",
            Self::Broker(_) => "broker_unavailable",
        }
    }
}

impl fmt::Display for SinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.reason())
    }
}

impl std::error::Error for SinkError {}

#[async_trait]
pub trait EventSink: Send + Sync {
    async fn send(&self, org: OrgScope, event: NewEvent) -> Result<(), SinkError>;
}

#[async_trait]
impl EventSink for KafkaSink {
    async fn send(&self, org: OrgScope, event: NewEvent) -> Result<(), SinkError> {
        let payload = event.to_message(org).encode_to_vec();
        self.send(event.device_id.as_bytes(), &payload)
            .await
            .map_err(|error| SinkError::Broker(error.to_string()))
    }
}

pub trait EventPersister: Send + Sync {
    fn insert_event(
        &self,
        org: OrgScope,
        event: &NewEvent,
    ) -> impl Future<Output = Result<(), StoreError>> + Send;
}

impl EventPersister for Db {
    async fn insert_event(&self, org: OrgScope, event: &NewEvent) -> Result<(), StoreError> {
        Db::insert_event(self, org, event).await
    }
}

pub struct ChannelSink {
    sender: mpsc::Sender<NewEvent>,
}

impl ChannelSink {
    pub fn new(sender: mpsc::Sender<NewEvent>) -> Self {
        Self { sender }
    }
}

#[async_trait]
impl EventSink for ChannelSink {
    async fn send(&self, _org: OrgScope, event: NewEvent) -> Result<(), SinkError> {
        self.sender.try_send(event).map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => SinkError::Full,
            mpsc::error::TrySendError::Closed(_) => SinkError::Closed,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest::EventStamp;
    use chrono::Utc;
    use uuid::Uuid;

    fn event() -> NewEvent {
        EventStamp::new(Utc::now(), Uuid::now_v7(), Uuid::nil()).test_event()
    }

    fn org() -> OrgScope {
        OrgScope::new(Uuid::nil())
    }

    #[tokio::test]
    async fn full_channel_reports_full() {
        let (sender, _receiver) = mpsc::channel(1);
        let sink = ChannelSink::new(sender);

        assert!(sink.send(org(), event()).await.is_ok());
        assert_eq!(sink.send(org(), event()).await, Err(SinkError::Full));
    }

    #[tokio::test]
    async fn closed_channel_reports_closed() {
        let (sender, receiver) = mpsc::channel(1);
        drop(receiver);
        let sink = ChannelSink::new(sender);

        assert_eq!(sink.send(org(), event()).await, Err(SinkError::Closed));
    }
}
