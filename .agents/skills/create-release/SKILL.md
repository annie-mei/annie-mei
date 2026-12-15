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

This skill guides you through creating a release for Annie Mei using trunk-based development. Releases are created by tagging commits on `main`, then manually running `build-release.yml` from `main` against the release tag so the build can reuse the Rust release cache warmed by normal `main` builds.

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
  --approved-key 'SHA256:APPROVED_SIGNING_FINGERPRINT'
```

Repeat `--approved-key` only for additional owner-approved keys. The checker is
for **new releases**: any existing local tag, remote tag, or GitHub release blocks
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

Unsupported rules/signers and denied APIs fail closed. An admin exemption does
not make a creation restriction pass. Known creation restrictions remain `blocked`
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
4. Before a factory deployment, verify and record the existing rollback method,
   data compatibility, and previous known-good artifact/revision retained for the
   entire observation and repair window, and initialize the local launch monitor
   state with `python3 .agents/skills/create-release/scripts/launch_monitor.py init`:
   - `build-release.yml` retains the previous binary, `mei.jpg`, `VERSION`,
     `SHA256SUMS`, and `METADATA` in `/opt/annie-mei/recovery/last-known-good`
     after startup succeeds, and supports `operation=rollback` to redeploy an
     existing GitHub Release's `annie-mei` and `mei.jpg` assets without rebuilding.
   - Bounded repair deploys pass `-f preserve_recovery=true` so they do not
     overwrite the pre-incident recovery snapshot.
   - Startup-only temporary backups (`*.backup`) are still removed on startup
     success and are not a post-deploy rollback plan on their own.
   - Verify that the previous known-good GitHub Release still has `annie-mei`
     and `mei.jpg` assets and that the candidate has no irreversible data
     incompatibility without executing a rollback. If no usable recovery path is
     established, block deployment and report the missing prerequisite.
5. Report repository, commit, version, tag, signer fingerprint, checks with their
   evidence/time, remaining unknowns, and current authorization. Overall preflight
   is `blocked` if any check fails, otherwise `unknown` if required evidence is
   missing, otherwise `ready`. Stop for unresolved blockers/unknowns. The owner may
   explicitly authorize proceeding with a named untestable capability; retain that
   limitation in the report rather than relabeling it verified.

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

For factory deployments, complete the shared policy's smoke tests and 30-minute
Sentry observation against the recorded baseline using
`.agents/skills/create-release/scripts/launch_monitor.py` before reporting
healthy delivery.

### Post-startup Launch Monitoring and Bounded Recovery

Keep automation boundaries explicit:

- **`launch_monitor.py` owns** local per-launch state, pre-deploy recovery and
  baseline validation, single-deployment tracking per `commit:run_id` (ignoring
  `push` cache-warmer and non-tag runs, deduplicating events and observations),
  running-revision and smoke-test evaluation (rejecting auth `/healthz` alone as
  bot readiness), 30-minute baseline comparison (treating missing traffic,
  telemetry, or smoke evidence as `unverified`), bounded recovery decisions
  (attributable regressions only, at most 2 gated repairs, restarted 30-minute
  windows on redeploy, safe rollback vs. escalation), and rendering the
  postmortem + single unassigned backlog prevention payload.
- **The supervising Amp thread owns** live external reads and authorized actions:
  reading Sentry through Amp's connected Sentry integration (never assuming
  `SENTRY_AUTH_TOKEN` release-upload credentials have read permission), inspecting
  GitHub workflow runs and release assets, running/collecting affected Discord
  command smoke evidence, alerting the owner immediately on serious regressions
  or unsafe rollbacks, landing gated repair PRs/tags/dispatches (with
  `-f preserve_recovery=true`), dispatching authorized rollbacks, and creating
  or reusing the single linked unassigned backlog issue in Linear after an
  incident.

Run the monitor commands against a local state file (for example under
`.amp/in/orb-backup/`):

```bash
# 1. Pre-deploy gate (known-good artifact, data compatibility, rollback path, Sentry baseline)
python3 .agents/skills/create-release/scripts/launch_monitor.py init \
  --state .amp/in/orb-backup/launch-vX.Y.Z.json --input predeploy.json

# 2. Track workflow events (ignores push/non-tag cache builds; deduplicates events)
python3 .agents/skills/create-release/scripts/launch_monitor.py ingest-event \
  --state .amp/in/orb-backup/launch-vX.Y.Z.json --input event.json

# 3. Record running revision and affected command smoke tests
python3 .agents/skills/create-release/scripts/launch_monitor.py record-verification \
  --state .amp/in/orb-backup/launch-vX.Y.Z.json --input verification.json

# 4. Observe Sentry release vs. baseline across the 30-minute window
python3 .agents/skills/create-release/scripts/launch_monitor.py observe \
  --state .amp/in/orb-backup/launch-vX.Y.Z.json --input observation.json

# 5. After any failed deployment, repair, rollback, or escalation, record postmortem
python3 .agents/skills/create-release/scripts/launch_monitor.py record-incident \
  --state .amp/in/orb-backup/launch-vX.Y.Z.json --input incident.json \
  --postmortem-out .amp/in/orb-backup/postmortem-vX.Y.Z.md
```

## Rollback Procedure

The factory policy authorizes restoring the recorded previous known-good deployment
through the existing, data-compatible rollback path after two failed repairs or
when the bot is down:

```bash
gh workflow run build-release.yml --repo github.com/annie-mei/annie-mei \
  --ref main -f ref=vKNOWN_GOOD -f operation=rollback -f preserve_recovery=true
```

This downloads the pinned `annie-mei` and `mei.jpg` assets from the existing
GitHub Release for `vKNOWN_GOOD`, preserves the host recovery snapshot in
`/opt/annie-mei/recovery/last-known-good`, and runs the full ANNIE-161 startup
readiness checks before completing. After rollback succeeds, verify the running
revision and affected command smoke checks with `record-verification`, notify
the owner, and record the incident postmortem plus one unassigned backlog
prevention follow-up. Otherwise obtain specific rollback approval. Tag
replacement/deletion, protection changes, destructive data operations, and
incompatible rollbacks remain excluded and require a separate safe recovery
decision. Deleting a release or tag does not roll back a running service; never
use destructive cleanup as a retry.

## Validate this skill's checkers

```bash
python3 .agents/skills/create-release/scripts/test_preflight.py -v
python3 .agents/skills/create-release/scripts/test_launch_monitor.py -v
```

Tests use disposable repositories, generated SSH keys, offline fixture payloads,
and a simulated clock (`--now`). They do not require personal credentials or
change real tags, Sentry state, or remote deployments. Both commands run in
`scripts/verify.sh` and the Cargo Test CI workflow.

## Notes

- `main` pushes run `build-release.yml` as a cache warmer and do not create a release or deploy
- Releases are manual: `gh workflow run build-release.yml --repo github.com/annie-mei/annie-mei --ref main -f ref=vX.X.X`
- Releases are built on ARM64 runners for Oracle Cloud deployment
- Release runs restore cache but skip saving large caches on the critical deploy path
- The binary is validated before deployment; if validation fails, the deploy auto-rolls back
