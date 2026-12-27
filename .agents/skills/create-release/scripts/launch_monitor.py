#!/usr/bin/env python3
"""Compact post-startup launch monitor and bounded recovery planner for Annie Mei.

Owns local per-launch JSON state without a permanent service or stored
credentials. Live external reads/mutations (Amp's Sentry connection, GitHub
runs/releases, Discord smoke checks, owner alerts, repair PRs/tags, rollback
dispatches, and Linear follow-ups) remain owned by the supervising Amp thread.
"""

from __future__ import annotations

import argparse
import json
import math
import re
import sys
import tempfile
from datetime import UTC, datetime, timedelta
from pathlib import Path
from typing import Any

REPOSITORY = "annie-mei/annie-mei"
SENTRY_ORG = "annie-mei"
SENTRY_PROJECT = "annie-mei"
OBSERVATION_MINUTES = 30
REPLY_GRACE = timedelta(minutes=1)
MAX_REPAIRS = 2
TAG_RE = re.compile(r"^v\d+\.\d+\.\d+$")
SHA_RE = re.compile(r"^[0-9a-f]{40}$")
SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
INVOCATION_RE = re.compile(r"^[0-9a-f]{32}$")
PROBED_COMMANDS = {"anime", "manga", "character"}
DELIVERY_FAILURES = {"rejected", "timeout", "transport_error", "unexpected"}
UPLOAD_TOKENS = {"SENTRY_AUTH_TOKEN", "sentry_upload_token", "release_upload_token"}

OWNERSHIP = {
    "script": [
        "Pre-deploy validation (pinned GitHub Release SHA256 digests, data compatibility, timestamped Sentry baseline)",
        "Single-deployment tracking per commit:run_id (pinned identity, ignoring cache builds, deduplicating events)",
        "Running-revision and affected command smoke checks (rejecting auth /healthz alone)",
        "Full-window 30m rate-normalized error and traffic comparison against baseline (fail-closed on gaps or silence)",
        "Bounded recovery (attributable only, max 2 registered repairs with fresh compatibility, safe rollback or escalation)",
        "Postmortem Markdown and single unassigned backlog Linear prevention payload generation",
    ],
    "supervising_amp_thread": [
        "Reading live Sentry baseline and release telemetry via Amp's Sentry connection (never SENTRY_AUTH_TOKEN)",
        "Reading GitHub workflow runs/logs, release asset SHA256 digests, and running bot revision",
        "Running or collecting affected Discord command smoke-test evidence",
        "Alerting the owner immediately on serious regressions, failed rollbacks, or unsafe rollbacks",
        "Landing gated repairs, tagging/dispatching builds, dispatching pinned rollbacks, and filing one unassigned Linear follow-up",
    ],
}


class MonitorError(ValueError):
    pass


def parse_ts(raw: Any, field: str = "timestamp") -> datetime:
    if not isinstance(raw, str) or not raw.strip():
        raise MonitorError(f"{field} must be an explicit ISO-8601 timestamp with timezone")
    s = raw.strip()
    if s.endswith("Z"):
        s = s[:-1] + "+00:00"
    try:
        dt = datetime.fromisoformat(s)
    except ValueError as err:
        raise MonitorError(f"Invalid {field}: {raw}") from err
    if dt.tzinfo is None:
        raise MonitorError(f"{field} must include timezone offset or Z: {raw}")
    return dt.astimezone(UTC)


def fmt_ts(dt: datetime) -> str:
    return dt.astimezone(UTC).isoformat().replace("+00:00", "Z")


def read_json(path: str | Path) -> dict[str, Any]:
    raw = sys.stdin.read() if str(path) == "-" else Path(path).read_text(encoding="utf-8")

    def unique_keys(items: list[tuple[str, Any]]) -> dict[str, Any]:
        data = dict(items)
        if len(data) != len(items):
            raise MonitorError("Duplicate JSON evidence key")
        return data

    try:
        data = json.loads(raw, object_pairs_hook=unique_keys)
    except ValueError as err:
        raise MonitorError(f"Invalid JSON ({path}): {err}") from err
    if not isinstance(data, dict):
        raise MonitorError(f"JSON input ({path}) must be an object")
    return data


def save_state(path: Path, state: dict[str, Any]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile("w", encoding="utf-8", dir=path.parent, prefix=f".{path.name}.", suffix=".tmp", delete=False) as fh:
        json.dump(state, fh, indent=2, sort_keys=True)
        fh.write("\n")
        tmp = Path(fh.name)
    tmp.replace(path)


def is_uint(val: Any) -> bool:
    return isinstance(val, int) and not isinstance(val, bool) and val >= 0


def norm_sha256(val: Any) -> str | None:
    if not isinstance(val, str):
        return None
    s = val.strip().removeprefix("sha256:").lower()
    return s if SHA256_RE.fullmatch(s) else None


def check_sentry_source(source: Any, ctx: str) -> tuple[str, list[str]]:
    if not isinstance(source, str) or not source.strip():
        return "unknown", [f"{ctx}: missing Sentry read source"]
    val = source.strip()
    if val in UPLOAD_TOKENS:
        return val, [f"{ctx}: upload token ({val}) cannot be assumed to have Sentry read permission"]
    return val, []


def eval_rollback(known_good: Any, rollback_path: Any, data_compat: Any) -> dict[str, Any]:
    blockers: list[str] = []
    unknowns: list[str] = []
    kg = known_good if isinstance(known_good, dict) else {}
    rp = rollback_path if isinstance(rollback_path, dict) else {}
    dc = data_compat if isinstance(data_compat, dict) else {}
    tag, commit = kg.get("tag"), kg.get("commit")
    if not isinstance(tag, str) or not TAG_RE.fullmatch(tag):
        blockers.append("known_good.tag must match vX.Y.Z")
    if not isinstance(commit, str) or not SHA_RE.fullmatch(commit):
        blockers.append("known_good.commit must be a 40-char lowercase SHA")
    assets = kg.get("assets") if isinstance(kg.get("assets"), dict) else {}
    bin_sha, img_sha = norm_sha256(assets.get("annie-mei")), norm_sha256(assets.get("mei.jpg"))
    if not bin_sha:
        blockers.append("known_good.assets['annie-mei'] must be a 64-char SHA256 digest")
    if not img_sha:
        blockers.append("known_good.assets['mei.jpg'] must be a 64-char SHA256 digest")
    if rp.get("method") != "github_release_assets":
        blockers.append("rollback_path.method must be 'github_release_assets'")
    if rp.get("relies_on_startup_backup_only") is True:
        blockers.append("Startup backups are deleted on startup success and are not a durable rollback path")
    if rp.get("verified_without_execution") is not True:
        unknowns.append("Rollback release assets and path are not verified without execution")
    compat = dc.get("status")
    if compat == "incompatible":
        blockers.append(f"Rollback is data-incompatible: {dc.get('reason') or 'irreversible migration'}")
    elif compat in {None, "unknown"}:
        unknowns.append("Data compatibility for rollback is unknown; treat rollback as unsafe")
    elif compat != "compatible":
        blockers.append(f"Invalid data_compatibility.status: {compat!r}")
    safe = not blockers and not unknowns
    dispatch = None
    if safe and isinstance(tag, str) and isinstance(commit, str) and bin_sha and img_sha:
        dispatch = {
            "workflow": ".github/workflows/build-release.yml",
            "ref": "main",
            "inputs": {
                "ref": tag,
                "operation": "rollback",
                "rollback_commit": commit,
                "rollback_binary_sha256": bin_sha,
                "rollback_image_sha256": img_sha,
            },
            "command": (
                f"gh workflow run build-release.yml --repo github.com/{REPOSITORY} --ref main "
                f"-f ref={tag} -f operation=rollback -f rollback_commit={commit} "
                f"-f rollback_binary_sha256={bin_sha} -f rollback_image_sha256={img_sha}"
            ),
        }
    return {
        "status": "blocked" if blockers else ("unknown" if unknowns else "ready"),
        "safe_to_rollback": safe,
        "blockers": blockers,
        "unknowns": unknowns,
        "rollback_dispatch": dispatch,
    }


def eval_baseline(baseline: Any, now: datetime) -> dict[str, Any]:
    if not isinstance(baseline, dict):
        return {"status": "unknown", "source": "unknown", "blockers": [], "unknowns": ["Missing Sentry baseline"]}
    blockers: list[str] = []
    unknowns: list[str] = []
    if baseline.get("organization") != SENTRY_ORG or baseline.get("project") != SENTRY_PROJECT:
        blockers.append(f"Sentry baseline must target {SENTRY_ORG}/{SENTRY_PROJECT}")
    source, src_blk = check_sentry_source(baseline.get("source"), "sentry_baseline")
    blockers.extend(src_blk)
    if baseline.get("access_status") != "verified":
        unknowns.append(f"Sentry baseline read access not verified ({baseline.get('access_status')!r})")
    try:
        if parse_ts(baseline.get("captured_at"), "sentry_baseline.captured_at") > now + timedelta(minutes=1):
            blockers.append("sentry_baseline.captured_at is in the future")
    except MonitorError as err:
        blockers.append(str(err))
    win = baseline.get("window_minutes")
    if not (is_uint(win) and win > 0):
        blockers.append("sentry_baseline.window_minutes must be a positive integer")
    for k in ("error_events", "unresolved_issues", "traffic_events"):
        if not is_uint(baseline.get(k)):
            unknowns.append(f"sentry_baseline.{k} is missing or invalid")
    return {"status": "blocked" if blockers else ("unknown" if unknowns else "ready"), "source": source, "blockers": blockers, "unknowns": unknowns}


def alert(state: dict[str, Any], sev: str, code: str, summary: str, ts: datetime, key: str | None = None) -> dict[str, Any]:
    item = {"severity": sev, "code": code, "summary": summary, "deployment_key": key, "created_at": fmt_ts(ts), "owner_action": "notify_owner_immediately" if sev == "critical" else "report_in_summary"}
    state["alerts"].append(item)
    return item


def active_dep(state: dict[str, Any], requested: str | None = None) -> dict[str, Any]:
    key = state.get("active_deployment_key")
    if not key or key not in state["deployments"]:
        raise MonitorError("No active tracked deployment")
    if requested and requested != key:
        raise MonitorError(f"Deployment {requested} is superseded (active: {key})")
    return state["deployments"][key]


def decide_recovery(state: dict[str, Any], dep: dict[str, Any], *, bot_down: bool, attributable: bool | None, reason: str) -> dict[str, Any]:
    attempted = int(state["repairs_attempted"])
    rem = max(0, MAX_REPAIRS - attempted)
    rb = state["current_rollback_readiness"]
    safe = bool(rb.get("safe_to_rollback"))
    base = {"repairs_attempted": attempted, "repairs_remaining": rem, "safe_to_rollback": safe, "rollback_dispatch": None, "incident_required": True}
    if dep["operation"] == "rollback":
        return {**base, "decision": "escalate_rollback_failed", "safe_to_rollback": False, "repairs_remaining": 0, "reason": "Rollback deployment failed or regressed; stop automatic recovery and escalate to owner"}
    if attributable is False:
        return {**base, "decision": "escalate_non_attributable", "incident_required": False, "reason": f"Non-attributable incident ({reason}); factory policy forbids automatic repair of unrelated incidents"}
    if attributable is None:
        return {**base, "decision": "investigate_attribution", "reason": "Attribution is unknown; establish whether this deployment caused the regression before repair or rollback"}
    if bot_down or attempted >= MAX_REPAIRS:
        why = "bot is down" if bot_down else f"repair limit ({MAX_REPAIRS}) exhausted"
        if safe:
            return {**base, "decision": "rollback", "rollback_dispatch": rb["rollback_dispatch"], "reason": f"Authorized pinned rollback ({why}) to {state['predeploy']['known_good']['tag']}"}
        detail = "; ".join(rb.get("blockers", []) + rb.get("unknowns", [])) or "rollback readiness not verified"
        return {**base, "decision": "escalate_unsafe_rollback", "reason": f"Rollback unsafe ({why}): {detail}"}
    return {**base, "decision": "repair", "repair_number": attempted + 1, "rollback_dispatch": rb["rollback_dispatch"] if safe else None, "reason": f"Attributable regression; plan gated repair #{attempted + 1}/{MAX_REPAIRS} with fresh data compatibility"}


def window_totals(dep: dict[str, Any], start: datetime) -> tuple[datetime, int, int]:
    # Keep every reachable boundary. Prefer cumulative queries, then the latest refresh for identical bounds.
    totals = {start: (0, 0)}
    for window in sorted(reversed(dep["windows"]), key=lambda w: parse_ts(w["start"])):
        left, right = parse_ts(window["start"]), parse_ts(window["end"])
        if left in totals and right not in totals:
            errors, traffic = totals[left]
            totals[right] = errors + window["errors"], traffic + window["traffic"]
    end = max(totals)
    return end, *totals[end]


def cmd_init(args: argparse.Namespace) -> tuple[dict[str, Any], int]:
    now = datetime.now(UTC) if args.now is None else parse_ts(args.now, "--now")
    spec = read_json(args.input)
    ticket = spec.get("ticket")
    if not isinstance(ticket, str) or not ticket.strip():
        raise MonitorError("Missing ticket")
    if spec.get("repository", REPOSITORY) != REPOSITORY:
        raise MonitorError(f"Unsupported repository (expected {REPOSITORY})")
    smoke_mode = spec.get("smoke_mode", "client")
    if smoke_mode not in ("client", "automated_backend"):
        raise MonitorError("smoke_mode must be client or automated_backend")
    commands = spec.get("affected_commands", [])
    if smoke_mode == "automated_backend" and (
        not isinstance(commands, list) or not commands
        or any(not isinstance(command, str) or command not in PROBED_COMMANDS for command in commands)
        or len(commands) != len(set(commands))
    ):
        raise MonitorError("Automated smoke requires a nonempty list of distinct, covered backend commands")
    cand = spec.get("candidate") if isinstance(spec.get("candidate"), dict) else {}
    tag, commit = cand.get("tag"), cand.get("commit")
    if not isinstance(tag, str) or not TAG_RE.fullmatch(tag) or not isinstance(commit, str) or not SHA_RE.fullmatch(commit):
        raise MonitorError("candidate requires valid vX.Y.Z tag and 40-char commit SHA")
    expected_rel = f"annie-mei@{tag[1:]}"
    if cand.get("sentry_release", expected_rel) != expected_rel:
        raise MonitorError(f"candidate.sentry_release must match {expected_rel}")
    rb = eval_rollback(spec.get("known_good"), spec.get("rollback_path"), spec.get("data_compatibility"))
    base = eval_baseline(spec.get("sentry_baseline"), now)
    if smoke_mode == "automated_backend" and base["status"] == "ready" and spec["sentry_baseline"].get("traffic_kind") != "organic_discord_commands":
        base["status"] = "unknown"
        base["unknowns"].append("Automated smoke requires an organic Discord traffic baseline")
    blockers, unknowns = rb["blockers"] + base["blockers"], rb["unknowns"] + base["unknowns"]
    pre_status = "blocked" if blockers else ("unknown" if unknowns else "ready")
    state = {
        "schema_version": 2,
        "ticket": ticket.strip(),
        "repository": REPOSITORY,
        "created_at": fmt_ts(now),
        "updated_at": fmt_ts(now),
        "status": "ready_for_launch" if pre_status == "ready" else f"predeploy_{pre_status}",
        "affected_commands": commands,
        "smoke_mode": smoke_mode,
        "predeploy": {"status": pre_status, "blockers": blockers, "unknowns": unknowns, "known_good": spec.get("known_good"), "rollback_path": spec.get("rollback_path"), "data_compatibility": spec.get("data_compatibility"), "rollback_readiness": rb, "sentry_baseline": spec.get("sentry_baseline"), "baseline_evaluation": base},
        "current_rollback_readiness": rb,
        "planned_deployments": [{"role": "initial", "tag": tag, "commit": commit, "repair_number": 0, "run_id": None}],
        "repairs_attempted": 0,
        "max_automatic_repairs": MAX_REPAIRS,
        "observation_window_minutes": OBSERVATION_MINUTES,
        "active_deployment_key": None,
        "deployments": {},
        "seen_event_ids": [],
        "alerts": [],
        "incident": None,
        "ownership": OWNERSHIP,
    }
    save_state(Path(args.state), state)
    return {"action": "init", "predeploy_status": pre_status, "state_status": state["status"], "safe_to_rollback": rb["safe_to_rollback"], "blockers": blockers, "unknowns": unknowns, "rollback_dispatch": rb["rollback_dispatch"], "ownership": OWNERSHIP}, {"ready": 0, "blocked": 1, "unknown": 2}[pre_status]


def cmd_plan_repair(args: argparse.Namespace) -> tuple[dict[str, Any], int]:
    now = datetime.now(UTC) if args.now is None else parse_ts(args.now, "--now")
    path = Path(args.state)
    state = read_json(path)
    spec = read_json(args.input)
    if state["status"] != "repair_required":
        raise MonitorError(f"Cannot plan repair in status '{state['status']}'")
    if any(p["role"] == "repair" and p["run_id"] is None for p in state["planned_deployments"]):
        raise MonitorError("A planned repair has not been dispatched/ingested yet")
    next_num = state["repairs_attempted"] + 1
    if next_num > MAX_REPAIRS:
        a = alert(state, "critical", "repair_budget_exceeded", f"Repair limit ({MAX_REPAIRS}) already exhausted", now, state.get("active_deployment_key"))
        save_state(path, state)
        return {"action": "plan-repair", "disposition": "rejected", "alert": a, "state_status": state["status"]}, 1
    tag, commit = spec.get("tag"), spec.get("commit")
    if not isinstance(tag, str) or not TAG_RE.fullmatch(tag) or not isinstance(commit, str) or not SHA_RE.fullmatch(commit):
        raise MonitorError("Repair requires valid vX.Y.Z tag and 40-char commit SHA")
    fresh_rb = eval_rollback(state["predeploy"].get("known_good"), state["predeploy"].get("rollback_path"), spec.get("data_compatibility"))
    state["planned_deployments"].append({"role": "repair", "tag": tag, "commit": commit, "repair_number": next_num,
                                         "repairs_deployment": state["active_deployment_key"],
                                         "run_id": None, "rollback_readiness": fresh_rb})
    state["updated_at"] = fmt_ts(now)
    save_state(path, state)
    return {"action": "plan-repair", "disposition": "planned", "repair_number": next_num, "tag": tag, "commit": commit, "safe_to_rollback": fresh_rb["safe_to_rollback"], "rollback_blockers": fresh_rb["blockers"], "rollback_unknowns": fresh_rb["unknowns"]}, 0


def cmd_ingest_event(args: argparse.Namespace) -> tuple[dict[str, Any], int]:
    now = datetime.now(UTC) if args.now is None else parse_ts(args.now, "--now")
    path = Path(args.state)
    state = read_json(path)
    ev = read_json(args.input)
    event_id = ev.get("event_id")
    if not isinstance(event_id, str) or not event_id.strip():
        raise MonitorError("Missing event_id")
    if event_id in state["seen_event_ids"]:
        return {"action": "ingest-event", "disposition": "duplicate", "event_id": event_id, "state_status": state["status"]}, 0
    state["seen_event_ids"].append(event_id)

    wf = ev.get("workflow", ".github/workflows/build-release.yml")
    tag = str(ev.get("requested_ref") or "").removeprefix("refs/tags/")
    if wf not in {".github/workflows/build-release.yml", "build-release.yml"} or ev.get("event_name") != "workflow_dispatch" or not TAG_RE.fullmatch(tag):
        state["updated_at"] = fmt_ts(now)
        save_state(path, state)
        return {"action": "ingest-event", "disposition": "ignored", "event_id": event_id, "state_status": state["status"]}, 0

    run_id, commit, op, wf_status = ev.get("run_id"), ev.get("commit"), ev.get("operation", "deploy"), ev.get("workflow_status")
    if not is_uint(run_id) or not isinstance(commit, str) or not SHA_RE.fullmatch(commit) or op not in {"deploy", "rollback"} or not isinstance(wf_status, str) or not wf_status.strip():
        raise MonitorError("Invalid workflow event fields")

    dep_key = f"{commit}:{run_id}"
    conclusion, deploy_job = ev.get("conclusion"), ev.get("deploy_job_conclusion")
    started_at = parse_ts(ev["started_at"], "started_at") if ev.get("started_at") else now
    completed_at = parse_ts(ev["completed_at"], "completed_at") if ev.get("completed_at") else None
    alerts: list[dict[str, Any]] = []

    if dep_key in state["deployments"]:
        dep = state["deployments"][dep_key]
        if op != dep["operation"] or tag != dep["tag"]:
            raise MonitorError(f"Conflicting event metadata for {dep_key}: expected {dep['operation']} {dep['tag']}, got {op} {tag}")
        dep["events"].append(event_id)
        if dep_key != state["active_deployment_key"]:
            state["updated_at"] = fmt_ts(now)
            save_state(path, state)
            return {"action": "ingest-event", "disposition": "stale_superseded", "deployment_key": dep_key, "state_status": state["status"]}, 0
        changed = False
        for k in ("sentry_release_step", "sentry_symbols_step"):
            # A later workflow summary cannot undo a failure found in the job log.
            if k == "sentry_release_step" and dep.get(k) == "failure":
                continue
            if k in ev and ev[k] is not None and ev[k] != dep.get(k):
                dep[k] = ev[k]
                changed = True
                if k == "sentry_release_step" and ev[k] == "failure":
                    alerts.append(alert(state, "warning", "sentry_release_step_failed", f"Sentry release step failed for {dep['sentry_release']}", now, dep_key))
        if dep["workflow_status"] == "completed" and wf_status != "completed":
            state["updated_at"] = fmt_ts(now)
            save_state(path, state)
            return {"action": "ingest-event", "disposition": "stale_transition", "deployment_key": dep_key, "alerts": alerts, "state_status": state["status"]}, 0
        if dep["workflow_status"] == wf_status and dep["conclusion"] == conclusion and dep["deploy_job_conclusion"] == deploy_job:
            state["updated_at"] = fmt_ts(now)
            save_state(path, state)
            return {"action": "ingest-event", "disposition": "evidence_updated" if changed else "duplicate_state", "deployment_key": dep_key, "alerts": alerts, "state_status": state["status"]}, 0
        if dep["workflow_status"] == "completed":
            raise MonitorError(f"Conflicting completion state for already-completed deployment {dep_key}")
        dep["workflow_status"], dep["conclusion"], dep["deploy_job_conclusion"] = wf_status, conclusion, deploy_job
        if completed_at and not dep["completed_at"]:
            dep["completed_at"] = fmt_ts(completed_at)
    else:
        if op == "rollback":
            kg = state["predeploy"].get("known_good") or {}
            if state["status"] != "rollback_required":
                raise MonitorError(f"Unexpected rollback while status is '{state['status']}'")
            if tag != kg.get("tag") or commit != kg.get("commit"):
                raise MonitorError(f"Rollback ({tag}@{commit}) does not match known-good ({kg.get('tag')}@{kg.get('commit')})")
            if not state["current_rollback_readiness"]["safe_to_rollback"]:
                raise MonitorError("Rollback readiness is unsafe")
            role, rep_num = "rollback", 0
        else:
            planned = next((p for p in reversed(state["planned_deployments"]) if p["tag"] == tag and p["commit"] == commit and p["run_id"] is None), None)
            if planned is None:
                raise MonitorError(f"Unplanned deployment {tag}@{commit} (run {run_id}) rejected; register repairs via plan-repair")
            planned["run_id"] = run_id
            role, rep_num = planned["role"], planned["repair_number"]
            if role == "repair":
                if planned["repairs_deployment"] != state["active_deployment_key"]:
                    raise MonitorError("Repair targets a superseded deployment")
                state["repairs_attempted"] = rep_num
                state["current_rollback_readiness"] = planned["rollback_readiness"]
        prev_key = state.get("active_deployment_key")
        if prev_key and prev_key in state["deployments"] and state["deployments"][prev_key]["status"] not in {"healthy", "rolled_back"}:
            state["deployments"][prev_key]["status"] = "superseded"
        dep = {
            "deployment_key": dep_key, "role": role, "repair_number": rep_num, "run_id": run_id, "commit": commit, "tag": tag,
            "sentry_release": f"annie-mei@{tag[1:]}", "operation": op, "workflow_status": wf_status, "conclusion": conclusion,
            "smoke_mode": state.get("smoke_mode", "client") if role == "initial" else "client",
            "deploy_job_conclusion": deploy_job, "sentry_release_step": ev.get("sentry_release_step", "unknown"),
            "sentry_symbols_step": ev.get("sentry_symbols_step", "unknown"), "started_at": fmt_ts(started_at),
            "completed_at": fmt_ts(completed_at) if completed_at else None, "observation_started_at": None,
            "observation_deadline_at": None, "windows": [], "covered_intervals": [], "running_revision_verification": None,
            "smoke_evidence": None, "observations": [], "seen_observation_ids": [], "regression_locked": False,
            "events": [event_id], "status": "deploying",
        }
        state["deployments"][dep_key] = dep
        state["active_deployment_key"] = dep_key

    recovery = None
    if wf_status == "completed":
        if conclusion == "success" and deploy_job in {None, "success"}:
            if not dep["observation_started_at"]:
                start = completed_at or now
                dep["observation_started_at"] = fmt_ts(start)
                dep["observation_deadline_at"] = fmt_ts(start + timedelta(minutes=OBSERVATION_MINUTES))
            dep["status"] = "rollback_deployed" if op == "rollback" else "observing"
            state["status"] = "verifying_rollback" if op == "rollback" else "observing"
            if dep["sentry_release_step"] == "failure":
                alerts.append(alert(state, "warning", "sentry_release_step_failed", f"Sentry release step failed for {dep['sentry_release']}", now, dep_key))
        else:
            dep["status"], dep["regression_locked"] = "deploy_failed", True
            if op == "rollback":
                state["status"] = "escalated"
                alerts.append(alert(state, "critical", "rollback_deploy_failed", f"Rollback run {run_id} for {tag} failed", now, dep_key))
                recovery = decide_recovery(state, dep, bot_down=True, attributable=True, reason="rollback workflow failed")
            else:
                alerts.append(alert(state, "critical", "release_deploy_failed", f"Release run {run_id} for {tag} failed", now, dep_key))
                bot_down = bool(ev.get("bot_down", False))
                attr = ev.get("attributable")
                if attr is not None and not isinstance(attr, bool):
                    raise MonitorError("event.attributable must be boolean or null")
                if bot_down or (dep["role"] == "repair" and state["repairs_attempted"] >= MAX_REPAIRS):
                    recovery = decide_recovery(state, dep, bot_down=bot_down, attributable=attr, reason=str(ev.get("attribution_reason") or "startup failed"))
                    state["status"] = {"rollback": "rollback_required", "repair": "repair_required", "investigate_attribution": "regression_detected"}.get(recovery["decision"], "escalated")
                else:
                    state["status"] = "deploy_failed"
    else:
        dep["status"], state["status"] = "deploying", "deploying"

    state["updated_at"] = fmt_ts(now)
    save_state(path, state)
    return {"action": "ingest-event", "disposition": "tracked", "deployment_key": dep_key, "role": dep["role"], "deployment_status": dep["status"], "state_status": state["status"], "observation_deadline_at": dep["observation_deadline_at"], "repairs_attempted": state["repairs_attempted"], "recovery": recovery, "alerts": alerts}, 0


def verify_release_probe(dep: dict, payload: dict, now: datetime, rev_failed: bool,
                         failures: list[str], unknowns: list[str]) -> bool:
    probe = payload.get("release_probe")
    rev = payload.get("running_revision")
    if not isinstance(probe, dict) or not isinstance(rev, dict):
        unknowns.append("Missing attributable release_probe or running_revision evidence")
        return False
    invocation = probe.get("invocation_id")
    digest = norm_sha256(probe.get("binary_sha256"))
    if (
        not isinstance(invocation, str) or not INVOCATION_RE.fullmatch(invocation)
        or invocation != rev.get("invocation_id")
        or not digest
        or not is_uint(probe.get("run_id")) or probe["run_id"] != dep["run_id"]
        or probe.get("commit") != dep["commit"] or probe.get("tag") != dep["tag"]
        or probe.get("version") != dep["tag"][1:]
    ):
        raise MonitorError("Release probe does not match the running revision, deployment run, and invocation")
    captured = parse_ts(probe.get("captured_at"), "release_probe.captured_at")
    if not dep.get("completed_at") or not parse_ts(dep["started_at"]) <= captured <= min(now, parse_ts(dep["completed_at"])):
        raise MonitorError("Release probe is outside the completed workflow run")
    if dep.get("release_probe") is not None and probe != dep["release_probe"]:
        raise MonitorError("Cannot replace the collected probe for this deployment")
    if dep.get("probe_finished") and not (rev_failed and not dep["regression_locked"]):
        raise MonitorError("Duplicate release probe evidence for this deployment")
    results = probe.get("results")
    if (not isinstance(probe.get("gateway_ready"), bool)
        or probe.get("registration") not in ("passed", "mismatched", "failed", "unverified")
        or not isinstance(results, dict) or results.keys() - PROBED_COMMANDS
        or any(status not in ("passed", "mismatched", "unverified") for status in results.values())):
        raise MonitorError("Malformed release probe verdicts")
    qa = payload.get("qa")
    if not isinstance(qa, dict) or (
        qa.get("commit") != dep["commit"] or qa.get("workflow") != "qa.yml"
        or qa.get("conclusion") != "success" or not is_uint(qa.get("run_id")) or qa["run_id"] == 0
    ):
        unknowns.append("Disposable QA must pass on the exact deployed commit")
    if probe.get("gateway_ready") is not True:
        unknowns.append("No invocation-scoped Gateway readiness")
    if probe.get("registration") in ("failed", "mismatched"):
        failures.append("Discord command registration failed or did not match the catalog")
    elif probe.get("registration") != "passed":
        unknowns.append("Discord command registration is unverified")
    if results.keys() != PROBED_COMMANDS:
        unknowns.append("Release probe did not report exactly the three expected commands")
    for command in sorted(PROBED_COMMANDS):
        if results.get(command) == "mismatched":
            failures.append(f"Release probe result did not match for /{command}")
        elif results.get(command) != "passed":
            unknowns.append(f"Release probe for /{command} is unverified; investigate upstream and application separately")
    # Missing QA can be reconciled; an accepted result or negative finding must
    # not be replaced by a different upload for the same invocation.
    dep["release_probe"] = probe
    dep["probe_invocation_id"] = invocation
    dep["probe_binary_sha256"] = digest
    return True


def cmd_record_verification(args: argparse.Namespace) -> tuple[dict[str, Any], int]:
    now = datetime.now(UTC) if args.now is None else parse_ts(args.now, "--now")
    path = Path(args.state)
    state = read_json(path)
    dep = active_dep(state, args.deployment)
    automated = dep.get("smoke_mode") == "automated_backend"
    payload = read_json(args.input)
    rev_fail, rev_unk, smk_fail, smk_unk = [], [], [], []
    invocation = None
    rev = payload.get("running_revision")
    if not isinstance(rev, dict):
        rev_unk.append("Missing running_revision evidence")
    else:
        obs_tag, obs_ver = rev.get("observed_tag"), rev.get("observed_version")
        has_t = isinstance(obs_tag, str) and bool(obs_tag.strip())
        has_v = isinstance(obs_ver, str) and bool(obs_ver.strip())
        if not has_t and not has_v:
            rev_unk.append("Missing observed_tag and observed_version")
        if has_t and obs_tag != dep["tag"]:
            rev_fail.append(f"Running tag mismatch: expected {dep['tag']}, got {obs_tag!r}")
        if has_v and obs_ver != dep["tag"][1:]:
            rev_fail.append(f"Running version mismatch: expected {dep['tag'][1:]}, got {obs_ver!r}")
        if automated:
            if not has_t or not has_v:
                rev_unk.append("Automated smoke requires both observed_tag and observed_version")
            commit = rev.get("observed_commit")
            if not isinstance(commit, str) or not SHA_RE.fullmatch(commit):
                rev_unk.append("Automated smoke requires a valid observed_commit")
            elif commit != dep["commit"]:
                rev_fail.append(f"Running commit mismatch: expected {dep['commit']}, got {commit}")
        if rev.get("startup_ready") is False:
            rev_fail.append("Startup readiness failed")
        elif rev.get("startup_ready") is not True:
            rev_unk.append("Missing startup_ready confirmation")
        invocation = rev.get("invocation_id")
        if not isinstance(invocation, str) or not invocation.strip():
            rev_unk.append("Missing systemd InvocationID")

    smoke = payload.get("smoke_tests")
    if automated:
        if verify_release_probe(dep, payload, now, bool(rev_fail), smk_fail, smk_unk):
            dep["probe_finished"] = bool(smk_fail) or not (smk_unk or rev_fail or rev_unk)
        else:
            rev_unk.append("Running revision readback is not attributable to the deployment probe")
            rev_fail.clear()
    elif not isinstance(smoke, dict):
        smk_unk.append("Missing smoke_tests evidence")
    else:
        if smoke.get("auth_healthz_only") is True:
            smk_unk.append("Auth /healthz alone is not bot readiness; run affected Discord command smoke checks")
        cmds = smoke.get("commands")
        if not isinstance(cmds, list) or not cmds:
            smk_unk.append("No affected command smoke-test results recorded")
        else:
            seen: set[str] = set()
            for item in cmds:
                if not isinstance(item, dict) or not isinstance(item.get("name"), str) or not item["name"].strip():
                    smk_unk.append("Malformed smoke-test entry")
                    continue
                if item["name"] in seen:
                    raise MonitorError("Duplicate client smoke result")
                seen.add(item["name"])
                if item.get("status") == "failed":
                    smk_fail.append(f"Smoke test failed for {item['name']}: {item.get('detail') or 'failed'}")
                elif item.get("status") != "passed":
                    smk_unk.append(f"Smoke test for {item['name']} not passed ({item.get('status')!r})")
            miss = sorted(set(state.get("affected_commands") or []) - seen)
            if miss:
                smk_unk.append(f"Missing smoke tests for affected commands: {', '.join(miss)}")
    rev_st = "failed" if rev_fail else ("unknown" if rev_unk else "verified")
    smk_st = "failed" if smk_fail else ("unverified" if smk_unk else "passed")

    if rev_st == "verified" and rev.get("organic_delivery_supported") is True:
        dep["organic_delivery_required"] = True
    dep["running_revision_verification"] = {"status": rev_st, "recorded_at": fmt_ts(now), "reasons": rev_fail,
                                           "unknowns": rev_unk, "invocation_id": invocation if rev_st == "verified" else None}
    dep["smoke_evidence"] = {"status": smk_st, "recorded_at": fmt_ts(now), "reasons": smk_fail, "unknowns": smk_unk}
    alerts: list[dict[str, Any]] = []
    if rev_st == "failed" or smk_st == "failed":
        dep["regression_locked"] = True
        alerts.append(alert(state, "critical", "verification_failed", "; ".join(rev_fail + smk_fail), now, dep["deployment_key"]))
        dep["status"] = "rollback_verification_failed" if dep["operation"] == "rollback" else "regression_detected"
        state["status"] = "escalated" if dep["operation"] == "rollback" else "regression_detected"
    elif dep["operation"] == "rollback" and not dep["regression_locked"]:
        dep["status"] = "rollback_verified" if (rev_st == "verified" and smk_st == "passed") else "rollback_unverified"
        state["status"] = "rolled_back" if dep["status"] == "rollback_verified" else "verifying_rollback"

    state["updated_at"] = fmt_ts(now)
    save_state(path, state)
    overall = "failed" if (rev_st == "failed" or smk_st == "failed") else ("verified" if (rev_st == "verified" and smk_st == "passed") else "unverified")
    return {"action": "record-verification", "deployment_key": dep["deployment_key"], "overall_status": overall, "running_revision_status": rev_st, "smoke_status": smk_st, "reasons": rev_fail + smk_fail, "unknowns": rev_unk + smk_unk, "alerts": alerts, "state_status": state["status"]}, {"verified": 0, "failed": 1, "unverified": 2}[overall]


def evaluate_organic_delivery(dep: dict, sample: dict, deadline: datetime, observed_at: datetime,
                              issues: list[str], missing: list[str]) -> dict:
    evidence = sample.get("organic_delivery")
    invocation = dep.get("probe_invocation_id") or (dep.get("running_revision_verification") or {}).get("invocation_id")
    report = {command: {"ack": "unverified", "reply": "unverified"} for command in sorted(PROBED_COMMANDS)}
    if not isinstance(evidence, dict) or (
        evidence.get("source") != "amp_sentry_mcp" or evidence.get("release") != dep["sentry_release"]
        or not invocation or evidence.get("invocation_id") != invocation
    ):
        missing.append("Organic reply evidence is unavailable or does not match the running invocation")
        return report
    try:
        start = parse_ts(evidence.get("window_start"), "organic_delivery.window_start")
        end = parse_ts(evidence.get("window_end"), "organic_delivery.window_end")
        if start != parse_ts(dep["started_at"]) or not start < end <= min(observed_at, deadline):
            raise MonitorError("Organic acknowledgement window must cover the pinned run up to the elapsed observation window")
        query_end = parse_ts(evidence.get("queried_through", evidence.get("window_end")), "organic_delivery.queried_through")
        if not end <= query_end <= min(observed_at, deadline + REPLY_GRACE):
            raise MonitorError("Organic reply query exceeds the elapsed window or the one-minute reply grace period")
    except MonitorError as err:
        missing.append(str(err))
        return report
    if observed_at >= deadline and end != deadline:
        missing.append("Organic reply query does not cover the full observation window")
    counts = evidence.get("counts")
    allowed = {"ack": (DELIVERY_FAILURES - {"unexpected"}) | {"accepted"},
               "reply": DELIVERY_FAILURES | {"expected", "fallback"}}
    if not isinstance(counts, dict) or set(counts) - PROBED_COMMANDS or any(
        not isinstance(stages, dict) or set(stages) - allowed.keys() or any(
            not isinstance(outcomes, dict) or set(outcomes) - allowed[stage] or any(not is_uint(n) for n in outcomes.values())
            for stage, outcomes in stages.items()
        ) for stages in counts.values()
    ):
        missing.append("Malformed organic acknowledgement or final reply counts")
        return report
    for command, stages in counts.items():
        for stage, outcomes in stages.items():
            failed = sorted(outcome for outcome in DELIVERY_FAILURES if outcomes.get(outcome, 0))
            if failed:
                issues.append(f"Organic /{command} {stage} failed: {', '.join(failed)}")
                report[command][stage] = "failed"
            elif outcomes.get("accepted" if stage == "ack" else "expected"):
                report[command][stage] = "observed"
            report[command][f"{stage}_counts"] = outcomes
        if observed_at >= deadline and stages.get("ack", {}).get("accepted", 0) != sum(stages.get("reply", {}).values()):
            missing.append(f"Organic /{command} accepted acknowledgement and final reply counts do not agree")
    return report


def cmd_observe(args: argparse.Namespace) -> tuple[dict[str, Any], int]:
    now = datetime.now(UTC) if args.now is None else parse_ts(args.now, "--now")
    path = Path(args.state)
    state = read_json(path)
    dep = active_dep(state, args.deployment)
    sample = read_json(args.input)
    obs_id = sample.get("observation_id")
    if not isinstance(obs_id, str) or not obs_id.strip():
        raise MonitorError("Missing observation_id")
    if obs_id in dep["seen_observation_ids"]:
        return {"action": "observe", "disposition": "duplicate", "observation_id": obs_id, "deployment_key": dep["deployment_key"], "state_status": state["status"]}, 0

    observed_at = parse_ts(sample["observed_at"], "observed_at") if sample.get("observed_at") else now
    if observed_at > now:
        raise MonitorError("observed_at cannot be in the future")
    attr = sample.get("attributable")
    if attr is not None and not isinstance(attr, bool):
        raise MonitorError("observation.attributable must be boolean or null")
    attr_reason = str(sample.get("attribution_reason") or "no attribution detail provided")

    if dep["status"] == "deploy_failed":
        bot_down = bool(sample.get("bot_down", False)) or sample.get("service_active") is False
        startup_restored = sample.get("startup_rollback_restored") is True
        rec = decide_recovery(state, dep, bot_down=bot_down, attributable=attr, reason=attr_reason)
        state["status"] = {"rollback": "rollback_required", "repair": "repair_required", "investigate_attribution": "regression_detected"}.get(rec["decision"], "escalated")
        dep["seen_observation_ids"].append(obs_id)
        a = alert(state, "critical", f"failed_deploy_{rec['decision']}", rec["reason"], observed_at, dep["deployment_key"])
        dep["observations"].append({"observation_id": obs_id, "observed_at": fmt_ts(observed_at), "verdict": "regression", "recovery": rec})
        state["updated_at"] = fmt_ts(observed_at)
        save_state(path, state)
        return {"action": "observe", "disposition": "recorded", "observation_id": obs_id, "deployment_key": dep["deployment_key"], "state_status": state["status"], "evaluation": {"verdict": "regression", "bot_down": bot_down, "startup_rollback_restored": startup_restored, "recovery": rec, "issues": ["Deployment failed startup"], "missing_evidence": []}, "alerts": [a]}, 1

    if not dep.get("observation_started_at"):
        raise MonitorError(f"Deployment {dep['deployment_key']} has not completed startup")
    obs_start, deadline = parse_ts(dep["observation_started_at"]), parse_ts(dep["observation_deadline_at"])
    if observed_at < obs_start:
        raise MonitorError(f"observed_at ({fmt_ts(observed_at)}) precedes observation start ({fmt_ts(obs_start)})")

    issues: list[str] = []
    missing: list[str] = []
    bot_down = bool(sample.get("bot_down", False)) or sample.get("service_active") is False
    if bot_down:
        issues.append("Bot service is down or inactive")
    if sample.get("restarted_unexpectedly") is True:
        issues.append("Bot restarted unexpectedly during observation window")
    organic_delivery = None
    automated = dep.get("smoke_mode") == "automated_backend"
    if automated or dep.get("organic_delivery_required") or "organic_delivery" in sample:
        organic_delivery = evaluate_organic_delivery(dep, sample, deadline, observed_at, issues, missing)
    if automated and observed_at >= deadline:
        running = sample.get("running_service")
        if not isinstance(running, dict) or running.get("source") != "bot-telemetry.yml":
            missing.append("Missing post-window service readback")
        else:
            try:
                checked_at = parse_ts(running.get("captured_at"), "running_service.captured_at")
                if not deadline <= checked_at <= observed_at:
                    raise MonitorError("Service readback must follow the observation window")
                observed_id, observed_digest = running.get("invocation_id"), norm_sha256(running.get("binary_sha256"))
                if running.get("active") is False:
                    bot_down = True
                    issues.append("Bot service is inactive at closeout")
                elif (running.get("active") is not True or not dep.get("probe_binary_sha256")
                      or not isinstance(observed_id, str) or not INVOCATION_RE.fullmatch(observed_id) or not observed_digest):
                    missing.append("Service readback is incomplete")
                elif (observed_id, observed_digest) != (dep["probe_invocation_id"], dep["probe_binary_sha256"]):
                    issues.append("Service no longer matches the verified invocation and deployed binary")
            except MonitorError as err:
                missing.append(str(err))

    base_eval = state["predeploy"]["baseline_evaluation"]
    baseline = state["predeploy"].get("sentry_baseline") or {}
    if base_eval["status"] != "ready":
        missing.append(f"Pre-deploy Sentry baseline is not ready ({base_eval['status']})")
    source, src_blk = check_sentry_source(sample.get("source"), "observation")
    missing.extend(src_blk)
    verified_metadata = None
    if dep.get("sentry_release_step") == "failure":
        metadata = sample.get("sentry_metadata")
        if (source == "amp_sentry_mcp" and isinstance(metadata, dict)
                and metadata.get("organization") == SENTRY_ORG and metadata.get("project") == SENTRY_PROJECT
                and metadata.get("version") == dep["sentry_release"] and metadata.get("last_commit") == dep["commit"]):
            try:
                released = parse_ts(metadata.get("date_released"), "date_released")
                # Preflight predates publication. A delayed event without started_at
                # records ingestion time, which can be later than finalization.
                if parse_ts(state["created_at"]) <= released <= observed_at:
                    verified_metadata = {k: metadata[k] for k in ("organization", "project", "version", "last_commit", "date_released")}
            except MonitorError:
                pass  # Missing finalization must not mask a concurrent regression.
        if not verified_metadata:
            missing.append("Workflow Sentry release step failed; release-scoped telemetry is unverified")

    telemetry_ok = not src_blk and sample.get("telemetry_status") == "available"
    if sample.get("telemetry_status") != "available":
        missing.append(f"Sentry telemetry unavailable ({sample.get('telemetry_status')!r})")
    if sample.get("sentry_release") != dep["sentry_release"]:
        telemetry_ok = False
        missing.append(f"Observation release ({sample.get('sentry_release')!r}) does not match active {dep['sentry_release']}")

    sample_mins = 0.0
    cs = ce = obs_start
    if telemetry_ok:
        try:
            ws, we = parse_ts(sample.get("window_start"), "window_start"), parse_ts(sample.get("window_end"), "window_end")
            if ws >= we or we > min(observed_at, deadline) or ws < obs_start:
                raise MonitorError("Observation query interval must stay within the elapsed launch window")
            sample_mins = (we - ws).total_seconds() / 60.0
            cs, ce = ws, we
        except MonitorError as err:
            telemetry_ok = False
            missing.append(str(err))

    traffic_cmp = None
    if telemetry_ok:
        errs, new_iss, crit, traffic = sample.get("error_events"), sample.get("new_issues"), sample.get("critical_errors", 0), sample.get("traffic_events")
        if not is_uint(errs):
            missing.append("Missing error_events")
        if not is_uint(new_iss):
            missing.append("Missing new_issues")
        if dep.get("smoke_mode") == "automated_backend" and sample.get("traffic_kind") != "organic_discord_commands":
            traffic = None
            missing.append("Sentry traffic must count organic Discord command activity only")
        if not is_uint(traffic):
            missing.append("Missing traffic_events")
        elif traffic == 0:
            missing.append("Zero observed traffic events; silence is unverified, not healthy")
        if is_uint(errs) and is_uint(new_iss) and is_uint(traffic) and ce > cs:
            dep["windows"].append({"start": fmt_ts(cs), "end": fmt_ts(ce), "errors": errs, "traffic": traffic})
        if is_uint(crit) and crit > 0:
            issues.append(f"{crit} critical/fatal Sentry error(s) in {dep['sentry_release']}")
        if is_uint(new_iss) and new_iss > 0:
            issues.append(f"{new_iss} new Sentry issue(s) introduced in {dep['sentry_release']}")
        end, total_errors, total_traffic = window_totals(dep, obs_start)
        dep["covered_intervals"] = [[fmt_ts(obs_start), fmt_ts(end)]] if end > obs_start else []
        if end == deadline and total_traffic == 0 and traffic != 0:
            missing.append("No traffic in the full launch window")
        comparisons = [(sample_mins, errs, traffic)]
        if end > obs_start and (cs, ce) != (obs_start, end):
            comparisons.append(((end - obs_start).total_seconds() / 60, total_errors, total_traffic))
        for sample_mins, errs, traffic in comparisons:
            if base_eval["status"] != "ready":
                break
            bm = baseline["window_minutes"]
            if is_uint(errs):
                exp_e = baseline["error_events"] * (sample_mins / bm)
                thr = max(3, math.ceil(exp_e * 2)) if baseline["error_events"] > 0 else 1
                if errs >= thr:
                    issues.append(f"Rate-normalized error spike: {errs} in {sample_mins:.1f}m (expected ~{exp_e:.2f}, threshold {thr})")
            if is_uint(traffic):
                exp_t = baseline["traffic_events"] * (sample_mins / bm)
                ratio = (traffic / exp_t) if exp_t > 0 else None
                traffic_cmp = {"observed_events": traffic, "expected_events": round(exp_t, 2), "ratio": round(ratio, 3) if ratio is not None else None}
                if exp_t >= 4 and 0 < traffic < exp_t * 0.25:
                    issues.append(f"Traffic collapse >75% below baseline ({traffic} vs expected ~{exp_t:.1f} in {sample_mins:.1f}m)")

    rev_chk, smk_chk = dep.get("running_revision_verification"), dep.get("smoke_evidence")
    if not rev_chk or rev_chk["status"] != "verified":
        (issues.extend(rev_chk["reasons"]) if rev_chk and rev_chk["status"] == "failed" else missing.append("Running revision is not verified"))
    if not smk_chk or smk_chk["status"] != "passed":
        (issues.extend(smk_chk["reasons"]) if smk_chk and smk_chk["status"] == "failed" else missing.append("Affected command smoke tests are unverified"))

    window_done = observed_at >= deadline
    full_cov = dep["covered_intervals"] == [[fmt_ts(obs_start), fmt_ts(deadline)]]
    if window_done and not full_cov:
        missing.append("Sentry samples do not cover the full 30-minute observation window without gaps")

    serious = bool(issues) or bool(dep["regression_locked"])
    if serious and not issues:
        issues.append("Prior serious regression on this deployment remains unresolved until a new repair or verified rollback")

    rec, alerts = None, []
    if serious:
        verdict = "regression"
        dep["regression_locked"], dep["status"] = True, "regression_detected"
        rec = decide_recovery(state, dep, bot_down=bot_down, attributable=attr, reason=attr_reason)
        state["status"] = {"rollback": "rollback_required", "repair": "repair_required", "investigate_attribution": "regression_detected"}.get(rec["decision"], "escalated")
        alerts.append(alert(state, "critical", f"regression_{rec['decision']}", f"{'; '.join(issues)} -> {rec['reason']}", observed_at, dep["deployment_key"]))
    elif missing:
        verdict = "unverified" if window_done else "observing_unverified"
        if window_done:
            dep["status"] = "rollback_unverified" if dep["operation"] == "rollback" else "unverified"
            state["status"] = "unverified"
            alerts.append(alert(state, "warning", "observation_unverified", "; ".join(missing), observed_at, dep["deployment_key"]))
    elif window_done:
        verdict = "healthy"
        dep["status"] = "rollback_verified" if dep["operation"] == "rollback" else "healthy"
        state["status"] = "rolled_back" if dep["operation"] == "rollback" else "healthy"
    else:
        verdict = "observing_healthy"

    ev_out = {"verdict": verdict, "window_complete": window_done, "full_window_covered": full_cov, "covered_intervals": dep["covered_intervals"], "observed_at": fmt_ts(observed_at), "observation_deadline_at": fmt_ts(deadline), "remaining_seconds": max(0, int((deadline - observed_at).total_seconds())), "source": source, "traffic_comparison": traffic_cmp, "issues": issues, "missing_evidence": missing, "recovery": rec}
    dep["seen_observation_ids"].append(obs_id)
    if organic_delivery is not None:
        ev_out["organic_delivery"] = organic_delivery
    if verified_metadata:
        ev_out["sentry_metadata"] = verified_metadata
    dep["observations"].append({"observation_id": obs_id, "evaluation": ev_out})
    state["updated_at"] = fmt_ts(observed_at)
    save_state(path, state)
    return {"action": "observe", "disposition": "recorded", "observation_id": obs_id, "deployment_key": dep["deployment_key"], "state_status": state["status"], "evaluation": ev_out, "alerts": alerts}, {"healthy": 0, "observing_healthy": 0, "observing_unverified": 2, "unverified": 2, "regression": 1}[verdict]


def cmd_record_incident(args: argparse.Namespace) -> tuple[dict[str, Any], int]:
    now = datetime.now(UTC) if args.now is None else parse_ts(args.now, "--now")
    path = Path(args.state)
    state = read_json(path)
    if args.deployment:
        active_dep(state, args.deployment)
    d = read_json(args.input)
    for k in ("impact", "root_cause_or_uncertainty", "recovery_verification", "why_checks_missed", "prevention_title", "prevention_summary"):
        if not isinstance(d.get(k), str) or not d[k].strip():
            raise MonitorError(f"Missing incident field: {k}")
    timeline = d.get("timeline") or ([f"{state['created_at']}: Pre-deploy `{state['predeploy']['status']}`"] + [f"{x['started_at']}: {x['role']} {x['tag']} (run {x['run_id']}) -> {x['status']}" for x in state["deployments"].values()] + [f"{a['created_at']}: [{a['severity']}] {a['code']}: {a['summary']}" for a in state["alerts"]])
    init_c, kg = state["planned_deployments"][0], state["predeploy"].get("known_good") or {}
    evidence = d.get("evidence") or [f"Ticket: {state['ticket']}", f"Candidate: {init_c['tag']} ({init_c['commit']})", f"Known-good: {kg.get('tag')} ({kg.get('commit')})", f"Repairs: {state['repairs_attempted']}/{MAX_REPAIRS}", f"Final status: {state['status']}"]
    md = "\n".join([f"# Launch Incident Postmortem: {state['ticket']} ({init_c['tag']})", "", f"- Recorded at: {fmt_ts(now)}", f"- Repository: `{state['repository']}`", f"- Final status: `{state['status']}`", f"- Repairs attempted: {state['repairs_attempted']}/{MAX_REPAIRS}", "", "## Impact", d["impact"].strip(), "", "## Timeline", *[f"- {i}" for i in timeline], "", "## Evidence", *[f"- {i}" for i in evidence], "", "## Root Cause or Uncertainty", d["root_cause_or_uncertainty"].strip(), "", "## Recovery Verification", d["recovery_verification"].strip(), "", "## Why Checks Missed It", d["why_checks_missed"].strip(), ""])
    existing_id = d.get("existing_prevention_issue_id")
    followup = {"action": "reuse_existing" if existing_id else "create_one_unassigned_backlog_issue", "existing_issue_id": existing_id, "max_followups_created": 1, "linear_issue_payload": {"team": "Annie Mei", "status": "Backlog", "assignee": None, "delegate": None, "assigned_to_factory": False, "related_issue": state["ticket"], "title": d["prevention_title"].strip(), "description": f"{d['prevention_summary'].strip()}\n\nLinked launch ticket: {state['ticket']}\nWhy checks missed it: {d['why_checks_missed'].strip()}"}}
    state["incident"] = {"recorded_at": fmt_ts(now), "postmortem_markdown": md, "prevention_followup": followup}
    state["updated_at"] = fmt_ts(now)
    save_state(path, state)
    if args.postmortem_out:
        out = Path(args.postmortem_out)
        out.parent.mkdir(parents=True, exist_ok=True)
        out.write_text(md, encoding="utf-8")
    return {"action": "record-incident", "ticket": state["ticket"], "state_status": state["status"], "prevention_followup": followup, "postmortem_markdown": md}, 0


def cmd_status(args: argparse.Namespace) -> tuple[dict[str, Any], int]:
    state = read_json(Path(args.state))
    key = state.get("active_deployment_key")
    dep = state["deployments"].get(key) if key else None
    return {"action": "status", "ticket": state["ticket"], "state_status": state["status"], "predeploy_status": state["predeploy"]["status"], "safe_to_rollback": state["current_rollback_readiness"]["safe_to_rollback"], "repairs_attempted": state["repairs_attempted"], "max_automatic_repairs": MAX_REPAIRS, "tracked_deployments": len(state["deployments"]), "active_deployment_key": key, "active_deployment_status": dep["status"] if dep else None, "alert_count": len(state["alerts"]), "has_incident": state["incident"] is not None}, 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    subs = parser.add_subparsers(dest="command", required=True)
    for name, fn, extras in (("init", cmd_init, [("input", True)]), ("plan-repair", cmd_plan_repair, [("input", True)]), ("ingest-event", cmd_ingest_event, [("input", True)]), ("record-verification", cmd_record_verification, [("input", True), ("deployment", False)]), ("observe", cmd_observe, [("input", True), ("deployment", False)]), ("record-incident", cmd_record_incident, [("input", True), ("deployment", False), ("postmortem-out", False)]), ("status", cmd_status, [])):
        sub = subs.add_parser(name)
        sub.add_argument("--state", required=True)
        sub.add_argument("--now", default=None)
        for flag, req in extras:
            sub.add_argument(f"--{flag}", required=req)
        sub.set_defaults(handler=fn)
    args = parser.parse_args(argv)
    try:
        out, code = args.handler(args)
    except (MonitorError, OSError) as err:
        print(json.dumps({"error": str(err)}, indent=2))
        return 1
    print(json.dumps(out, indent=2))
    return code


if __name__ == "__main__":
    raise SystemExit(main())
