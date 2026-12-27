---
name: create-release
description: Checks release prerequisites and guides authorized Annie Mei releases. Use when preparing, publishing, or verifying a release.
license: MIT
compatibility: Requires Python 3.11+, Git with SSH signing, ssh-keygen, and the GitHub CLI (gh)
metadata:
  audience: maintainers
  workflow: github
---

## Overview

Only the [Chief of Staff](https://ampcode.com/threads/T-01a27d05-3606-70af-8ac2-95bd72c99343) signs and pushes new bot release tags. Workers send the CoS their ticket, merged commit, version, and gate evidence and wait for the verified remote tag. The CoS rechecks the assignment and gates against current `main` before signing. Record one deployment owner before dispatching `build-release.yml` from `main` against the verified tag.

## Phase 1: Preflight (no remote mutations)

Use a scoped, recorded-authorized fetch only when needed to inspect the pinned
candidate. Do not pull, switch branches, update versions, create real tags, publish releases,
dispatch workflows, or change signing configuration/protection during preflight.
Preserve existing work. Version changes belong on an authorized ticket branch,
not on `main`. Apply semantic versioning before preparing the release candidate:
major for breaking changes, minor for compatible features, patch for fixes/refactors.

### Pin the candidate and approved signer

Identify the owner-approved full commit SHA, `vX.Y.Z` tag, and allowed SSH signing
fingerprint(s). For an assigned factory ticket, the standing delivery grant covers
selecting and recording the candidate produced by that ticket's passed gates;
it does not approve a new signer or a different repository. Preserve any narrower
owner pin. Never infer signer approval from the keys available on a machine. Inspect
remote `main` with `gh api repos/annie-mei/annie-mei/git/ref/heads/main`; a local
`origin/main` may be stale. If the commit is missing locally, use the execution
contract's scoped fetch authorization (factory policy or specific owner instruction).
Ask only if that capability is absent; do not pull or switch branches implicitly.

Run from the repository root, substituting the approved values:

```bash
python3 .agents/skills/create-release/scripts/preflight.py vX.Y.Z \
  --commit FULL_APPROVED_COMMIT_SHA \
  --approved-key 'SHA256:B7sxfUqECjy0x3k0AuOUUP4lyHG5YgeJXOZiRqwLq0I'
```

The checker requires the approved Orb key above and is for **new releases**: any existing local tag, remote tag, or GitHub release blocks
this path. Reusing an existing release requires a separate explicit plan; do not
delete or overwrite anything to make preflight pass.

The checker requires every effective `origin` push URL (including separate push
URLs and Git URL rewrites) to target `annie-mei/annie-mei` on GitHub. Standard
HTTPS and Git SSH URLs are supported; aliases and other transports fail closed.
It pins `Cargo.toml` and the matching `annie-mei` package in `Cargo.lock` to the
commit, compares remote `main`, checks tag absence and active inherited/repository
tag rules, and checks workflow visibility.
If those prerequisites permit creating a tag, it signs and verifies an actual
annotated tag in a temporary Git directory using the effective configured signer
and existing hooks. The temporary tag is removed, never pushed. A signing prompt
may require the owner; a signed commit alone is not proof of tag-signing support.
Only owner-approved fingerprints registered as **signing keys** on the authenticated
GitHub account are trusted; authentication keys alone do not qualify.

The JSON report has scope `new-release-git-and-github-preflight` and exit codes:

| Status | Exit | Meaning |
| --- | --- | --- |
| `ready` | 0 | The automated Git/GitHub checks passed; remaining checks below still apply |
| `blocked` | 1 | A known prerequisite fails; report it and stop |
| `unknown` | 2 | Evidence is unavailable or unsupported; do not treat it as passing |

GitHub authorizes an account, not an Amp thread. The thread ID check prevents accidental worker use. Ruleset `16624666` must restrict creation alone to the `bot-release-signers` team with only `InfernapeXavier`. A separate active rule must forbid updates and deletions without exceptions. Neither general admin access nor missing protections qualifies. Unsupported rules/signers and denied APIs fail closed. Known creation restrictions remain `blocked`
even when other rules are unknown; the report retains both findings.
Never substitute a signer, register a key,
disable signing/hooks, retry a failed Git operation, or relax a rule automatically.

### Complete the release gate

1. Inspect CI and required review evidence for the **exact pinned commit**. Do not
   confuse successful checks with enforced checks or skip unresolved blockers.
2. Through the existing Sentry connection, verify access to organization
   `annie-mei`, project `annie-mei`. Record a timestamped pre-deploy error baseline
   and the expected release `annie-mei@X.Y.Z`. No errors is not proof of traffic or
   health. Missing/denied telemetry is `unknown`; never print credentials or raw
   connection strings, and do not add a new token just to complete this check.
3. Read the release workflow at the pinned revision and confirm the intended
   release/deployment effects, including startup migrations. The factory grant
   does not authorize shared-database writes/migrations or infrastructure changes
   hidden inside a deployment; obtain specific approval for those effects.
   Workflow visibility does **not** establish dispatch
   permission, validity of deployment secrets, or future service readiness. Record
   these untested capabilities explicitly as `unknown`; do not probe by dispatching,
   restarting production, or relaxing controls.
4. Before a factory deployment, verify and record the existing durable rollback
   path (pinned GitHub Release assets), data compatibility, and previous
   known-good revision (`tag`, peeled 40-char `commit`, and 64-char SHA256
   digests for `annie-mei` and `mei.jpg`), then initialize local monitor state
   with `launch_monitor.py init`:
   - `build-release.yml` deletes temporary `*.backup` files after startup
     succeeds; those backups handle startup failures only.
   - Durable post-deploy recovery uses `build-release.yml` with
     `operation=rollback` plus `rollback_commit`, `rollback_binary_sha256`, and
     `rollback_image_sha256`, which verifies tag commit + asset SHA256 digests
     before staging and runs the full ANNIE-161 startup readiness loop.
   - Read known-good asset digests without executing a rollback via
     `gh release view vKNOWN_GOOD --repo annie-mei/annie-mei --json assets`. If
     assets, digests, or data compatibility are missing/unsafe, block deployment.
5. Report repository, commit, version, tag, signer fingerprint, checks with their
   evidence/time, remaining unknowns, and current authorization. Overall preflight
   is `blocked` if any check fails, otherwise `unknown` if required evidence is
   missing, otherwise `ready`. Apply the standing delivery decisions in `AGENTS.md`
   to execution-only unknowns without asking again. Report them as untested until
   execution. Stop for any other unresolved blocker or unknown.

Permission to inspect is not permission to publish. Record authorization for tag
push, release publication/edit, workflow dispatch, and production deployment from
the scoped **Factory authorization** in `AGENTS.md` or specific owner instructions.
For an eligible assigned ticket, proceed when the gates pass without requesting
the same permissions again. Do not release/deploy tooling-only changes. Preflight
does not enforce GitHub access controls or install an unattended factory executor.

## Phase 2: Authorized execution

### Create and push the signed tag

Release tags should be signed using the same configured signing mechanism as commits. For this repo, commits and tags use SSH signing via `gpg.format=ssh` and `user.signingkey`.

```bash
# Recheck remote main, tag absence and protection before this authorized mutation.
# Pin the target explicitly; do not tag the current branch's HEAD by accident.
git tag -s vX.X.X FULL_APPROVED_COMMIT_SHA -m "Release vX.X.X"
git verify-tag vX.X.X
```

Stop on either command's failure. Verify the actual tag's signer against the
approved fingerprint, not merely any locally trusted key, and confirm the peeled
commit equals the approved SHA. Only then perform the authorized push:

```bash
# Reconfirm origin's effective push URLs still target the checked repository.
git push origin vX.X.X
```

Do **not** create release tags with plain `git tag vX.X.X` when `tag.gpgsign=true`; Git may open the configured editor for the required annotated tag message. Always provide `-m "Release vX.X.X"` to keep the process non-interactive while preserving signed tags.

Pushing the tag does **not** trigger the release workflow. The workflow is dispatched manually from `main` in the next step to avoid cold tag-scoped Rust caches.

After push, verify the remote annotated object, peeled commit,
and GitHub signature status. If any differs or is unverified, stop before dispatch;
do not recreate the tag as an automatic recovery step.

### Run Release Build and Deploy

```bash
gh workflow run build-release.yml --repo github.com/annie-mei/annie-mei --ref main -f ref=vX.X.X
gh run watch EXACT_DISPATCHED_RUN_ID --repo github.com/annie-mei/annie-mei --exit-status
```

Capture the run URL/ID returned by dispatch. If unavailable, reconcile runs against
the dispatch time, event, ref, and SHA; ambiguity must stop, not trigger a second
dispatch. A successful `main` cache-warmer run is not a release deployment.

The `build-release.yml` workflow will:
- Check out the requested tag/ref
- Restore the main-scoped Rust release cache
- Validate that `vX.X.X` matches the `Cargo.toml` version
- Create or update the GitHub release and attach assets
- Create/upload Sentry release metadata and debug symbols
- Deploy to Oracle Cloud only for release refs that resolve to a `vX.Y.Z` tag

### Edit Release Notes

Edit the generated release notes to organize them into these sections:

```markdown
## Breaking Changes
- List any breaking changes (API changes, major upgrades)

## Improvements
- New features and enhancements
- New commands added

## Bug Fixes
- Bug fixes and corrections

## Dependencies
- Package updates with version changes (e.g., "Bump serde from 1.0.148 to 1.0.149")
```

Read the current release notes before an authorized edit; preserve others' edits.
You can edit via CLI or directly in the GitHub UI.

### Verify Release

```bash
# Check the release was created with assets
gh release view vX.X.X --repo github.com/annie-mei/annie-mei

# Verify the workflow completed
gh run view EXACT_DISPATCHED_RUN_ID --repo github.com/annie-mei/annie-mei
```

Also verify:
- The build logs show a Rust cache restore from the normal `main` build cache instead of `No cache found`
- Release assets are attached correctly
- Oracle deploy completed successfully
- `/healthz` passed in the workflow logs (this is the companion auth service,
  not proof of bot readiness)
- Sentry release creation and symbol upload succeeded, including steps marked
  `continue-on-error`; disclose gaps rather than relying on the overall green run

If commit association or finalization failed, keep `sentry_release_step: failure` on the original run. Under the standing grant, reconcile the pinned tag and commit range with Sentry before repairing only missing metadata. Stop on conflicting links. Use the reviewed metadata-only path, never a deployment rerun. Read back the release independently with `sentry.find_releases` through Amp, checking project membership, exact version, `lastCommit.id` and `dateReleased`.

Re-run `observe` on the same deployment and original observation window with a new observation ID, current `observed_at`, `source: amp_sentry_mcp` and a `sentry_metadata` object containing `organization`, `project`, `version`, `last_commit` and `date_released` from that read. Keep the original telemetry counts and all other checks. Missing or mismatched evidence stays unverified.

For factory deployments, complete the shared policy's smoke tests and 30-minute
Sentry observation against the recorded baseline using
`.agents/skills/create-release/scripts/launch_monitor.py` before reporting
healthy delivery.

### Automated smoke for covered backend releases

Use `"smoke_mode": "automated_backend"` in `init` only for a routine backend change with a nonempty `affected_commands` list drawn entirely from `anime`, `manga`, and `character`. Keep the default `client` mode for changes to rendered output, permissions or interaction, uncovered behavior, or unresolved risk. Repairs and rollbacks still require client evidence. The first rollout uses automated smoke only if the supervising thread confirms the change is eligible; verify it during the next authorized release, without an extra deployment or production fault injection.

1. Before dispatch, verify the exact candidate in `qa.yml`. In the Sentry baseline, set `traffic_kind: organic_discord_commands`: count actual `Received command interaction` logs in `environment:oci` over the baseline interval. Use the same receipt metric for the 30-minute comparison. Do not count all logs, spans, or probe activity as user traffic.
2. Ingest the pinned deploy run with its actual `started_at` and `completed_at`. Read the authenticated run’s deploy job log and extract exactly one `ANNIE_RELEASE_PROBE` JSON record after successful startup. Copy the record unchanged to `record-verification.release_probe`. For `running_revision`, take `observed_tag`, `observed_version`, `observed_commit`, `invocation_id`, and `startup_ready` from the pinned artifact and invocation-scoped startup and collector evidence. Add `qa: {"workflow":"qa.yml","run_id":123,"commit":"<candidate SHA>","conclusion":"success"}` from the exact commit’s verified run. Do not construct a record from local smoke results, a retry against a different invocation, or an overall green workflow. An AniList transport failure leaves the backend gate unverified; investigate before attributing a regression.
3. In `observe`, use the existing 30-minute Sentry comparison with `traffic_kind: organic_discord_commands` and `traffic_events` from the release-specific receipt query. The reply grace period below does not extend that window. Client smoke and automated smoke both check matching Discord delivery evidence.
4. At or after the 30-minute deadline, the authorized rollout owner uses the existing read-only `bot-telemetry.yml` workflow on `main`. Verify `active=yes`, `same_process=yes`, and the same invocation and binary digest as the deploy record. Include `running_service: {"source":"bot-telemetry.yml","captured_at":"<readback time>","active":true,"invocation_id":"<systemd ID>","binary_sha256":"<digest>"}` in the closing observation. Missing telemetry or zero organic traffic cannot pass the health gate. Report backend smoke, actual Discord acknowledgement and final reply outcomes, and overall health separately. Commands with no actual use remain unverified for live delivery even when the launch is healthy.

### Discord delivery evidence in either smoke mode

For a client-mode release whose executable supports `organic_discord_delivery` logs, set `running_revision.organic_delivery_supported: true` when recording the verified invocation. Collect delivery evidence for the first rollout even if it uses client mode. Leave the flag unset only for older executables without this telemetry. A client pass does not waive a failed acknowledgement or reply for the verified invocation.

Query `organic_discord_delivery` logs in `environment:oci` for the pinned release and `invocation_id`, grouped by `command`, `stage`, and `outcome`. Filter both stages by `ack_at_ms:>=<window_start epoch milliseconds> ack_at_ms:<window_end epoch milliseconds>`. `window_start` is the deploy run start; `window_end` is the elapsed observation cutoff, capped at the 30-minute deadline. Query log emission timestamps from `window_start` up to `queried_through` (exclusive). At closeout, `queried_through` can extend up to one minute past the deadline, never into the future. This includes late replies for in-window acknowledgements without counting interactions acknowledged after the cutoff. Query again inside the same bounded interval if Sentry ingestion lags.

Pass `organic_delivery: {"source":"amp_sentry_mcp","release":"<Sentry release>","invocation_id":"<systemd ID>","window_start":"<run start>","window_end":"<acknowledgement cutoff>","queried_through":"<emission cutoff>","counts":{"anime":{"ack":{"accepted":1},"reply":{"expected":1}}}}`. Use `{}` only after a successful query with no rows. Keep `fallback` distinct from `expected`, and investigate rejected edits, timeouts and transport errors. If matched reply counts are still missing at closeout, leave delivery unverified.

### Post-startup Launch Monitoring and Bounded Recovery

**Automation ownership:**
- **`launch_monitor.py` automates** local per-launch JSON state, pre-deploy
  validation (pinned release asset SHA256 digests, data compatibility, explicit
  timestamped Sentry baseline), single-deployment tracking per `commit:run_id`
  (ignoring `push`/non-tag cache runs, rejecting unplanned tags, deduplicating
  events while merging late job-log evidence), running-revision and affected
  command smoke checks (rejecting auth `/healthz` alone), full-window 30-minute
  rate-normalized error and traffic comparison (never letting a lone point
  sample, missing baseline, wrong release, or silence pass as healthy), sticky
  regression locks, bounded recovery (attributable only, max 2 registered
  repairs via `plan-repair` with fresh data compatibility, immediate safe
  rollback or escalation), and postmortem + single unassigned backlog follow-up
  generation.
- **The supervising Amp thread owns** live external reads and authorized actions:
  reading Sentry through Amp's connected Sentry integration (never assuming
  `SENTRY_AUTH_TOKEN` upload credentials can read), inspecting GitHub runs/logs
  and release asset digests, collecting deployed or client smoke evidence,
  alerting the owner immediately on serious regressions/escalations
  (direct message/mention in the active Amp thread plus `notify_user` push
  notification when available), implementing gated repair PRs/tags/dispatches,
  dispatching pinned rollbacks, and creating/reusing one unassigned backlog
  issue in Linear.

**Commands and input examples** (store state under `.amp/in/orb-backup/`):

```bash
# 1. Pre-deploy init (exit 0=ready, 1=blocked, 2=unknown)
python3 .agents/skills/create-release/scripts/launch_monitor.py init \
  --state .amp/in/orb-backup/launch-v3.12.0.json --input - <<'JSON'
{
  "ticket": "ANNIE-242",
  "affected_commands": ["ping", "anime"],
  "candidate": {"tag": "v3.12.0", "commit": "<40-char-sha>", "sentry_release": "annie-mei@3.12.0"},
  "known_good": {
    "tag": "v3.11.1",
    "commit": "<40-char-known-good-sha>",
    "assets": {"annie-mei": "<64-char-sha256>", "mei.jpg": "<64-char-sha256>"}
  },
  "data_compatibility": {"status": "compatible", "reason": "No irreversible migrations"},
  "rollback_path": {"method": "github_release_assets", "verified_without_execution": true},
  "sentry_baseline": {
    "organization": "annie-mei", "project": "annie-mei", "source": "amp_sentry_mcp",
    "access_status": "verified", "captured_at": "2026-12-15T20:00:00Z",
    "window_minutes": 1440, "error_events": 0, "unresolved_issues": 0, "traffic_events": 480
  }
}
JSON

# 2. Ingest workflow event (ignores cache builds; deduplicates; merges late Sentry step logs)
python3 .agents/skills/create-release/scripts/launch_monitor.py ingest-event \
  --state .amp/in/orb-backup/launch-v3.12.0.json --input - <<'JSON'
{
  "event_id": "run-200-completed", "event_name": "workflow_dispatch", "requested_ref": "v3.12.0",
  "run_id": 200, "commit": "<40-char-sha>", "operation": "deploy", "workflow_status": "completed",
  "conclusion": "success", "deploy_job_conclusion": "success",
  "sentry_release_step": "success", "completed_at": "2026-12-15T20:05:00Z"
}
JSON

# 3. Record running revision + affected Discord command smoke checks
python3 .agents/skills/create-release/scripts/launch_monitor.py record-verification \
  --state .amp/in/orb-backup/launch-v3.12.0.json --input - <<'JSON'
{
  "running_revision": {"observed_tag": "v3.12.0", "observed_version": "3.12.0", "startup_ready": true, "invocation_id": "<systemd-invocation-id>"},
  "smoke_tests": {"auth_healthz_only": false, "commands": [{"name": "ping", "status": "passed"}, {"name": "anime", "status": "passed"}]}
}
JSON

# 4. Record Sentry observation covering [window_start, window_end] (cumulative or contiguous windows must cover full 30m)
python3 .agents/skills/create-release/scripts/launch_monitor.py observe \
  --state .amp/in/orb-backup/launch-v3.12.0.json --input - <<'JSON'
{
  "observation_id": "obs-30m", "observed_at": "2026-12-15T20:35:00Z",
  "window_start": "2026-12-15T20:05:00Z", "window_end": "2026-12-15T20:35:00Z",
  "source": "amp_sentry_mcp", "telemetry_status": "available", "sentry_release": "annie-mei@3.12.0",
  "error_events": 0, "new_issues": 0, "critical_errors": 0, "traffic_events": 12, "service_active": true
}
JSON

# 5. Before dispatching a gated repair (max 2), register it with fresh data compatibility against known-good
python3 .agents/skills/create-release/scripts/launch_monitor.py plan-repair \
  --state .amp/in/orb-backup/launch-v3.12.0.json --input - <<'JSON'
{"tag": "v3.12.1", "commit": "<40-char-repair-sha>", "data_compatibility": {"status": "compatible", "reason": "Code-only fix"}}
JSON

# 6. After any failed deploy, repair, rollback, or escalation, write postmortem + 1 unassigned backlog payload
python3 .agents/skills/create-release/scripts/launch_monitor.py record-incident \
  --state .amp/in/orb-backup/launch-v3.12.0.json --postmortem-out .amp/in/orb-backup/postmortem.md --input incident.json
```

**Owner alert rule:** Whenever `launch_monitor.py` emits an alert with
`"owner_action": "notify_owner_immediately"` (serious regression, failed
deployment/rollback, repair cap exhausted, or unsafe rollback), immediately
report the revision, impact, evidence, and action taken or decision needed to
the owner in the supervising Amp thread (and call `amp.notify_user` when
available) before pausing or continuing recovery.

## Rollback Procedure

The factory policy authorizes restoring the recorded previous known-good
deployment through the pinned GitHub Release rollback path after two failed
repairs or when the bot is down (only while `safe_to_rollback` is `true`):

```bash
gh workflow run build-release.yml --repo github.com/annie-mei/annie-mei --ref main \
  -f ref=vKNOWN_GOOD \
  -f operation=rollback \
  -f rollback_commit=FULL_KNOWN_GOOD_SHA \
  -f rollback_binary_sha256=KNOWN_GOOD_BINARY_SHA256 \
  -f rollback_image_sha256=KNOWN_GOOD_IMAGE_SHA256
```

`build-release.yml` verifies that `refs/tags/vKNOWN_GOOD` peels to
`rollback_commit`, downloads `annie-mei` and `mei.jpg` from that GitHub
Release, checks both SHA256 digests with `sha256sum --check --strict` before
staging, and runs the full ANNIE-161 startup readiness loop. After rollback
succeeds, verify the restored revision and affected command smoke checks via
`record-verification`, notify the owner, and record the incident postmortem plus
one unassigned backlog follow-up. If rollback itself fails startup or regresses,
stop automatic recovery and escalate immediately. Tag replacement/deletion,
protection changes, destructive data operations, and incompatible rollbacks
remain excluded and require a separate safe recovery decision.

## Validate this skill's checkers

```bash
python3 .agents/skills/create-release/scripts/test_preflight.py -v
python3 .agents/skills/create-release/scripts/test_launch_monitor.py -v
```

Tests use disposable repositories, generated SSH keys, offline fixture payloads,
and a simulated clock (`--now`). They require no personal credentials and make
no live GitHub, Sentry, or production changes. Both run in `scripts/verify.sh`
and the Cargo Test CI workflow.

## Notes

- `main` pushes run `build-release.yml` as a cache warmer and do not create a release or deploy
- Releases are manual: `gh workflow run build-release.yml --repo github.com/annie-mei/annie-mei --ref main -f ref=vX.X.X`
- Releases are built on ARM64 runners for Oracle Cloud deployment
- Release runs restore cache but skip saving large caches on the critical deploy path
- The binary is validated before deployment; if validation fails, the deploy auto-rolls back
