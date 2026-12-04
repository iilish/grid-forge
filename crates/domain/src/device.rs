use chrono::{DateTime, Utc};

pub struct DeviceState {
    pub device_id: String,
    pub power: Option<f64>,
    pub state_of_charge: Option<f64>,
    pub voltage: Option<f64>,
    pub boot_count: i64,
    pub seq: i64,
    pub last_seen_ts: DateTime<Utc>,
}
