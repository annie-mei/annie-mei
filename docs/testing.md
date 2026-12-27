# Testing Discord command plumbing

Annie Mei uses deterministic protocol tests, a read-only release probe for
three AniList searches, and client checks in a dedicated Discord guild when a
change needs them.

## Automated protocol tests

Run the Discord plumbing suite with:

```sh
cargo test --test discord_plumbing
```

The suite deserializes synthetic Discord interaction payloads into Serenity
models, resolves each command through Annie Mei's command catalog, and points
Serenity's real HTTP client at a local mock server. It currently verifies:

- `/ping` sends the expected immediate interaction callback route and JSON;
- invalid `/anime` input sends a deferred callback followed by an edit to the
  original interaction response;
- a rejected `/anime` acknowledgement sends no final edit; and
- command definitions have unique names that match the runtime router.

Fixtures under `tests/fixtures/interactions/` contain only synthetic IDs and
tokens. These tests must remain deterministic and must not require Discord,
AniList, MAL, Spotify, LLM, database, or Redis credentials.

The complete repository suite remains:

```sh
cargo test --all-features
```

On Linux, the full suite includes a Serenity TLS test. Install `python3` with
SSL support and the OpenSSL CLI (1.1.1 or newer, with `openssl req -addext`)
to run this test. It uses loopback servers and synthetic certificates and
does not need Discord credentials. To run it alone, use
`cargo test --locked --test tls_verification`.

## Read-only release smoke probe

For a local check against live AniList, run `cargo build --locked --bin annie-mei`
and `env -i ./target/debug/annie-mei release-smoke`. It runs the search and embed
code for Cowboy Bebop (`/anime`), One Piece (`/manga`), and Spike Spiegel
(`/character`, spoilers off), checking result kind, entity, and link. A marked
character fixture also checks that the renderer hides spoilers while keeping
public text. The probe starts no Gateway session, sends no Discord interactions,
and neither reads nor writes the shared cache or database.

The JSON contains only one verdict per command: `passed`, `mismatched`, or
`unverified` (no usable upstream result). Local results do not count as release
evidence. The deploy workflow runs the probe from the verified executable and
records its version, commit, and systemd invocation. The
[release procedure](../.agents/skills/create-release/SKILL.md#automated-smoke-for-covered-backend-releases)
explains when it can replace a client check and how to check real Discord
acknowledgements and replies separately.

Run the offline probe with `cargo test --lib release_smoke`, validation of the
launch gate with `python3 .agents/skills/create-release/scripts/test_launch_monitor.py`,
and the disposable application journeys with `scripts/qa.sh`.

## Live Discord smoke test

Use this for meaningful changes to rendering, permissions, or interaction, for
uncovered commands, and when deployed evidence leaves risk unresolved.

### Prerequisites

1. Create a Discord application used only for testing and add its bot to a
   private test guild with the `bot` and `applications.commands` scopes.
2. Use test-specific infrastructure and credentials. Never point the smoke
   run at the production bot token, guild, database, or Redis instance.
3. Configure the environment variables required by the bot, using the test
   application's token as `DISCORD_TOKEN`.

### Checklist

1. Start Annie Mei with `cargo run` and wait for the ready log confirming that
   commands were registered.
2. In the Discord client, invoke `/ping`.
   - Confirm Discord shows a single immediate response mentioning the caller.
   - Confirm the bot logs receipt of the command without exposing a raw user ID
     or interaction token.
3. Invoke `/anime search:One Piece`.
   - Confirm Discord shows the deferred/loading state before the final embed.
   - Confirm the final response replaces the loading state rather than posting
     an unrelated second message.
4. Invoke `/anime` with a search term longer than 255 characters.
   - Confirm the deferred response is replaced with the validation message and
     no AniList result is shown.
5. Invoke `/settings` and use one displayed control.
   - Confirm the component interaction updates or acknowledges the original
     response without Discord reporting that the interaction failed.
6. Stop the bot and retain only redacted logs needed to diagnose failures.

The command invocations are intentionally manual. Discord does not expose a
supported API for invoking a slash command as a user, bot accounts cannot do
so on a user's behalf, and automating a normal user account is prohibited
self-botting. An agent can prepare the environment, start the bot, and inspect
the results, but a human must perform the Discord-client actions.
