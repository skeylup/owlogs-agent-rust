# Changelog

## 0.4.0 - unreleased

- Interception rules. The rules of your workspace (drop, mask or partly keep a JSON path of the context or measures, a query parameter of the URL, the IP, the user ID or the user agent) are fetched from the server in the background and applied to every batch just before it is sent, so the value never leaves your server. They are asked once at the start (2 second timeout) and every 10 minutes (`ETag`), never in the way of a log call or a flush; a server that fails, times out or answers something else keeps the last good rules in place, and a refusal (401, 403, 404, 410) is not asked again for an hour. `OWLOGS_RULES=false` turns them off, `OWLOGS_RULES_URL` changes where they are fetched (`Config::rules`, `Config::rules_url`, `Config::rules_refresh`).
- `hash` rules stay on the server: the agent never holds the key, so it leaves the value as logged for the server to hash.
- `owlogs_protocol::rules`: the engine and `contract/rules.json`, the cases every agent and the server must give the same result on.
- **Changed:** `job.exception` (`TraceJob`) is a WARNING, and an ERROR only on the `sync` connection. A job that fails for good is still reported as an ERROR by Laravel Rust itself. If you alert on level ERROR, a retried attempt no longer triggers it. Laravel Rust has no `job.failed` line to log, and the client logs no `http.*` lines.

## 0.3.0 - unreleased

- Much stronger default redaction, shared by every Owlogs agent (`owlogs_protocol::redaction`, list in `contract/redaction.json`): secrets (password, token, key, signature, session id, DSN…), payment data (card, cvc/cvv, expiry, last4, IBAN, BIC, account and routing numbers, Stripe and Cashier fields such as `payment_method_details`, `billing_details`, `pm_last_four`, `stripe_id`), one-time codes and 2FA (otp, totp, mfa, pin, recovery and backup codes) and identity numbers (ssn, nir, passport, tax id).
- Keys are compared segment by segment (`cardNumber`, `card_number` and `Card-Number` are the same key; `pin` no longer matches `shipping`).
- Card numbers (Luhn), IBANs (mod 97) and JWTs are hidden in any other text value (`Config::redact_values`, `OWLOGS_REDACT_VALUES=false` to turn off).
- **Changed:** `Config::redact_keys` (and `OWLOGS_REDACT_KEYS`) now add patterns to the shared list instead of replacing it; `Config::redact_builtin = false` (`OWLOGS_REDACT_BUILTIN=false`) keeps only yours.

## 0.2.0 - 2026-12-16

- `owlogs_client::measure`: named durations and checkpoints (`track`, `track_async`, `start`, `stop`, `checkpoint`), as the PHP agent's `Measure`. Each row carries what was measured when it was logged, while that list is at most 4096 bytes of JSON.
- Limits: 200 characters per label, 4096 bytes of JSON per `meta`, 100 `start`s not yet stopped per unit.
- Every request, command, scheduled task and job is measured. When the outermost one ends, the last of its rows still waiting to be sent gets the final list and its `duration_ms`; if all have left and you measured something, an `owlogs.measures` row is sent.
- Without the `laravel` feature, commands and scheduled tasks now have a `trace_id`.
- Secret values are also hidden in the `meta` of measures.

## 0.1.0 - 2026-12-16

- First public version: `owlogs-client` (background sender, `tracing` layer, `owlogs` command line tool) and `owlogs-protocol` (wire format of the ingest API).
