# Wrapper quota guard

The server relay guards the public wrapper budget before sending requests. The
existing per-IP limits and global wrapper rate/concurrency settings still apply.
Only real wrapper attempts consume daily budget; cache hits and local refusals do
not. Primary and fallback attempts share one budget and each attempt counts, even
when the upstream fails. Browser connections to a local wrapper are outside this
server-side guard.

## Configuration

| Flag | Default | Meaning |
| --- | --- | --- |
| --quota-state-file | wrapper-quota.json | Persistent counters, relative to the working directory |
| --quota-safety | 0.9 | Effective daily budget = nominal cap × safety, with 0 < safety ≤ 1 |
| --quota-total | 15000 | Total nominal wrapper requests per UTC day |
| --quota-key | 4500 | Nominal /key requests per UTC day |
| --quota-license | 900 | Nominal /license requests per UTC day |
| --quota-lyrics | 2400 | Nominal /lyrics requests per UTC day |
| --quota-m3u8 | 12000 | Nominal /m3u8 requests per UTC day |
| --quota-status | 9000 | Nominal /status requests per UTC day |
| --lyrics-rate | 10 | Global /lyrics sends per rolling 60 seconds; 0 disables this limit |
| --quota-disable | false | Bypass all quota checks, state-file access and lyrics burst protection |

A daily cap of 0 disables only that cap. The total budget still applies when an
endpoint cap is 0. The independent lyrics burst guard still applies when daily
caps are 0; use --lyrics-rate 0 as well for full passthrough, or --quota-disable.
There is no separate sponsor cap for /webplayback: it counts toward the total.

For example, retain production rate limits and persist the counters on a mounted
volume (the service account needs write permission on its directory):

    fantastic --wrapper-rate 4 --wrapper-concurrency 8 --client-rate 20 --client-concurrency 3 --quota-state-file /var/lib/fantastic/wrapper-quota.json

Keep the same state path across restarts and releases. One relay process owns a
state file: this is not a distributed quota coordinator. Other users of the same
sponsor group can consume quota outside this relay; the safety reserve cannot
measure their usage. A missing or corrupt file starts at zero with a warning, so
do not delete the state during a deploy. Atomic replacement prevents partial
JSON files; admission is persisted before dispatch, conservatively counting a
request canceled in the narrow interval between admission and network send.
Unreadable state or a failed state write blocks upstream dispatch with a local
429. Fix storage permissions rather than deleting the counters. A read failure
requires restarting the guard after fixing storage; transient write failures are
retried on the next request.

## Daily policy

Both the endpoint and total fractions are evaluated; the stricter result wins.

| Used / (cap × safety) | Lyrics and status | Playback: m3u8, license, key, webplayback |
| --- | --- | --- |
| Below 60% | Normal | Normal |
| 60% to below 80% | Half send rate | Half send rate |
| 80% to below 90% | Quarter send rate | Quarter send rate |
| 90% to below 97% | HTTP 429 | Quarter send rate |
| At least 97% | HTTP 429 | HTTP 429 |

Daily rejections include Retry-After in seconds until UTC midnight. Status may
serve the existing shared successful cache during a daily stop, even after its
normal TTL. Without a usable cache it returns 429. Usage fractions are exposed
additively in /status while enabled; existing fields remain available.

The lyrics burst limit is global across IPs and fallback attempts. An excess
request waits at most two seconds for capacity, then receives 429 with
Retry-After until the earliest rolling-minute slot. Daily half/quarter pacing
queues requests rather than rejecting them. Threshold transitions are logged
once at 60/80/90/97%, and the next UTC day logs the previous day's totals.
Pacing uses the configured wrapper rate as its baseline. With --wrapper-rate 0,
normal traffic remains unlimited; only the half/quarter bands use the sponsor's
24 requests/second baseline. UTC rollover also runs at midnight when idle.

## Wrapper paths

| Relay operation | Wrapper HTTP endpoint |
| --- | --- |
| Song parsing (/parse/song/:id) | GET /m3u8 |
| Track key template (/key) | GET /key |
| Lyrics (/lyrics/:id), including language/script parameters | GET /lyrics |
| MV and AAC-LC web playback (/mv/webplayback/:id; MV parsing also uses this) | GET /webplayback |
| MV PlayReady and AAC-LC Widevine licenses (/mv/license) | POST /license |
| Shared status cache refresh and startup checks | GET /status |

Counting uses the actual wrapper request path, not incoming relay route names;
wrapper URL path prefixes and query strings do not change the endpoint class.
Automatic HTTP redirects are disabled while guarding to prevent uncounted
wrapper requests. Unknown wrapper paths count toward the total budget.
