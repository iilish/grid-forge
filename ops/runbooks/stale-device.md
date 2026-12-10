# Stale device alert

## Alert condition

```promql
max(device_last_seen_age_seconds) > 180
```

`device_last_seen_age_seconds` is an org-level gauge: the age in seconds of the
least recently seen device (from `device_state.last_seen_ts`, the device clock
per ADR 0004). `devices_stale` counts devices whose last-seen age exceeds the
180 second threshold. Both are emitted by the app's `/metrics` endpoint.

Real alert routing arrives in Phase 8; until then this condition is the
documented contract and `P1-S1` is the executable detector that fails the
staging proof run when a stalled consumer leaves stale values undetected.

## Driver (synthetic)

`P1-S1` posts one envelope with `device_ts = now - 240s`, which makes the device
row instantly stale through the normal ingest path (clock trick, no real
waiting). The check asserts the dashboard marks the row stale and both gauges
rise. To reproduce a real stall: stop the processor (or its database) and let
devices age past 180 seconds.

## Triage order

1. `GET /metrics` — check `processor_db_stalled` (1 = processor is in its
   database retry loop, the most common cause).
2. Processor logs — `consume failed` (broker unreachable) or
   `persist failed; stopping progress until the database recovers` (database
   unreachable). The processor retries forever with exponential backoff; it
   recovers on its own once the dependency returns.
3. Dashboard `/devices` — rows flagged `stale` name the affected devices; the
   org-level gauges only say how stale and how many.
4. Fix the dependency (Postgres / Redpanda), or restart the processor if it is
   DNS-stuck after a broker restart:
   `kubectl -n staging rollout restart deployment/gridforge-staging-processor`.
5. Re-run the proofs: `just proof-rerun` (staging) or
   `just prove 1 local --allow-pending --only P1-S1` (compose).
