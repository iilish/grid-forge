use std::time::Duration;

use rdkafka::config::ClientConfig;
use rdkafka::consumer::{CommitMode, Consumer, StreamConsumer};
use rdkafka::message::Message as KafkaMessage;
use rdkafka::{Offset, TopicPartitionList};

use crate::error::KafkaError;

const SEEK_TIMEOUT: Duration = Duration::from_secs(5);

pub struct ConsumedMessage {
    pub key: Vec<u8>,
    pub payload: Vec<u8>,
    pub topic: String,
    pub partition: i32,
    pub offset: i64,
}

pub struct KafkaConsumer {
    inner: StreamConsumer,
    topic: String,
}

impl KafkaConsumer {
    pub fn new(brokers: &str, group: &str, topic: &str) -> Result<Self, KafkaError> {
        let inner: StreamConsumer = ClientConfig::new()
            .set("bootstrap.servers", brokers)
            .set("group.id", group)
            .set("enable.auto.commit", "false")
            .set("auto.offset.reset", "earliest")
            .create()?;
        inner.subscribe(&[topic])?;

        Ok(Self {
            inner,
            topic: topic.to_string(),
        })
    }

    pub async fn recv(&self) -> Result<ConsumedMessage, KafkaError> {
        let borrowed = self.inner.recv().await?;

        Ok(ConsumedMessage {
            key: borrowed.key().unwrap_or_default().to_vec(),
            payload: borrowed.payload().unwrap_or_default().to_vec(),
            topic: borrowed.topic().to_string(),
            partition: borrowed.partition(),
            offset: borrowed.offset(),
        })
    }

    pub fn commit(&self, partition: i32, offset: i64) -> Result<(), KafkaError> {
        let mut offsets = TopicPartitionList::new();
        offsets.add_partition_offset(&self.topic, partition, Offset::Offset(offset + 1))?;
        self.inner.commit(&offsets, CommitMode::Sync)?;

        Ok(())
    }

    pub fn seek_back(&self, partition: i32, offset: i64) -> Result<(), KafkaError> {
        self.inner
            .seek(&self.topic, partition, Offset::Offset(offset), SEEK_TIMEOUT)?;

        Ok(())
    }
}
