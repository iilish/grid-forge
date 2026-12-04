#[derive(Debug, thiserror::Error)]
pub enum KafkaError {
    #[error("kafka config rejected: {0}")]
    Config(String),
    #[error("message delivery failed: {0}")]
    Delivery(String),
    #[error("consume failed: {0}")]
    Consume(String),
    #[error("offset commit failed: {0}")]
    Commit(String),
}

impl From<rdkafka::error::KafkaError> for KafkaError {
    fn from(error: rdkafka::error::KafkaError) -> Self {
        KafkaError::Config(error.to_string())
    }
}
