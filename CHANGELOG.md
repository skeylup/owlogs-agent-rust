# Changelog

## 0.2.0 - 2026-12-16

- `owlogs_client::measure`: named durations and checkpoints (`track`, `track_async`, `start`, `stop`, `checkpoint`), as the PHP agent's `Measure`. Each row carries what was measured when it was logged, while that list is at most 4096 bytes of JSON.
- Limits: 200 characters per label, 4096 bytes of JSON per `meta`, 100 `start`s not yet stopped per unit.
- Every request, command, scheduled task and job is measured. When the outermost one ends, the last of its rows still waiting to be sent gets the final list and its `duration_ms`; if all have left and you measured something, an `owlogs.measures` row is sent.
- Without the `laravel` feature, commands and scheduled tasks now have a `trace_id`.
- Secret values are also hidden in the `meta` of measures.

## 0.1.0 - 2026-12-16

- First public version: `owlogs-client` (background sender, `tracing` layer, `owlogs` command line tool) and `owlogs-protocol` (wire format of the ingest API).
