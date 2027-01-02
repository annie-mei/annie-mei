# Discord command latency

Use [Sentry Logs](https://annie-mei.sentry.io/explore/logs/) for the `annie-mei`
project. These logs are independent of sampled traces and begin with bot 3.13.0.
They cover registered slash commands, not buttons or other interactions. A success
means the Serenity API call returned successfully; it does not prove that Discord
displayed the reply.

## Query a closed cohort

Pick an `ENV` and a release, then choose UTC receipt hours that ended at least
one hour ago. Leave enough room on both sides of the Sentry event time range for
starts and late completions. `receipt_hour` is the Unix timestamp divided by 3600,
rounded down. For example, `date -u -d '2027-01-01 23:00:00' +%s` returns
`1798844400`, and the cohort is `499679`. Use the same cohort filter for every
query. Widen the buffer and recheck before treating a count gap as persistent.

In Explore → Logs, add the following to each search below, replacing the example
environment, release and hour with your selection:

```text
environment:oci release:annie-mei@3.13.0 tags[receipt_hour,number]:499679
```

To report several hours together, use both `tags[receipt_hour,number]:>=<first>`
and `tags[receipt_hour,number]:<=<last>`. Group every result by `command`,
`environment`, and `release` and include `count()`. The same searches and columns
work with `sentry.search_logs` (`organizationSlug` and `projectSlug`: `annie-mei`).

| Query to append | Additional columns | What to read |
| --- | --- | --- |
| `"discord_command_latency_started"` | None | Receipts |
| `"discord_command_latency_finished"` | `outcome`, `ack_status`, `reply_status` | Terminal counts and reasons |
| `"discord_command_latency_finished" ack_status:accepted` | `p50(tags[ack_ms,number])`, `p95(tags[ack_ms,number])`, `p99(tags[ack_ms,number])` | Acknowledgement latency, ms; count is the sample size |
| `"discord_command_latency_finished" reply_status:accepted` | `p50(tags[final_ms,number])`, `p95(tags[final_ms,number])`, `p99(tags[final_ms,number])` | Final reply latency, ms; count is the sample size |

The main percentiles use accepted calls. To inspect failed attempts separately,
filter `ack_status` or `reply_status` to `rejected`, `timeout`, or `transport_error`
and use the matching duration. Failed attempts have timings; missing calls do not.
Use `ack_mode:direct` or `ack_mode:deferred` to compare modes. A direct reply has
equal acknowledgement and final times; a defer and its edit have separate times
from receipt. Report a percentile as sparse when its sample has fewer than 20
values for p50, 100 for p95, or 500 for p99. These floors are reporting conventions,
not confidence intervals. Do not turn missing rows or samples into zero latency.

For each group, sum the terminal rows. Report `(ack_failed + reply_failed) / starts`
as the observed Discord delivery failure rate and show `fallback` and `rejected`
separately. `rejected` as an outcome means that Discord accepted a reply explaining
a validation or policy rejection. `ack_failed` takes precedence if both attempts
failed; the status columns still show the two results separately. Report missing
completions as `missing_ack + missing_reply` terminal rows **plus** `starts - terminals`
when that difference is nonnegative. The difference is an aggregate gap, not a list
of individually matched invocations: process loss, delayed ingestion or dropped
logs can all contribute. Treat a negative difference or zero starts as unknown.

For example, a controlled `/anime` cohort with five starts and four terminal rows
(`success`, `fallback`, `reply_failed` with timeout, and `missing_reply`) has a 20%
observed failure rate and two missing completions. If the accepted acknowledgement
times are 10, 20, 30 and 40 ms, and the accepted final times are 100 and 300 ms, the
two latency rows have four and two samples respectively. An offline nearest-rank
replay yields p50/p95/p99 of 20/40/40 ms and 100/300/300 ms. All percentiles are
sparse; Sentry's approximation can differ from the replay.
The fake transport test `unsampled_commands_emit_one_terminal_log_with_discord_timings`
exercises the event schema without writing to Sentry. Production custom-field
filters need an ingested sample before Sentry can validate the field names.

## Read a slow `/songs` reply

Filter the terminal query to `command:songs` and inspect `anilist_ms`, `mal_ms`,
`redis_read_ms`, `redis_write_ms`, `spotify_ms`, and `discord_ms`. Each counts
completed calls at the service boundary; Spotify excludes Redis reads and writes.
These times are sums of work, not a wall-clock partition. Scheduling, parsing,
formatting and work still in flight at cancellation need not appear in the sums.
For cache reads, `cache_hits`, `cache_negative_hits`, `cache_misses`, and
`cache_read_errors` count entries, except an entire failed request counts as one
read error. `cache_write_errors` counts failed writes. An absent Spotify link can
be an intentional negative cache hit. New logs contain no command input, user or
Discord identifiers, or cache keys. Analytics opt-out continues to suppress raw
analytics content; it does not disable these operational timings.
