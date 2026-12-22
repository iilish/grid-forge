use gridforge_store::{DeviceHistoryRow, DeviceStateRow, RecentEvent, StoreError};

use crate::state::QueryCtx;

pub async fn recent_events(query: &QueryCtx, limit: i64) -> Result<Vec<RecentEvent>, StoreError> {
    query.db.recent_events(query.org, limit).await
}

pub async fn device_history(
    query: &QueryCtx,
    device_id: &str,
    limit: i64,
) -> Result<Vec<DeviceHistoryRow>, StoreError> {
    query.db.device_history(query.org, device_id, limit).await
}

pub async fn device_exists(query: &QueryCtx, device_id: &str) -> Result<bool, StoreError> {
    query.db.device_exists(query.org, device_id).await
}

pub async fn device_states(
    query: &QueryCtx,
    limit: i64,
) -> Result<Vec<DeviceStateRow>, StoreError> {
    query.db.device_states(query.org, limit).await
}

pub fn format_age(age_seconds: i64) -> String {
    if age_seconds < 5 {
        "just now".to_string()
    } else if age_seconds < 60 {
        format!("{age_seconds} seconds ago")
    } else if age_seconds < 120 {
        "about a minute ago".to_string()
    } else if age_seconds < 3600 {
        format!("{} minutes ago", age_seconds / 60)
    } else if age_seconds < 86_400 {
        format!("{} hours ago", age_seconds / 3600)
    } else {
        format!("{} days ago", age_seconds / 86_400)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ages_render_in_human_buckets() {
        assert_eq!(format_age(2), "just now");
        assert_eq!(format_age(30), "30 seconds ago");
        assert_eq!(format_age(65), "about a minute ago");
        assert_eq!(format_age(120), "2 minutes ago");
        assert_eq!(format_age(600), "10 minutes ago");
        assert_eq!(format_age(7200), "2 hours ago");
        assert_eq!(format_age(172_800), "2 days ago");
    }
}
