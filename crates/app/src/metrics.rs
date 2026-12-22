use std::collections::BTreeMap;
use std::fmt::Write;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

const BUCKETS: [f64; 9] = [0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5];
const BUCKET_COUNT: usize = BUCKETS.len();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Test,
    Ingest,
}

impl Route {
    pub fn label(self) -> &'static str {
        match self {
            Self::Test => "test",
            Self::Ingest => "ingest",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropReason {
    ChannelFull,
    ChannelClosed,
    DbError,
    BrokerUnavailable,
}

impl DropReason {
    pub fn label(self) -> &'static str {
        match self {
            Self::ChannelFull => "channel_full",
            Self::ChannelClosed => "channel_closed",
            Self::DbError => "db_error",
            Self::BrokerUnavailable => "broker_unavailable",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngestOutcome {
    Accepted,
    Rejected,
    Overloaded,
}

impl IngestOutcome {
    pub fn label(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Rejected => "rejected",
            Self::Overloaded => "overloaded",
        }
    }
}

#[derive(Default)]
pub struct Metrics {
    events_received_test: AtomicU64,
    events_received_ingest: AtomicU64,
    events_persisted: AtomicU64,
    dropped_channel_full: AtomicU64,
    dropped_channel_closed: AtomicU64,
    dropped_db_error: AtomicU64,
    dropped_broker_unavailable: AtomicU64,
    ingest_accepted: AtomicU64,
    ingest_rejected: AtomicU64,
    ingest_overloaded: AtomicU64,
    write_failures: AtomicU64,
    processor_stalled: AtomicBool,
    http_requests: AtomicU64,
    http_durations: Mutex<BTreeMap<HttpKey, Histogram>>,
    produce_duration: Mutex<Histogram>,
}

#[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
struct HttpKey {
    method: String,
    route: String,
    status_class: String,
}

#[derive(Default)]
struct Histogram {
    count: u64,
    sum_micros: u64,
    buckets: [u64; BUCKET_COUNT],
}

impl Metrics {
    pub fn event_enqueued(&self, route: Route) {
        let counter = match route {
            Route::Test => &self.events_received_test,
            Route::Ingest => &self.events_received_ingest,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    pub fn event_persisted(&self) {
        self.events_persisted.fetch_add(1, Ordering::Relaxed);
    }

    pub fn event_dropped(&self, reason: DropReason) {
        let counter = match reason {
            DropReason::ChannelFull => &self.dropped_channel_full,
            DropReason::ChannelClosed => &self.dropped_channel_closed,
            DropReason::DbError => &self.dropped_db_error,
            DropReason::BrokerUnavailable => &self.dropped_broker_unavailable,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    pub fn ingest_request(&self, outcome: IngestOutcome) {
        let counter = match outcome {
            IngestOutcome::Accepted => &self.ingest_accepted,
            IngestOutcome::Rejected => &self.ingest_rejected,
            IngestOutcome::Overloaded => &self.ingest_overloaded,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    pub fn observe_produce(&self, elapsed: Duration) {
        let mut duration = self
            .produce_duration
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        duration.count += 1;
        duration.sum_micros += elapsed.as_micros() as u64;

        let seconds = elapsed.as_secs_f64();
        for (index, bucket) in BUCKETS.iter().enumerate() {
            if seconds <= *bucket {
                duration.buckets[index] += 1;
            }
        }
    }

    pub fn write_failed(&self) {
        self.write_failures.fetch_add(1, Ordering::Relaxed);
    }

    pub fn processor_db_stalled(&self, stalled: bool) {
        self.processor_stalled.store(stalled, Ordering::Relaxed);
    }

    pub fn observe_http(&self, method: &str, route: &str, status_class: &str, elapsed: Duration) {
        self.http_requests.fetch_add(1, Ordering::Relaxed);

        let key = HttpKey {
            method: method.to_string(),
            route: route.to_string(),
            status_class: status_class.to_string(),
        };
        let mut durations = self
            .http_durations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let histogram = durations.entry(key).or_default();
        histogram.count += 1;
        histogram.sum_micros += elapsed.as_micros() as u64;

        let seconds = elapsed.as_secs_f64();
        for (index, bucket) in BUCKETS.iter().enumerate() {
            if seconds <= *bucket {
                histogram.buckets[index] += 1;
            }
        }
    }

    pub fn render(&self, staleness: Option<(f64, i64)>, future_partitions: Option<i64>) -> String {
        let mut out = String::new();

        counter(
            &mut out,
            "events_received_total",
            "Events accepted by the sink.",
            &[("route", Route::Test.label())],
            &self.events_received_test,
        );
        counter(
            &mut out,
            "events_received_total",
            "Events accepted by the sink.",
            &[("route", Route::Ingest.label())],
            &self.events_received_ingest,
        );
        counter(
            &mut out,
            "events_persisted_total",
            "Events committed to Postgres.",
            &[],
            &self.events_persisted,
        );
        counter(
            &mut out,
            "events_dropped_total",
            "Events that will never be persisted.",
            &[("reason", "channel_full")],
            &self.dropped_channel_full,
        );
        counter(
            &mut out,
            "events_dropped_total",
            "Events that will never be persisted.",
            &[("reason", "channel_closed")],
            &self.dropped_channel_closed,
        );
        counter(
            &mut out,
            "events_dropped_total",
            "Events that will never be persisted.",
            &[("reason", "db_error")],
            &self.dropped_db_error,
        );
        counter(
            &mut out,
            "events_dropped_total",
            "Events that will never be persisted.",
            &[("reason", "broker_unavailable")],
            &self.dropped_broker_unavailable,
        );
        counter(
            &mut out,
            "ingest_requests_total",
            "Ingest requests by outcome.",
            &[("outcome", "accepted")],
            &self.ingest_accepted,
        );
        counter(
            &mut out,
            "ingest_requests_total",
            "Ingest requests by outcome.",
            &[("outcome", "rejected")],
            &self.ingest_rejected,
        );
        counter(
            &mut out,
            "ingest_requests_total",
            "Ingest requests by outcome.",
            &[("outcome", "overloaded")],
            &self.ingest_overloaded,
        );
        counter(
            &mut out,
            "events_write_failures_total",
            "Failed database write attempts.",
            &[],
            &self.write_failures,
        );
        counter(
            &mut out,
            "http_requests_total",
            "HTTP requests observed.",
            &[],
            &self.http_requests,
        );

        let _ = writeln!(
            out,
            "# HELP processor_db_stalled Processor stalled flag (1 while persist retries are failing)."
        );
        let _ = writeln!(out, "# TYPE processor_db_stalled gauge");
        let _ = writeln!(
            out,
            "processor_db_stalled {}",
            u8::from(self.processor_stalled.load(Ordering::Relaxed))
        );

        if let Some((age, stale)) = staleness {
            let _ = writeln!(
                out,
                "# HELP device_last_seen_age_seconds Age in seconds of the least recently seen device (device clock)."
            );
            let _ = writeln!(out, "# TYPE device_last_seen_age_seconds gauge");
            let _ = writeln!(out, "device_last_seen_age_seconds {age}");

            let _ = writeln!(
                out,
                "# HELP devices_stale Devices whose last-seen age exceeds the stale threshold."
            );
            let _ = writeln!(out, "# TYPE devices_stale gauge");
            let _ = writeln!(out, "devices_stale {stale}");
        }

        if let Some(future) = future_partitions {
            let _ = writeln!(
                out,
                "# HELP future_partitions_count Monthly partitions that exist ahead of the current month."
            );
            let _ = writeln!(out, "# TYPE future_partitions_count gauge");
            let _ = writeln!(out, "future_partitions_count {future}");
        }

        let _ = writeln!(
            out,
            "# HELP kafka_produce_latency_seconds Kafka produce latency."
        );
        let _ = writeln!(out, "# TYPE kafka_produce_latency_seconds histogram");
        let duration = self
            .produce_duration
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for (index, bucket) in BUCKETS.iter().enumerate() {
            let _ = writeln!(
                out,
                "kafka_produce_latency_seconds_bucket{{le=\"{}\"}} {}",
                bucket, duration.buckets[index]
            );
        }
        let _ = writeln!(
            out,
            "kafka_produce_latency_seconds_bucket{{le=\"+Inf\"}} {}",
            duration.count
        );
        let _ = writeln!(
            out,
            "kafka_produce_latency_seconds_count {}",
            duration.count
        );
        let _ = writeln!(
            out,
            "kafka_produce_latency_seconds_sum {:.6}",
            duration.sum_micros as f64 / 1_000_000.0
        );

        let _ = writeln!(
            out,
            "# HELP http_request_duration_seconds HTTP request duration."
        );
        let _ = writeln!(out, "# TYPE http_request_duration_seconds histogram");
        let durations = self
            .http_durations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for (key, histogram) in durations.iter() {
            for (index, bucket) in BUCKETS.iter().enumerate() {
                let _ = writeln!(
                    out,
                    "http_request_duration_seconds_bucket{{method=\"{}\",route=\"{}\",status_class=\"{}\",le=\"{}\"}} {}",
                    key.method, key.route, key.status_class, bucket, histogram.buckets[index]
                );
            }
            let _ = writeln!(
                out,
                "http_request_duration_seconds_bucket{{method=\"{}\",route=\"{}\",status_class=\"{}\",le=\"+Inf\"}} {}",
                key.method, key.route, key.status_class, histogram.count
            );
            let _ = writeln!(
                out,
                "http_request_duration_seconds_count{{method=\"{}\",route=\"{}\",status_class=\"{}\"}} {}",
                key.method, key.route, key.status_class, histogram.count
            );
            let _ = writeln!(
                out,
                "http_request_duration_seconds_sum{{method=\"{}\",route=\"{}\",status_class=\"{}\"}} {:.6}",
                key.method,
                key.route,
                key.status_class,
                histogram.sum_micros as f64 / 1_000_000.0
            );
        }

        out
    }
}

fn counter(out: &mut String, name: &str, help: &str, labels: &[(&str, &str)], value: &AtomicU64) {
    let _ = writeln!(out, "# HELP {name} {help}");
    let _ = writeln!(out, "# TYPE {name} counter");
    let labels = match labels {
        [] => String::new(),
        labels => {
            let inner = labels
                .iter()
                .map(|(key, value)| format!("{key}=\"{value}\""))
                .collect::<Vec<_>>()
                .join(",");
            format!("{{{inner}}}")
        }
    };
    let _ = writeln!(out, "{name}{labels} {}", value.load(Ordering::Relaxed));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_counters_and_histogram() {
        let metrics = Metrics::default();
        metrics.event_enqueued(Route::Test);
        metrics.event_enqueued(Route::Ingest);
        metrics.event_dropped(DropReason::ChannelFull);
        metrics.event_dropped(DropReason::BrokerUnavailable);
        metrics.ingest_request(IngestOutcome::Accepted);
        metrics.ingest_request(IngestOutcome::Rejected);
        metrics.ingest_request(IngestOutcome::Overloaded);
        metrics.observe_produce(Duration::from_millis(30));
        metrics.write_failed();
        metrics.processor_db_stalled(true);
        metrics.observe_http("GET", "/", "2xx", Duration::from_millis(20));

        let rendered = metrics.render(None, None);

        assert!(rendered.contains("events_received_total{route=\"test\"} 1"));
        assert!(rendered.contains("events_received_total{route=\"ingest\"} 1"));
        assert!(rendered.contains("events_dropped_total{reason=\"channel_full\"} 1"));
        assert!(rendered.contains("events_dropped_total{reason=\"broker_unavailable\"} 1"));
        assert!(rendered.contains("ingest_requests_total{outcome=\"accepted\"} 1"));
        assert!(rendered.contains("ingest_requests_total{outcome=\"rejected\"} 1"));
        assert!(rendered.contains("ingest_requests_total{outcome=\"overloaded\"} 1"));
        assert!(rendered.contains("kafka_produce_latency_seconds_count 1"));
        assert!(rendered.contains("events_write_failures_total 1"));
        assert!(rendered.contains("processor_db_stalled 1"));
        assert!(rendered.contains(
            "http_request_duration_seconds_count{method=\"GET\",route=\"/\",status_class=\"2xx\"} 1"
        ));
        assert!(rendered.contains(
            "http_request_duration_seconds_bucket{method=\"GET\",route=\"/\",status_class=\"2xx\",le=\"0.025\"} 1"
        ));
    }
}
