use chrono::{DateTime, Utc};
use gridforge_contracts::{Envelope, Message};
use gridforge_domain::{NewEvent, OrgScope};
use prost_types::Timestamp;

pub trait NewEventExt {
    fn to_message(&self, org: OrgScope) -> Message;
}

impl NewEventExt for NewEvent {
    fn to_message(&self, org: OrgScope) -> Message {
        let envelope = Envelope {
            schema_ver: self.schema_ver as u32,
            org_id: org.get().to_string(),
            device_id: self.device_id.clone(),
            boot_count: self.boot_count,
            seq: self.seq,
            device_ts: Some(prost_timestamp(self.device_ts)),
            payload: self.payload.clone(),
            payload_type: self.payload_type.clone(),
            last_sent_seq: self.last_sent_seq,
        };
        Message {
            envelope: Some(envelope),
            org_id: org.get().to_string(),
            id: self.id.to_string(),
            ingest_ts: Some(prost_timestamp(self.ingest_ts)),
        }
    }
}

fn prost_timestamp(time: DateTime<Utc>) -> Timestamp {
    Timestamp {
        seconds: time.timestamp(),
        nanos: time.timestamp_subsec_nanos() as i32,
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use prost::Message as _;
    use uuid::Uuid;

    use super::*;

    const ORG: Uuid = Uuid::from_u128(1);

    #[test]
    fn message_round_trips_event_fields() {
        let event = crate::ingest::EventStamp::new(Utc::now(), Uuid::now_v7(), ORG).test_event();

        let message = event.to_message(OrgScope::new(ORG));

        assert_eq!(message.id, event.id.to_string());
        assert_eq!(message.org_id, ORG.to_string());
        let envelope = message.envelope.unwrap();
        assert_eq!(envelope.device_id, event.device_id);
        assert_eq!(envelope.seq, event.seq);
        assert_eq!(envelope.payload, event.payload);
    }

    #[test]
    fn message_encodes_and_decodes() {
        let event = crate::ingest::EventStamp::new(Utc::now(), Uuid::now_v7(), ORG).test_event();

        let payload = event.to_message(OrgScope::new(ORG)).encode_to_vec();
        let message = Message::decode(&payload[..]).unwrap();

        assert_eq!(message.id, event.id.to_string());
        assert_eq!(message.org_id, ORG.to_string());
    }

    #[test]
    fn message_carries_ingest_ts() {
        let ingest_ts = Utc.timestamp_opt(1_700_000_500, 0).unwrap();
        let event = crate::ingest::EventStamp::new(ingest_ts, Uuid::now_v7(), ORG).test_event();

        let message = event.to_message(OrgScope::new(ORG));

        assert_eq!(message.ingest_ts.unwrap().seconds, 1_700_000_500);
    }
}
