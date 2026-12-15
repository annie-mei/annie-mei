#!/usr/bin/env python3
"""Lightweight post-startup launch monitor and bounded recovery planner for Annie Mei.

This script manages local JSON state for one deployment per revision and GitHub
Actions workflow run without running a permanent service or storing credentials.
Live external reads (GitHub, Sentry via Amp's Sentry connection, Discord smoke
checks, Linear follow-ups, and authorized workflow dispatches) remain owned by
the supervising Amp thread and are passed in as structured JSON evidence.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
import tempfile
from datetime import UTC, datetime, timedelta
from pathlib import Path
from typing import Any

REPOSITORY = "annie-mei/annie-mei"
SENTRY_ORG = "annie-mei"
SENTRY_PROJECT = "annie-mei"
OBSERVATION_WINDOW_MINUTES = 30
MAX_AUTOMATIC_REPAIRS = 2
TAG_RE = re.compile(r"^v\d+\.\d+\.\d+$")
SHA_RE = re.compile(r"^[0-9a-f]{40}$")

AUTOMATION_OWNERSHIP = {
    "script": [
        "Pre-deployment recovery plan validation (known-good artifact, data compatibility, rollback path, Sentry baseline)",
        "Single-deployment tracking per revision and workflow run, ignoring cache builds and deduplicating events",
        "Running-revision verification and smoke-test evidence evaluation (rejecting auth /healthz alone as bot readiness)",
        "30-minute observation window evaluation against pre-deploy Sentry baseline (fail-closed on missing evidence)",
        "Bounded recovery state machine (attributable regressions only, max 2 gated repairs, observation restart on redeploy, safe rollback vs. escalation)",
        "Incident postmortem and single unassigned backlog prevention follow-up payload generation",
    ],
    "supervising_amp_thread": [
        "Reading live Sentry baselines and observation snapshots through Amp's connected Sentry integration (never assuming SENTRY_AUTH_TOKEN upload credentials have read access)",
        "Inspecting GitHub Actions workflow runs, job logs, release assets, and remote main via gh/GitHub API",
        "Executing or collecting affected Discord command smoke-test evidence and verifying running revision evidence",
        "Alerting the owner immediately on serious regressions or unsafe rollbacks",
        "Implementing gated repair PRs, creating signed release tags, and dispatching build-release.yml (deploy with preserve_recovery=true or rollback) when authorized",
        "Creating or reusing the single linked unassigned backlog prevention issue in Linear after an incident",
    ],
}


class MonitorError(ValueError):
    """Raised when input evidence or state violates monitor invariants."""


def parse_timestamp(raw: str | None, *, default_now: datetime | None = None) -> datetime:
    if raw is None:
        return default_now or datetime.now(UTC)
    if not isinstance(raw, str) or not raw.strip():
        raise MonitorError("Timestamp must be a non-empty ISO-8601 string")
    value = raw.strip()
    if value.endswith("Z"):
        value = value[:-1] + "+00:00"
    try:
        parsed = datetime.fromisoformat(value)
    except ValueError as error:
        raise MonitorError(f"Invalid ISO-8601 timestamp: {raw}") from error
    if parsed.tzinfo is None:
        raise MonitorError(f"Timestamp must include a timezone offset or Z: {raw}")
    return parsed.astimezone(UTC)


def format_timestamp(value: datetime) -> str:
    return value.astimezone(UTC).isoformat().replace("+00:00", "Z")


def read_json(path: str | Path) -> dict[str, Any]:
    if str(path) == "-":
        raw = sys.stdin.read()
    else:
        raw = Path(path).read_text(encoding="utf-8")
    try:
        data = json.loads(raw)
    except ValueError as error:
        raise MonitorError(f"Invalid JSON input ({path}): {error}") from error
    if not isinstance(data, dict):
        raise MonitorError(f"JSON input ({path}) must be an object")
    return data


def write_json_atomic(path: Path, data: dict[str, Any]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile(
        mode="w",
        encoding="utf-8",
        dir=path.parent,
        prefix=f".{path.name}.",
        suffix=".tmp",
        delete=False,
    ) as handle:
        json.dump(data, handle, indent=2, sort_keys=True)
        handle.write("\n")
        temp_path = Path(handle.name)
    temp_path.replace(path)


def load_state(path: Path) -> dict[str, Any]:
    if not path.exists():
        raise MonitorError(f"Monitor state file does not exist: {path}")
    return read_json(path)


def require_non_empty_str(data: dict[str, Any], key: str, *, context: str = "") -> str:
    value = data.get(key)
    if not isinstance(value, str) or not value.strip():
        prefix = f"{context}." if context else ""
        raise MonitorError(f"Missing or empty string field: {prefix}{key}")
    return value.strip()


def require_non_negative_int(data: dict[str, Any], key: str, *, context: str = "") -> int:
    value = data.get(key)
    if isinstance(value, bool) or not isinstance(value, int) or value < 0:
        prefix = f"{context}." if context else ""
        raise MonitorError(f"Field must be a non-negative integer: {prefix}{key}")
    return value


def validate_tag(tag: str, label: str = "tag") -> str:
    if not TAG_RE.fullmatch(tag):
        raise MonitorError(f"{label} must match vX.Y.Z: {tag}")
    return tag


def validate_sha(sha: str, label: str = "commit") -> str:
    if not SHA_RE.fullmatch(sha):
        raise MonitorError(f"{label} must be a 40-character lowercase hex SHA: {sha}")
    return sha


def expected_release_for_tag(tag: str) -> str:
    validate_tag(tag)
    return f"annie-mei@{tag.removeprefix('v')}"


def validate_sentry_source(source: Any, *, context: str) -> tuple[str, list[str]]:
    """Reject assumptions that a release upload token provides Sentry read access."""
    blockers: list[str] = []
    if not isinstance(source, str) or not source.strip():
        return "unknown", [f"{context}: Sentry read source is missing"]
    normalized = source.strip()
    if normalized in {"sentry_upload_token", "SENTRY_AUTH_TOKEN", "release_upload_token"}:
        blockers.append(
            f"{context}: release upload token cannot be assumed to have Sentry read permission; "
            "use Amp's connected Sentry integration or an explicit read-verified source"
        )
    return normalized, blockers


def evaluate_rollback_readiness(predeploy: dict[str, Any]) -> dict[str, Any]:
    blockers: list[str] = []
    unknowns: list[str] = []

    known_good = predeploy.get("known_good")
    if not isinstance(known_good, dict):
        return {
            "status": "blocked",
            "safe_to_rollback": False,
            "blockers": ["Missing known_good record"],
            "unknowns": [],
            "rollback_dispatch": None,
        }

    kg_tag = known_good.get("tag")
    kg_commit = known_good.get("commit")
    if not isinstance(kg_tag, str) or not TAG_RE.fullmatch(kg_tag):
        blockers.append("known_good.tag must be a valid vX.Y.Z tag")
    if not isinstance(kg_commit, str) or not SHA_RE.fullmatch(kg_commit):
        blockers.append("known_good.commit must be a 40-character lowercase commit SHA")

    assets = known_good.get("release_assets")
    if not isinstance(assets, list):
        blockers.append("known_good.release_assets must list retained release assets")
        assets_set: set[str] = set()
    else:
        assets_set = {item for item in assets if isinstance(item, str)}
    missing_assets = sorted({"annie-mei", "mei.jpg"} - assets_set)
    if missing_assets:
        blockers.append(
            f"Known-good GitHub release is missing required assets: {', '.join(missing_assets)}"
        )

    rollback_path = predeploy.get("rollback_path")
    if not isinstance(rollback_path, dict):
        blockers.append("Missing rollback_path record")
        rollback_path = {}

    method = rollback_path.get("method")
    if method not in {"workflow_rollback_dispatch", "host_recovery_snapshot"}:
        blockers.append(
            "rollback_path.method must be a durable path (workflow_rollback_dispatch or host_recovery_snapshot), "
            "not startup-only temporary backups"
        )
    if rollback_path.get("relies_on_startup_backup_only") is True:
        blockers.append(
            "Startup-only backup is deleted on startup success and is not a durable post-deploy rollback path"
        )
    if rollback_path.get("verified_without_execution") is not True:
        unknowns.append("Rollback path has not been verified without executing it")
    if rollback_path.get("preserves_across_repairs") is not True:
        blockers.append(
            "Rollback path must preserve the pre-incident known-good artifact across repair attempts"
        )

    data_compat = predeploy.get("data_compatibility")
    if not isinstance(data_compat, dict):
        blockers.append("Missing data_compatibility assessment")
        data_compat = {}

    compat_status = data_compat.get("status")
    if compat_status == "incompatible":
        reason = data_compat.get("reason") or "irreversible migration or schema incompatibility"
        blockers.append(f"Rollback is data-incompatible: {reason}")
    elif compat_status == "unknown" or compat_status is None:
        unknowns.append("Data compatibility for rollback is unknown; treat rollback as unsafe")
    elif compat_status != "compatible":
        blockers.append(f"Invalid data_compatibility.status: {compat_status}")

    if data_compat.get("has_new_migrations") is True and compat_status != "compatible":
        if "Data compatibility for rollback is unknown; treat rollback as unsafe" not in unknowns and not any(
            "data-incompatible" in item for item in blockers
        ):
            blockers.append("New database migrations require explicit rollback compatibility evidence")

    safe = not blockers and not unknowns
    status = "blocked" if blockers else ("unknown" if unknowns else "ready")
    rollback_dispatch = None
    if isinstance(kg_tag, str) and TAG_RE.fullmatch(kg_tag):
        rollback_dispatch = {
            "workflow": ".github/workflows/build-release.yml",
            "ref": "main",
            "inputs": {
                "ref": kg_tag,
                "operation": "rollback",
                "preserve_recovery": "true",
            },
            "command": (
                f"gh workflow run build-release.yml --repo github.com/{REPOSITORY} "
                f"--ref main -f ref={kg_tag} -f operation=rollback -f preserve_recovery=true"
            ),
        }

    return {
        "status": status,
        "safe_to_rollback": safe,
        "blockers": blockers,
        "unknowns": unknowns,
        "rollback_dispatch": rollback_dispatch,
    }


def evaluate_baseline(baseline: Any) -> dict[str, Any]:
    blockers: list[str] = []
    unknowns: list[str] = []

    if not isinstance(baseline, dict):
        return {
            "status": "unknown",
            "blockers": [],
            "unknowns": ["Missing pre-deploy Sentry baseline"],
        }

    org = baseline.get("organization")
    project = baseline.get("project")
    if org != SENTRY_ORG or project != SENTRY_PROJECT:
        blockers.append(
            f"Sentry baseline must target {SENTRY_ORG}/{SENTRY_PROJECT}, got {org}/{project}"
        )

    source, source_blockers = validate_sentry_source(
        baseline.get("source"), context="sentry_baseline"
    )
    blockers.extend(source_blockers)

    access = baseline.get("access_status")
    if access != "verified":
        unknowns.append(f"Sentry baseline read access is not verified (status={access!r})")

    captured_at = baseline.get("captured_at")
    try:
        parse_timestamp(captured_at)
    except MonitorError as error:
        blockers.append(f"sentry_baseline.captured_at invalid: {error}")

    for field in ("window_minutes", "error_events", "unresolved_issues"):
        value = baseline.get(field)
        if isinstance(value, bool) or not isinstance(value, int) or value < 0:
            unknowns.append(f"sentry_baseline.{field} is missing or invalid")

    traffic = baseline.get("traffic_events")
    if traffic is not None and (isinstance(traffic, bool) or not isinstance(traffic, int) or traffic < 0):
        blockers.append("sentry_baseline.traffic_events must be a non-negative integer or null")

    status = "blocked" if blockers else ("unknown" if unknowns else "ready")
    return {
        "status": status,
        "source": source,
        "blockers": blockers,
        "unknowns": unknowns,
    }


def cmd_init(args: argparse.Namespace) -> tuple[dict[str, Any], int]:
    now = parse_timestamp(args.now)
    spec = read_json(args.input)

    ticket = require_non_empty_str(spec, "ticket")
    repository = spec.get("repository", REPOSITORY)
    if repository != REPOSITORY:
        raise MonitorError(f"Unsupported repository: {repository} (expected {REPOSITORY})")

    candidate = spec.get("candidate")
    if not isinstance(candidate, dict):
        raise MonitorError("Missing candidate object")
    tag = validate_tag(require_non_empty_str(candidate, "tag", context="candidate"), "candidate.tag")
    commit = validate_sha(
        require_non_empty_str(candidate, "commit", context="candidate"), "candidate.commit"
    )
    expected_release = expected_release_for_tag(tag)
    provided_release = candidate.get("sentry_release", expected_release)
    if provided_release != expected_release:
        raise MonitorError(
            f"candidate.sentry_release ({provided_release}) must match {expected_release}"
        )

    rollback_eval = evaluate_rollback_readiness(spec)
    baseline_eval = evaluate_baseline(spec.get("sentry_baseline"))

    blockers = list(rollback_eval["blockers"]) + list(baseline_eval["blockers"])
    unknowns = list(rollback_eval["unknowns"]) + list(baseline_eval["unknowns"])
    predeploy_status = (
        "blocked" if blockers else ("unknown" if unknowns else "ready")
    )

    state: dict[str, Any] = {
        "schema_version": 1,
        "ticket": ticket,
        "repository": repository,
        "created_at": format_timestamp(now),
        "updated_at": format_timestamp(now),
        "status": "ready_for_launch" if predeploy_status == "ready" else f"predeploy_{predeploy_status}",
        "predeploy": {
            "status": predeploy_status,
            "blockers": blockers,
            "unknowns": unknowns,
            "known_good": spec.get("known_good"),
            "data_compatibility": spec.get("data_compatibility"),
            "rollback_path": spec.get("rollback_path"),
            "rollback_readiness": rollback_eval,
            "sentry_baseline": spec.get("sentry_baseline"),
            "baseline_evaluation": baseline_eval,
        },
        "affected_commands": spec.get("affected_commands", []),
        "max_automatic_repairs": MAX_AUTOMATIC_REPAIRS,
        "observation_window_minutes": OBSERVATION_WINDOW_MINUTES,
        "repairs_attempted": 0,
        "active_deployment_key": None,
        "deployments": {},
        "seen_event_ids": [],
        "alerts": [],
        "incident": None,
        "ownership": AUTOMATION_OWNERSHIP,
        "initial_candidate": {
            "tag": tag,
            "commit": commit,
            "sentry_release": expected_release,
        },
    }

    write_json_atomic(Path(args.state), state)

    result = {
        "action": "init",
        "predeploy_status": predeploy_status,
        "state_status": state["status"],
        "safe_to_rollback": rollback_eval["safe_to_rollback"],
        "blockers": blockers,
        "unknowns": unknowns,
        "rollback_dispatch": rollback_eval["rollback_dispatch"],
        "ownership": AUTOMATION_OWNERSHIP,
    }
    exit_code = {"ready": 0, "blocked": 1, "unknown": 2}[predeploy_status]
    return result, exit_code


def classify_workflow_event(event: dict[str, Any]) -> tuple[str, str]:
    workflow = event.get("workflow", ".github/workflows/build-release.yml")
    if workflow not in {".github/workflows/build-release.yml", "build-release.yml"}:
        return "ignored", f"Unrelated workflow: {workflow}"

    event_name = event.get("event_name")
    if event_name == "push":
        return "ignored", "Push to main runs build-release.yml as a cache warmer, not a deployment"
    if event_name != "workflow_dispatch":
        return "ignored", f"Non-dispatch event ({event_name}) does not deploy a release"

    requested_ref = str(event.get("requested_ref") or "")
    tag = requested_ref.removeprefix("refs/tags/")
    if not TAG_RE.fullmatch(tag):
        return "ignored", f"Requested ref '{requested_ref}' is not a vX.Y.Z release tag (cache/build run)"

    return "tracked", f"Release workflow_dispatch for {tag}"


def build_deployment_key(commit: str, run_id: int) -> str:
    return f"{commit}:{run_id}"


def record_alert(
    state: dict[str, Any],
    *,
    severity: str,
    code: str,
    summary: str,
    timestamp: datetime,
    deployment_key: str | None = None,
) -> dict[str, Any]:
    alert = {
        "severity": severity,
        "code": code,
        "summary": summary,
        "deployment_key": deployment_key,
        "created_at": format_timestamp(timestamp),
        "owner_action": "notify_owner_immediately" if severity == "critical" else "report_in_summary",
    }
    state["alerts"].append(alert)
    return alert


def cmd_ingest_event(args: argparse.Namespace) -> tuple[dict[str, Any], int]:
    now = parse_timestamp(args.now)
    state_path = Path(args.state)
    state = load_state(state_path)
    event = read_json(args.input)

    event_id = require_non_empty_str(event, "event_id")
    if event_id in state["seen_event_ids"]:
        return {
            "action": "ingest-event",
            "disposition": "duplicate",
            "event_id": event_id,
            "active_deployment_key": state["active_deployment_key"],
            "state_status": state["status"],
        }, 0

    state["seen_event_ids"].append(event_id)
    state["updated_at"] = format_timestamp(now)

    disposition, reason = classify_workflow_event(event)
    if disposition == "ignored":
        write_json_atomic(state_path, state)
        return {
            "action": "ingest-event",
            "disposition": "ignored",
            "reason": reason,
            "event_id": event_id,
            "active_deployment_key": state["active_deployment_key"],
            "state_status": state["status"],
        }, 0

    run_id = require_non_negative_int(event, "run_id")
    commit = validate_sha(require_non_empty_str(event, "commit"), "event.commit")
    requested_ref = require_non_empty_str(event, "requested_ref")
    tag = validate_tag(requested_ref.removeprefix("refs/tags/"), "requested_ref")
    operation = event.get("operation", "deploy")
    if operation not in {"deploy", "rollback"}:
        raise MonitorError(f"Unsupported operation in event: {operation}")

    workflow_status = require_non_empty_str(event, "workflow_status")
    conclusion = event.get("conclusion")
    deploy_job_conclusion = event.get("deploy_job_conclusion")
    started_at = parse_timestamp(event.get("started_at"), default_now=now)
    completed_at_raw = event.get("completed_at")
    completed_at = parse_timestamp(completed_at_raw) if completed_at_raw else None

    deployment_key = build_deployment_key(commit, run_id)
    existing = state["deployments"].get(deployment_key)

    is_repair = bool(event.get("is_repair", False))
    repair_number = event.get("repair_number")
    if is_repair:
        if operation != "deploy":
            raise MonitorError("Repair deployment must use operation='deploy'")
        if existing is None:
            next_repair = state["repairs_attempted"] + 1
            if repair_number is not None and repair_number != next_repair:
                raise MonitorError(
                    f"Expected repair_number {next_repair}, got {repair_number}"
                )
            if next_repair > state["max_automatic_repairs"]:
                alert = record_alert(
                    state,
                    severity="critical",
                    code="repair_budget_exceeded",
                    summary=(
                        f"Refused repair #{next_repair}: automatic repair cap "
                        f"({state['max_automatic_repairs']}) already exhausted"
                    ),
                    timestamp=now,
                    deployment_key=deployment_key,
                )
                write_json_atomic(state_path, state)
                return {
                    "action": "ingest-event",
                    "disposition": "rejected",
                    "reason": alert["summary"],
                    "alert": alert,
                    "state_status": state["status"],
                }, 1
            if event.get("preserve_recovery") is not True:
                raise MonitorError(
                    "Repair deployment must set preserve_recovery=true to protect the pre-incident recovery snapshot"
                )
            state["repairs_attempted"] = next_repair
            repair_number = next_repair

    if existing is None:
        deployment: dict[str, Any] = {
            "deployment_key": deployment_key,
            "run_id": run_id,
            "commit": commit,
            "tag": tag,
            "sentry_release": expected_release_for_tag(tag),
            "operation": operation,
            "is_repair": is_repair,
            "repair_number": repair_number if is_repair else 0,
            "preserve_recovery": bool(event.get("preserve_recovery", operation == "rollback")),
            "workflow_status": workflow_status,
            "conclusion": conclusion,
            "deploy_job_conclusion": deploy_job_conclusion,
            "sentry_release_step": event.get("sentry_release_step", "unknown"),
            "sentry_symbols_step": event.get("sentry_symbols_step", "unknown"),
            "recovery_snapshot_retained": event.get("recovery_snapshot_retained"),
            "started_at": format_timestamp(started_at),
            "completed_at": format_timestamp(completed_at) if completed_at else None,
            "observation_started_at": None,
            "observation_deadline_at": None,
            "running_revision_verification": None,
            "smoke_evidence": None,
            "observations": [],
            "seen_observation_ids": [],
            "events": [event_id],
            "status": "deploying",
        }
        state["deployments"][deployment_key] = deployment
    else:
        deployment = existing
        # Deduplicate repeated delivery of the same workflow state for one deployment.
        if (
            deployment["workflow_status"] == workflow_status
            and deployment["conclusion"] == conclusion
            and deployment["deploy_job_conclusion"] == deploy_job_conclusion
        ):
            deployment["events"].append(event_id)
            write_json_atomic(state_path, state)
            return {
                "action": "ingest-event",
                "disposition": "duplicate_state",
                "deployment_key": deployment_key,
                "event_id": event_id,
                "state_status": state["status"],
            }, 0
        deployment["events"].append(event_id)
        deployment["workflow_status"] = workflow_status
        deployment["conclusion"] = conclusion
        deployment["deploy_job_conclusion"] = deploy_job_conclusion
        if completed_at:
            deployment["completed_at"] = format_timestamp(completed_at)
        if "sentry_release_step" in event:
            deployment["sentry_release_step"] = event["sentry_release_step"]
        if "sentry_symbols_step" in event:
            deployment["sentry_symbols_step"] = event["sentry_symbols_step"]
        if "recovery_snapshot_retained" in event:
            deployment["recovery_snapshot_retained"] = event["recovery_snapshot_retained"]

    previous_active = state["active_deployment_key"]
    if previous_active and previous_active != deployment_key:
        prev = state["deployments"].get(previous_active)
        if prev and prev["status"] in {"deploying", "observing", "regression_detected"}:
            prev["status"] = "superseded"
    state["active_deployment_key"] = deployment_key

    alerts_emitted: list[dict[str, Any]] = []
    next_steps: list[str] = []

    if workflow_status == "completed":
        deploy_succeeded = conclusion == "success" and deploy_job_conclusion in {None, "success"}
        if deploy_succeeded:
            obs_start = completed_at or now
            obs_deadline = obs_start + timedelta(minutes=state["observation_window_minutes"])
            deployment["observation_started_at"] = format_timestamp(obs_start)
            deployment["observation_deadline_at"] = format_timestamp(obs_deadline)
            if operation == "rollback":
                deployment["status"] = "rollback_deployed"
                state["status"] = "verifying_rollback"
                next_steps.append(
                    "Verify restored running revision, smoke-test affected commands, and record rollback verification"
                )
            else:
                deployment["status"] = "observing"
                state["status"] = "observing"
                next_steps.append(
                    f"Verify running revision {tag} and affected command smoke tests, then observe Sentry release "
                    f"{deployment['sentry_release']} until {deployment['observation_deadline_at']}"
                )
            if deployment["sentry_release_step"] == "failure":
                alerts_emitted.append(
                    record_alert(
                        state,
                        severity="warning",
                        code="sentry_release_step_failed",
                        summary=(
                            f"Sentry release creation step failed for {deployment['sentry_release']} "
                            "(continue-on-error); release-scoped telemetry may be incomplete"
                        ),
                        timestamp=now,
                        deployment_key=deployment_key,
                    )
                )
        else:
            deployment["status"] = "deploy_failed"
            if operation == "rollback":
                state["status"] = "escalated"
                alerts_emitted.append(
                    record_alert(
                        state,
                        severity="critical",
                        code="rollback_deploy_failed",
                        summary=(
                            f"Rollback workflow run {run_id} for {tag} failed "
                            f"(conclusion={conclusion}, deploy={deploy_job_conclusion}); escalate to owner"
                        ),
                        timestamp=now,
                        deployment_key=deployment_key,
                    )
                )
                next_steps.append("Escalate immediately to owner for manual recovery decision")
            else:
                state["status"] = "deploy_failed"
                alerts_emitted.append(
                    record_alert(
                        state,
                        severity="critical",
                        code="release_deploy_failed",
                        summary=(
                            f"Release workflow run {run_id} for {tag} failed "
                            f"(conclusion={conclusion}, deploy={deploy_job_conclusion})"
                        ),
                        timestamp=now,
                        deployment_key=deployment_key,
                    )
                )
                next_steps.append(
                    "Inspect ANNIE-161 startup rollback result; evaluate bounded repair or escalate if host state is degraded"
                )
    else:
        deployment["status"] = "deploying"
        state["status"] = "deploying"
        next_steps.append(f"Wait for workflow run {run_id} to complete")

    write_json_atomic(state_path, state)
    return {
        "action": "ingest-event",
        "disposition": "tracked",
        "deployment_key": deployment_key,
        "deployment_status": deployment["status"],
        "state_status": state["status"],
        "restarted_observation": previous_active not in {None, deployment_key},
        "observation_deadline_at": deployment["observation_deadline_at"],
        "repairs_attempted": state["repairs_attempted"],
        "alerts": alerts_emitted,
        "next_steps": next_steps,
    }, 0


def get_active_deployment(state: dict[str, Any], deployment_key: str | None = None) -> dict[str, Any]:
    key = deployment_key or state.get("active_deployment_key")
    if not key or key not in state["deployments"]:
        raise MonitorError("No active tracked deployment in monitor state")
    return state["deployments"][key]


def cmd_record_verification(args: argparse.Namespace) -> tuple[dict[str, Any], int]:
    now = parse_timestamp(args.now)
    state_path = Path(args.state)
    state = load_state(state_path)
    deployment = get_active_deployment(state, args.deployment)
    payload = read_json(args.input)

    reasons: list[str] = []
    unknowns: list[str] = []

    running_rev = payload.get("running_revision")
    if not isinstance(running_rev, dict):
        unknowns.append("Missing running_revision verification evidence")
        rev_status = "unknown"
    else:
        observed_tag = running_rev.get("observed_tag")
        observed_version = running_rev.get("observed_version")
        startup_ready = running_rev.get("startup_ready")
        invocation_id = running_rev.get("invocation_id")
        expected_version = deployment["tag"].removeprefix("v")

        tag_present = isinstance(observed_tag, str) and bool(observed_tag.strip())
        version_present = isinstance(observed_version, str) and bool(observed_version.strip())
        if not tag_present and not version_present:
            unknowns.append("Running revision tag and version are both missing")
        else:
            if tag_present and observed_tag != deployment["tag"]:
                reasons.append(
                    f"Running revision tag mismatch: expected {deployment['tag']}, observed {observed_tag!r}"
                )
            if version_present and observed_version != expected_version:
                reasons.append(
                    f"Running revision version mismatch: expected {expected_version}, observed {observed_version!r}"
                )
        if startup_ready is False:
            reasons.append("Bot startup readiness (systemd active + migrations + Discord Ready) failed")
        elif startup_ready is not True:
            unknowns.append("Bot startup readiness confirmation is missing")
        if not isinstance(invocation_id, str) or not invocation_id.strip():
            unknowns.append("Missing systemd InvocationID for running bot process")
        rev_status = "failed" if reasons else ("unknown" if unknowns else "verified")

    smoke = payload.get("smoke_tests")
    smoke_reasons: list[str] = []
    smoke_unknowns: list[str] = []
    if not isinstance(smoke, dict):
        smoke_unknowns.append("Missing affected command smoke-test evidence")
        smoke_status = "unverified"
    else:
        auth_healthz_only = bool(smoke.get("auth_healthz_only", False))
        commands = smoke.get("commands")
        if auth_healthz_only:
            smoke_unknowns.append(
                "Auth /healthz alone is not bot readiness; affected Discord command smoke evidence is required"
            )
        if not isinstance(commands, list) or not commands:
            smoke_unknowns.append("No affected command smoke-test results were recorded")
        else:
            executed_names: set[str] = set()
            for entry in commands:
                if not isinstance(entry, dict):
                    smoke_unknowns.append("Malformed smoke-test command entry")
                    continue
                name = entry.get("name")
                status = entry.get("status")
                if not isinstance(name, str) or not name.strip():
                    smoke_unknowns.append("Smoke-test entry missing command name")
                    continue
                executed_names.add(name)
                if status == "failed":
                    detail = entry.get("detail") or "command failed"
                    smoke_reasons.append(f"Smoke test failed for {name}: {detail}")
                elif status != "passed":
                    smoke_unknowns.append(f"Smoke test for {name} is not verified (status={status!r})")

            expected_commands = set(state.get("affected_commands") or [])
            missing_commands = sorted(expected_commands - executed_names)
            if missing_commands:
                smoke_unknowns.append(
                    f"Missing smoke-test evidence for affected commands: {', '.join(missing_commands)}"
                )

        smoke_status = (
            "failed"
            if smoke_reasons
            else ("unverified" if smoke_unknowns else "passed")
        )

    deployment["running_revision_verification"] = {
        "status": rev_status,
        "recorded_at": format_timestamp(now),
        "evidence": running_rev,
        "reasons": reasons,
        "unknowns": unknowns,
    }
    deployment["smoke_evidence"] = {
        "status": smoke_status,
        "recorded_at": format_timestamp(now),
        "evidence": smoke,
        "reasons": smoke_reasons,
        "unknowns": smoke_unknowns,
    }

    alerts_emitted: list[dict[str, Any]] = []
    if rev_status == "failed" or smoke_status == "failed":
        all_failures = reasons + smoke_reasons
        alerts_emitted.append(
            record_alert(
                state,
                severity="critical",
                code="verification_failed",
                summary="; ".join(all_failures),
                timestamp=now,
                deployment_key=deployment["deployment_key"],
            )
        )
        if deployment["operation"] == "rollback":
            deployment["status"] = "rollback_verification_failed"
            state["status"] = "escalated"
        else:
            deployment["status"] = "regression_detected"
            state["status"] = "regression_detected"
    elif deployment["operation"] == "rollback" and rev_status == "verified" and smoke_status == "passed":
        deployment["status"] = "rollback_verified"
        state["status"] = "rolled_back"
    elif deployment["operation"] == "rollback":
        deployment["status"] = "rollback_unverified"
        state["status"] = "verifying_rollback"

    state["updated_at"] = format_timestamp(now)
    write_json_atomic(state_path, state)

    overall = (
        "failed"
        if (rev_status == "failed" or smoke_status == "failed")
        else ("unverified" if (rev_status != "verified" or smoke_status != "passed") else "verified")
    )
    exit_code = {"verified": 0, "failed": 1, "unverified": 2}[overall]
    return {
        "action": "record-verification",
        "deployment_key": deployment["deployment_key"],
        "overall_status": overall,
        "running_revision_status": rev_status,
        "smoke_status": smoke_status,
        "reasons": reasons + smoke_reasons,
        "unknowns": unknowns + smoke_unknowns,
        "alerts": alerts_emitted,
        "state_status": state["status"],
    }, exit_code


def compute_recovery_decision(
    state: dict[str, Any],
    deployment: dict[str, Any],
    *,
    bot_down: bool,
    attributable: bool | None,
    attribution_reason: str,
) -> dict[str, Any]:
    rollback = state["predeploy"]["rollback_readiness"]
    safe_rollback = bool(rollback.get("safe_to_rollback"))
    repairs_attempted = int(state["repairs_attempted"])
    max_repairs = int(state["max_automatic_repairs"])

    if attributable is False:
        return {
            "decision": "escalate_non_attributable",
            "reason": (
                "Regression is not attributable to this deployment; factory authorization forbids "
                f"automatic repair of unrelated pre-existing incidents ({attribution_reason})"
            ),
            "repairs_attempted": repairs_attempted,
            "repairs_remaining": max(0, max_repairs - repairs_attempted),
            "safe_to_rollback": safe_rollback,
            "rollback_dispatch": None,
            "incident_required": False,
        }

    if attributable is None:
        return {
            "decision": "investigate_attribution",
            "reason": (
                "Attribution is uncertain; verify whether the failure is caused by this deployment "
                "before attempting automatic repair or rollback"
            ),
            "repairs_attempted": repairs_attempted,
            "repairs_remaining": max(0, max_repairs - repairs_attempted),
            "safe_to_rollback": safe_rollback,
            "rollback_dispatch": None,
            "incident_required": True,
        }

    if bot_down or repairs_attempted >= max_repairs:
        trigger = (
            "bot is down"
            if bot_down
            else f"automatic repair limit ({max_repairs}) exhausted"
        )
        if safe_rollback:
            return {
                "decision": "rollback",
                "reason": (
                    f"Triggering authorized data-compatible rollback ({trigger}) to "
                    f"{state['predeploy']['known_good']['tag']}"
                ),
                "repairs_attempted": repairs_attempted,
                "repairs_remaining": 0 if repairs_attempted >= max_repairs else max_repairs - repairs_attempted,
                "safe_to_rollback": True,
                "rollback_dispatch": rollback.get("rollback_dispatch"),
                "incident_required": True,
            }
        return {
            "decision": "escalate_unsafe_rollback",
            "reason": (
                f"Cannot roll back automatically ({trigger}): "
                + "; ".join(rollback.get("blockers", []) + rollback.get("unknowns", []))
            ),
            "repairs_attempted": repairs_attempted,
            "repairs_remaining": max(0, max_repairs - repairs_attempted),
            "safe_to_rollback": False,
            "rollback_dispatch": None,
            "incident_required": True,
        }

    next_repair = repairs_attempted + 1
    return {
        "decision": "repair",
        "repair_number": next_repair,
        "reason": (
            f"Attributable regression detected; authorized for gated repair #{next_repair} "
            f"of {max_repairs} (deploy with preserve_recovery=true and restart 30-minute observation)"
        ),
        "repairs_attempted": repairs_attempted,
        "repairs_remaining": max_repairs - repairs_attempted,
        "safe_to_rollback": safe_rollback,
        "rollback_dispatch": rollback.get("rollback_dispatch") if safe_rollback else None,
        "incident_required": True,
    }


def evaluate_observation(
    state: dict[str, Any],
    deployment: dict[str, Any],
    sample: dict[str, Any],
    observed_at: datetime,
) -> dict[str, Any]:
    baseline = state["predeploy"]["sentry_baseline"] or {}
    baseline_errors = baseline.get("error_events", 0)
    baseline_issues = baseline.get("unresolved_issues", 0)

    issues: list[str] = []
    missing: list[str] = []
    serious = False
    bot_down = bool(sample.get("bot_down", False))

    source, source_blockers = validate_sentry_source(sample.get("source"), context="observation")
    if source_blockers:
        missing.extend(source_blockers)

    telemetry_status = sample.get("telemetry_status")
    if telemetry_status != "available":
        missing.append(f"Sentry telemetry unavailable (status={telemetry_status!r})")

    observed_release = sample.get("sentry_release")
    if observed_release != deployment["sentry_release"]:
        missing.append(
            f"Observation release ({observed_release!r}) does not match deployed release "
            f"{deployment['sentry_release']}"
        )

    if deployment.get("sentry_release_step") == "failure":
        missing.append(
            "Build workflow Sentry release step failed; release-scoped Sentry comparison is unverified"
        )

    error_events = sample.get("error_events")
    new_issues = sample.get("new_issues")
    traffic_events = sample.get("traffic_events")
    critical_errors = sample.get("critical_errors", 0)

    if telemetry_status == "available":
        if isinstance(error_events, bool) or not isinstance(error_events, int) or error_events < 0:
            missing.append("Missing release error_events count")
        if isinstance(new_issues, bool) or not isinstance(new_issues, int) or new_issues < 0:
            missing.append("Missing release new_issues count")
        if isinstance(traffic_events, bool) or not isinstance(traffic_events, int) or traffic_events < 0:
            missing.append("Missing release traffic_events count")
        elif traffic_events == 0:
            missing.append(
                "Zero observed traffic events for deployed release; silence is unverified, not healthy"
            )

    if bot_down:
        serious = True
        issues.append("Bot service is down or unresponsive")

    if isinstance(critical_errors, int) and not isinstance(critical_errors, bool) and critical_errors > 0:
        serious = True
        issues.append(f"{critical_errors} critical/fatal Sentry error(s) in {deployment['sentry_release']}")

    if isinstance(new_issues, int) and not isinstance(new_issues, bool) and new_issues > 0:
        if new_issues > baseline_issues or baseline_issues == 0:
            serious = True
            issues.append(
                f"{new_issues} new Sentry issue(s) in {deployment['sentry_release']} "
                f"(baseline unresolved={baseline_issues})"
            )

    if isinstance(error_events, int) and not isinstance(error_events, bool):
        error_threshold = max(3, baseline_errors * 2) if baseline_errors > 0 else 1
        if error_events >= error_threshold:
            serious = True
            issues.append(
                f"Release error volume ({error_events}) exceeded baseline threshold "
                f"({error_threshold}; baseline={baseline_errors})"
            )

    if sample.get("service_active") is False:
        serious = True
        bot_down = True
        issues.append("Systemd service is no longer active")

    if sample.get("restarted_unexpectedly") is True:
        serious = True
        issues.append("Bot process restarted unexpectedly during observation window")

    rev_check = deployment.get("running_revision_verification")
    smoke_check = deployment.get("smoke_evidence")
    if not rev_check or rev_check.get("status") != "verified":
        if rev_check and rev_check.get("status") == "failed":
            serious = True
            issues.extend(rev_check.get("reasons", ["Running revision verification failed"]))
        else:
            missing.append("Running revision has not been verified")
    if not smoke_check or smoke_check.get("status") != "passed":
        if smoke_check and smoke_check.get("status") == "failed":
            serious = True
            issues.extend(smoke_check.get("reasons", ["Affected command smoke test failed"]))
        else:
            missing.append("Affected command smoke tests are unverified")

    obs_start_raw = deployment.get("observation_started_at")
    if not obs_start_raw:
        raise MonitorError(
            f"Deployment {deployment['deployment_key']} has not completed startup and opened an observation window"
        )
    obs_start = parse_timestamp(obs_start_raw)
    if observed_at < obs_start:
        raise MonitorError(
            f"Observation timestamp ({format_timestamp(observed_at)}) precedes deployment observation start "
            f"({obs_start_raw})"
        )
    deadline_raw = deployment.get("observation_deadline_at")
    deadline = parse_timestamp(deadline_raw) if deadline_raw else obs_start + timedelta(
        minutes=state["observation_window_minutes"]
    )
    window_complete = observed_at >= deadline

    attributable = sample.get("attributable")
    if attributable is not None and not isinstance(attributable, bool):
        raise MonitorError("observation.attributable must be boolean or null")
    attribution_reason = str(sample.get("attribution_reason") or "no attribution detail provided")

    recovery = None
    if serious:
        verdict = "regression"
        recovery = compute_recovery_decision(
            state,
            deployment,
            bot_down=bot_down,
            attributable=attributable,
            attribution_reason=attribution_reason,
        )
    elif missing:
        verdict = "unverified" if window_complete else "observing_unverified"
    elif window_complete:
        verdict = "healthy"
    else:
        verdict = "observing_healthy"

    return {
        "verdict": verdict,
        "window_complete": window_complete,
        "observed_at": format_timestamp(observed_at),
        "observation_deadline_at": format_timestamp(deadline),
        "remaining_seconds": max(0, int((deadline - observed_at).total_seconds())),
        "source": source,
        "serious_regression": serious,
        "bot_down": bot_down,
        "issues": issues,
        "missing_evidence": missing,
        "recovery": recovery,
    }


def cmd_observe(args: argparse.Namespace) -> tuple[dict[str, Any], int]:
    now = parse_timestamp(args.now)
    state_path = Path(args.state)
    state = load_state(state_path)
    deployment = get_active_deployment(state, args.deployment)
    sample = read_json(args.input)

    obs_id = require_non_empty_str(sample, "observation_id")
    if obs_id in deployment["seen_observation_ids"]:
        return {
            "action": "observe",
            "disposition": "duplicate",
            "observation_id": obs_id,
            "deployment_key": deployment["deployment_key"],
            "state_status": state["status"],
        }, 0

    observed_at = parse_timestamp(sample.get("observed_at"), default_now=now)
    evaluation = evaluate_observation(state, deployment, sample, observed_at)

    deployment["seen_observation_ids"].append(obs_id)
    deployment["observations"].append(
        {
            "observation_id": obs_id,
            "sample": sample,
            "evaluation": evaluation,
        }
    )

    alerts_emitted: list[dict[str, Any]] = []
    verdict = evaluation["verdict"]
    if verdict == "regression":
        deployment["status"] = "regression_detected"
        recovery = evaluation["recovery"] or {}
        decision = recovery.get("decision")
        if decision == "rollback":
            state["status"] = "rollback_required"
        elif decision in {"escalate_unsafe_rollback", "escalate_non_attributable"}:
            state["status"] = "escalated"
        elif decision == "repair":
            state["status"] = "repair_required"
        else:
            state["status"] = "regression_detected"

        alerts_emitted.append(
            record_alert(
                state,
                severity="critical",
                code=f"regression_{decision or 'detected'}",
                summary="; ".join(evaluation["issues"]) + f" -> {recovery.get('reason', '')}",
                timestamp=observed_at,
                deployment_key=deployment["deployment_key"],
            )
        )
    elif verdict == "healthy":
        if deployment["operation"] == "rollback":
            deployment["status"] = "rollback_verified"
            state["status"] = "rolled_back"
        else:
            deployment["status"] = "healthy"
            state["status"] = "healthy"
    elif verdict == "unverified":
        if deployment["operation"] == "rollback":
            deployment["status"] = "rollback_unverified"
            state["status"] = "unverified"
        else:
            deployment["status"] = "unverified"
            state["status"] = "unverified"
        alerts_emitted.append(
            record_alert(
                state,
                severity="warning",
                code="observation_unverified",
                summary="30-minute observation ended without complete evidence: "
                + "; ".join(evaluation["missing_evidence"]),
                timestamp=observed_at,
                deployment_key=deployment["deployment_key"],
            )
        )
    else:
        if deployment["operation"] == "rollback":
            deployment["status"] = "rollback_deployed"
            state["status"] = "verifying_rollback"
        else:
            deployment["status"] = "observing"
            state["status"] = "observing"

    state["updated_at"] = format_timestamp(observed_at)
    write_json_atomic(state_path, state)

    exit_code = {
        "healthy": 0,
        "observing_healthy": 0,
        "observing_unverified": 2,
        "unverified": 2,
        "regression": 1,
    }[verdict]
    return {
        "action": "observe",
        "disposition": "recorded",
        "observation_id": obs_id,
        "deployment_key": deployment["deployment_key"],
        "state_status": state["status"],
        "evaluation": evaluation,
        "alerts": alerts_emitted,
    }, exit_code


def cmd_record_incident(args: argparse.Namespace) -> tuple[dict[str, Any], int]:
    now = parse_timestamp(args.now)
    state_path = Path(args.state)
    state = load_state(state_path)
    details = read_json(args.input)

    impact = require_non_empty_str(details, "impact")
    root_cause = require_non_empty_str(details, "root_cause_or_uncertainty")
    why_checks_missed = require_non_empty_str(details, "why_checks_missed")
    recovery_verification = require_non_empty_str(details, "recovery_verification")
    prevention_title = require_non_empty_str(details, "prevention_title")
    prevention_summary = require_non_empty_str(details, "prevention_summary")
    existing_followup_id = details.get("existing_prevention_issue_id")

    timeline = details.get("timeline")
    if not isinstance(timeline, list) or not timeline:
        timeline = [
            f"{state['created_at']}: Pre-deploy check recorded ({state['predeploy']['status']})"
        ]
        for key, dep in state["deployments"].items():
            timeline.append(
                f"{dep['started_at']}: {dep['operation']} {dep['tag']} (run {dep['run_id']}, key {key}) -> {dep['status']}"
            )
        for alert in state["alerts"]:
            timeline.append(f"{alert['created_at']}: [{alert['severity']}] {alert['code']}: {alert['summary']}")

    evidence = details.get("evidence")
    if not isinstance(evidence, list) or not evidence:
        evidence = [
            f"Ticket: {state['ticket']}",
            f"Initial candidate: {state['initial_candidate']['tag']} ({state['initial_candidate']['commit']})",
            f"Known-good baseline: {state['predeploy']['known_good']['tag']} ({state['predeploy']['known_good']['commit']})",
            f"Automatic repairs attempted: {state['repairs_attempted']}/{state['max_automatic_repairs']}",
            f"Final monitor status: {state['status']}",
        ]

    markdown_lines = [
        f"# Launch Incident Postmortem: {state['ticket']} ({state['initial_candidate']['tag']})",
        "",
        f"- Recorded at: {format_timestamp(now)}",
        f"- Repository: `{state['repository']}`",
        f"- Final status: `{state['status']}`",
        f"- Repairs attempted: {state['repairs_attempted']}/{state['max_automatic_repairs']}",
        "",
        "## Impact",
        impact,
        "",
        "## Timeline",
        *[f"- {item}" for item in timeline],
        "",
        "## Evidence",
        *[f"- {item}" for item in evidence],
        "",
        "## Root Cause or Uncertainty",
        root_cause,
        "",
        "## Recovery Verification",
        recovery_verification,
        "",
        "## Why Checks Missed It",
        why_checks_missed,
    ]
    postmortem_markdown = "\n".join(markdown_lines) + "\n"

    prevention_followup = {
        "action": "reuse_existing" if existing_followup_id else "create_one_unassigned_backlog_issue",
        "existing_issue_id": existing_followup_id,
        "linear_issue_payload": {
            "team": "Annie Mei",
            "status": "Backlog",
            "assignee": None,
            "delegate": None,
            "assigned_to_factory": False,
            "related_issue": state["ticket"],
            "title": prevention_title,
            "description": (
                f"{prevention_summary}\n\n"
                f"Linked launch ticket: {state['ticket']}\n"
                f"Why existing checks missed it: {why_checks_missed}"
            ),
        },
        "max_followups_created": 1,
    }

    incident_record = {
        "recorded_at": format_timestamp(now),
        "impact": impact,
        "timeline": timeline,
        "evidence": evidence,
        "root_cause_or_uncertainty": root_cause,
        "recovery_verification": recovery_verification,
        "why_checks_missed": why_checks_missed,
        "postmortem_markdown": postmortem_markdown,
        "prevention_followup": prevention_followup,
    }
    state["incident"] = incident_record
    state["updated_at"] = format_timestamp(now)
    write_json_atomic(state_path, state)

    if args.postmortem_out:
        out_path = Path(args.postmortem_out)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(postmortem_markdown, encoding="utf-8")

    return {
        "action": "record-incident",
        "ticket": state["ticket"],
        "state_status": state["status"],
        "prevention_followup": prevention_followup,
        "postmortem_markdown": postmortem_markdown,
    }, 0


def cmd_status(args: argparse.Namespace) -> tuple[dict[str, Any], int]:
    state = load_state(Path(args.state))
    active_key = state.get("active_deployment_key")
    active = state["deployments"].get(active_key) if active_key else None
    summary = {
        "action": "status",
        "ticket": state["ticket"],
        "repository": state["repository"],
        "state_status": state["status"],
        "predeploy_status": state["predeploy"]["status"],
        "safe_to_rollback": state["predeploy"]["rollback_readiness"]["safe_to_rollback"],
        "repairs_attempted": state["repairs_attempted"],
        "max_automatic_repairs": state["max_automatic_repairs"],
        "tracked_deployments": len(state["deployments"]),
        "active_deployment_key": active_key,
        "active_deployment_status": active["status"] if active else None,
        "alert_count": len(state["alerts"]),
        "has_incident": state["incident"] is not None,
        "ownership": state["ownership"],
    }
    return summary, 0


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    subparsers = parser.add_subparsers(dest="command", required=True)

    for name, handler, extra in (
        ("init", cmd_init, [("input", True, "Pre-deploy JSON evidence path (or - for stdin)")]),
        ("ingest-event", cmd_ingest_event, [("input", True, "GitHub workflow event JSON path (or - for stdin)")]),
        (
            "record-verification",
            cmd_record_verification,
            [
                ("input", True, "Running revision + smoke-test JSON path (or - for stdin)"),
                ("deployment", False, "Optional deployment_key (defaults to active deployment)"),
            ],
        ),
        (
            "observe",
            cmd_observe,
            [
                ("input", True, "Sentry/service observation JSON path (or - for stdin)"),
                ("deployment", False, "Optional deployment_key (defaults to active deployment)"),
            ],
        ),
        (
            "record-incident",
            cmd_record_incident,
            [
                ("input", True, "Incident details JSON path (or - for stdin)"),
                ("postmortem-out", False, "Optional path to write the rendered Markdown postmortem"),
            ],
        ),
        ("status", cmd_status, []),
    ):
        sub = subparsers.add_parser(name)
        sub.add_argument("--state", required=True, help="Path to local launch monitor JSON state")
        sub.add_argument(
            "--now",
            default=None,
            help="Optional ISO-8601 UTC timestamp for deterministic/simulated clock evaluation",
        )
        for arg_name, required, help_text in extra:
            sub.add_argument(f"--{arg_name}", required=required, help=help_text)
        sub.set_defaults(handler=handler)

    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    try:
        output, exit_code = args.handler(args)
    except (MonitorError, OSError) as error:
        print(json.dumps({"error": str(error)}, indent=2))
        return 1
    print(json.dumps(output, indent=2))
    return exit_code


if __name__ == "__main__":
    raise SystemExit(main())
