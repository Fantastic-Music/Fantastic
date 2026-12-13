# Wrapper quota guard

The Rust server relay guards the public fallback configured through
`FANTASTIC_WRAPPER_FALLBACK_URL` and, when needed, `FANTASTIC_WRAPPER_FALLBACK_AUTH`.
Primary traffic uses the existing rate, concurrency and per-IP limits. Fallback
traffic also passes through quota admission, and each dispatched attempt counts
even when the upstream fails. Cache hits and local refusals consume zero quota.
With no fallback URL configured, the guard is inactive, including state-file
access and the lyrics burst limit. Browser connections to a local wrapper are
outside the server relay.

## Configuration

| Flag | Default | Meaning |
| --- | --- | --- |
| --quota-state-file | wrapper-quota.json | Persistent fallback counters, relative to the working directory |
| --quota-safety | 0.9 | Effective daily budget = nominal cap × safety, with 0 < safety ≤ 1 |
| --quota-total | 15000 | Total nominal fallback requests per UTC day |
| --quota-key | 4500 | Nominal fallback /key requests per UTC day |
| --quota-license | 900 | Nominal fallback /license requests per UTC day |
| --quota-lyrics | 2400 | Nominal fallback /lyrics requests per UTC day |
| --quota-m3u8 | 12000 | Nominal fallback /m3u8 requests per UTC day |
| --quota-status | 9000 | Nominal fallback /status requests per UTC day |
| --lyrics-rate | 10 | Fallback /lyrics sends per rolling 60 seconds across all clients. 0 disables this limit |
| --quota-disable | false | Bypass all quota checks, state-file access and lyrics burst protection |

A daily cap of 0 disables only that cap. The total budget still applies when an
endpoint cap is 0. The independent fallback lyrics burst guard still applies when
daily caps are 0. Set `--lyrics-rate 0` as well for full passthrough, or use
`--quota-disable`. Fallback `/webplayback` consumes the total budget only.

With the wrapper URLs configured, this command sets relay limits and persists
fallback counters on a mounted volume. The service account needs write permission
on the state directory.

    fantastic --wrapper-rate 4 --wrapper-concurrency 8 --client-rate 20 --client-concurrency 3 --quota-state-file /var/lib/fantastic/wrapper-quota.json

Keep the same state path across restarts and releases. The initial shared-budget
release recorded primary and fallback usage together. This release retains any
existing counts as a conservative estimate through the next UTC rollover, when
the counters reset. One relay process owns the state file. Other users of the
same sponsor group can consume quota outside this relay. A missing or corrupt
file starts at zero with a warning. Atomic replacement prevents partial
JSON files. Admission is persisted before dispatch, conservatively counting a
request canceled in the narrow interval between admission and network send.
Unreadable state or a failed state write blocks fallback dispatch with a local
429. A read failure requires restarting the guard after fixing storage. A
transient write failure is retried on the next request.

## Daily policy

The stricter of the fallback endpoint and total usage fractions governs admission.

| Used / (cap × safety) | Lyrics and status | Playback: m3u8, license, key, webplayback |
| --- | --- | --- |
| Below 60% | Normal | Normal |
| 60% to below 80% | Half send rate | Half send rate |
| 80% to below 90% | Quarter send rate | Quarter send rate |
| 90% to below 97% | HTTP 429 | Quarter send rate |
| At least 97% | HTTP 429 | HTTP 429 |

Daily rejections include `Retry-After` in seconds until UTC midnight. When a
primary business request fails and fallback admission is denied, the relay
returns the local 429 and ends the request. `/status` refreshes the primary on
cache expiry and merges regions when the fallback is available. If the primary
status request also fails when fallback admission is denied, `/status` serves
the last successful cached response, even after its TTL, or returns 429 if no
success is cached. With the guard active, the existing `/status` `quota` object
includes `scope: "fallback"` and reports fallback usage.

The lyrics burst limit applies across clients sending to the fallback. An excess
request waits at most two seconds for capacity, then receives 429 with
`Retry-After` until the earliest rolling-minute slot. Daily half/quarter pacing
uses `--wrapper-fallback-rate` as its baseline. With `--wrapper-fallback-rate 0`,
normal fallback traffic remains unlimited by that setting, and the half/quarter
bands use the sponsor's 24 requests/second baseline. Threshold transitions are
logged once at 60/80/90/97%, and the next UTC day logs the previous day's totals.
UTC rollover also runs at midnight when idle.

## Wrapper paths

| Relay operation | Wrapper HTTP endpoint |
| --- | --- |
| Song parsing (/parse/song/:id) | GET /m3u8 |
| Track key template (/key) | GET /key |
| Lyrics (/lyrics/:id), including language/script parameters | GET /lyrics |
| MV and AAC-LC web playback (/mv/webplayback/:id; MV parsing also uses this) | GET /webplayback |
| MV PlayReady and AAC-LC Widevine licenses (/mv/license) | POST /license |
| Shared status cache refresh, startup checks and fallback keepalives | GET /status |

Counting classifies the fallback endpoint after stripping the URL prefix and
query string. Guarded fallback requests have automatic HTTP redirects disabled.
Unknown fallback paths count toward the total budget.
