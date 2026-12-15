#!/usr/bin/env python3
"""Offline fixture-based rehearsal tests for launch_monitor.py with a simulated clock."""

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("launch_monitor.py")
SHA_KNOWN_GOOD = "a" * 40
SHA_CANDIDATE = "b" * 40
SHA_REPAIR_1 = "c" * 40
SHA_REPAIR_2 = "d" * 40
SHA_REPAIR_3 = "e" * 40


def make_predeploy(
    *,
    data_compat_status: str = "compatible",
    data_compat_reason: str = "No irreversible migrations in candidate",
    has_new_migrations: bool = False,
    rollback_method: str = "workflow_rollback_dispatch",
    relies_on_startup_backup_only: bool = False,
    preserves_across_repairs: bool = True,
    verified_without_execution: bool = True,
    release_assets: list[str] | None = None,
    baseline_source: str = "amp_sentry_mcp",
    baseline_access: str = "verified",
) -> dict:
    return {
        "ticket": "ANNIE-242",
        "repository": "annie-mei/annie-mei",
        "affected_commands": ["ping", "anime"],
        "candidate": {
            "tag": "v3.12.0",
            "commit": SHA_CANDIDATE,
            "sentry_release": "annie-mei@3.12.0",
        },
        "known_good": {
            "tag": "v3.11.1",
            "commit": SHA_KNOWN_GOOD,
            "release_assets": ["annie-mei", "mei.jpg", "LICENSE"]
            if release_assets is None
            else release_assets,
        },
        "data_compatibility": {
            "status": data_compat_status,
            "has_new_migrations": has_new_migrations,
            "reason": data_compat_reason,
        },
        "rollback_path": {
            "method": rollback_method,
            "relies_on_startup_backup_only": relies_on_startup_backup_only,
            "preserves_across_repairs": preserves_across_repairs,
            "verified_without_execution": verified_without_execution,
        },
        "sentry_baseline": {
            "organization": "annie-mei",
            "project": "annie-mei",
            "source": baseline_source,
            "access_status": baseline_access,
            "captured_at": "2026-12-15T20:00:00Z",
            "window_minutes": 1440,
            "error_events": 0,
            "unresolved_issues": 0,
            "traffic_events": 12,
        },
    }


class LaunchMonitorTest(unittest.TestCase):
    def setUp(self) -> None:
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)
        self.state = self.root / "monitor-state.json"

    def tearDown(self) -> None:
        self.temp.cleanup()

    def run_cli(
        self,
        command: str,
        *,
        payload: dict | None = None,
        now: str,
        extra: list[str] | None = None,
    ) -> tuple[int, dict]:
        args = [
            sys.executable,
            str(SCRIPT),
            command,
            "--state",
            str(self.state),
            "--now",
            now,
        ]
        stdin_text = None
        if payload is not None:
            args += ["--input", "-"]
            stdin_text = json.dumps(payload)
        if extra:
            args += extra
        proc = subprocess.run(
            args,
            input=stdin_text,
            text=True,
            capture_output=True,
            check=False,
        )
        self.assertTrue(
            proc.stdout.strip(),
            f"Expected JSON stdout for {command}; stderr={proc.stderr}",
        )
        return proc.returncode, json.loads(proc.stdout)

    def test_healthy_30_minute_launch_rehearsal(self) -> None:
        code, init = self.run_cli(
            "init", payload=make_predeploy(), now="2026-12-15T20:00:00Z"
        )
        self.assertEqual(code, 0)
        self.assertEqual(init["predeploy_status"], "ready")
        self.assertTrue(init["safe_to_rollback"])
        self.assertIn("script", init["ownership"])
        self.assertIn("supervising_amp_thread", init["ownership"])

        # Push cache-warmer event on main must be ignored
        code, cache_ev = self.run_cli(
            "ingest-event",
            payload={
                "event_id": "evt-cache-1",
                "workflow": ".github/workflows/build-release.yml",
                "event_name": "push",
                "requested_ref": "main",
                "run_id": 100,
                "commit": SHA_CANDIDATE,
                "workflow_status": "completed",
                "conclusion": "success",
            },
            now="2026-12-15T20:01:00Z",
        )
        self.assertEqual(code, 0)
        self.assertEqual(cache_ev["disposition"], "ignored")

        # workflow_dispatch on main (non-tag) is also ignored
        code, non_tag = self.run_cli(
            "ingest-event",
            payload={
                "event_id": "evt-cache-2",
                "workflow": ".github/workflows/build-release.yml",
                "event_name": "workflow_dispatch",
                "requested_ref": "main",
                "run_id": 101,
                "commit": SHA_CANDIDATE,
                "workflow_status": "completed",
                "conclusion": "success",
            },
            now="2026-12-15T20:01:30Z",
        )
        self.assertEqual(code, 0)
        self.assertEqual(non_tag["disposition"], "ignored")

        # Real release deploy completes at 20:05:00Z -> 30m deadline is 20:35:00Z
        code, dep = self.run_cli(
            "ingest-event",
            payload={
                "event_id": "evt-deploy-1",
                "workflow": ".github/workflows/build-release.yml",
                "event_name": "workflow_dispatch",
                "requested_ref": "v3.12.0",
                "run_id": 200,
                "commit": SHA_CANDIDATE,
                "operation": "deploy",
                "workflow_status": "completed",
                "conclusion": "success",
                "deploy_job_conclusion": "success",
                "sentry_release_step": "success",
                "sentry_symbols_step": "success",
                "recovery_snapshot_retained": True,
                "started_at": "2026-12-15T20:02:00Z",
                "completed_at": "2026-12-15T20:05:00Z",
            },
            now="2026-12-15T20:05:05Z",
        )
        self.assertEqual(code, 0)
        self.assertEqual(dep["disposition"], "tracked")
        self.assertEqual(dep["observation_deadline_at"], "2026-12-15T20:35:00Z")

        # Record running revision + affected command smoke tests
        code, ver = self.run_cli(
            "record-verification",
            payload={
                "running_revision": {
                    "observed_tag": "v3.12.0",
                    "observed_version": "3.12.0",
                    "startup_ready": True,
                    "invocation_id": "inv-3120-aaa",
                },
                "smoke_tests": {
                    "auth_healthz_only": False,
                    "commands": [
                        {"name": "ping", "status": "passed"},
                        {"name": "anime", "status": "passed"},
                    ],
                },
            },
            now="2026-12-15T20:06:00Z",
        )
        self.assertEqual(code, 0)
        self.assertEqual(ver["overall_status"], "verified")

        # Mid-window observation at t+15m -> still observing_healthy
        code, obs_mid = self.run_cli(
            "observe",
            payload={
                "observation_id": "obs-15m",
                "observed_at": "2026-12-15T20:20:00Z",
                "source": "amp_sentry_mcp",
                "telemetry_status": "available",
                "sentry_release": "annie-mei@3.12.0",
                "error_events": 0,
                "new_issues": 0,
                "critical_errors": 0,
                "traffic_events": 9,
                "service_active": True,
            },
            now="2026-12-15T20:20:00Z",
        )
        self.assertEqual(code, 0)
        self.assertEqual(obs_mid["evaluation"]["verdict"], "observing_healthy")
        self.assertEqual(obs_mid["evaluation"]["remaining_seconds"], 900)

        # End-of-window observation at t+30m -> healthy
        code, obs_end = self.run_cli(
            "observe",
            payload={
                "observation_id": "obs-30m",
                "observed_at": "2026-12-15T20:35:00Z",
                "source": "amp_sentry_mcp",
                "telemetry_status": "available",
                "sentry_release": "annie-mei@3.12.0",
                "error_events": 0,
                "new_issues": 0,
                "critical_errors": 0,
                "traffic_events": 24,
                "service_active": True,
            },
            now="2026-12-15T20:35:00Z",
        )
        self.assertEqual(code, 0)
        self.assertEqual(obs_end["evaluation"]["verdict"], "healthy")
        self.assertEqual(obs_end["state_status"], "healthy")

    def test_duplicate_events_and_observations_are_deduplicated(self) -> None:
        self.run_cli("init", payload=make_predeploy(), now="2026-12-15T20:00:00Z")

        event = {
            "event_id": "evt-dup-1",
            "workflow": ".github/workflows/build-release.yml",
            "event_name": "workflow_dispatch",
            "requested_ref": "v3.12.0",
            "run_id": 205,
            "commit": SHA_CANDIDATE,
            "workflow_status": "completed",
            "conclusion": "success",
            "deploy_job_conclusion": "success",
            "completed_at": "2026-12-15T20:05:00Z",
        }
        code1, res1 = self.run_cli("ingest-event", payload=event, now="2026-12-15T20:05:01Z")
        self.assertEqual(code1, 0)
        self.assertEqual(res1["disposition"], "tracked")

        # Exact duplicate event_id
        code2, res2 = self.run_cli("ingest-event", payload=event, now="2026-12-15T20:05:02Z")
        self.assertEqual(code2, 0)
        self.assertEqual(res2["disposition"], "duplicate")

        # Different event_id delivering identical workflow state for same commit:run_id
        event_redelivered = {**event, "event_id": "evt-dup-2"}
        code3, res3 = self.run_cli(
            "ingest-event", payload=event_redelivered, now="2026-12-15T20:05:03Z"
        )
        self.assertEqual(code3, 0)
        self.assertEqual(res3["disposition"], "duplicate_state")

        # Duplicate observation_id is also ignored
        sample = {
            "observation_id": "obs-dup-1",
            "observed_at": "2026-12-15T20:10:00Z",
            "source": "amp_sentry_mcp",
            "telemetry_status": "available",
            "sentry_release": "annie-mei@3.12.0",
            "error_events": 0,
            "new_issues": 0,
            "traffic_events": 5,
        }
        self.run_cli("observe", payload=sample, now="2026-12-15T20:10:00Z")
        code4, res4 = self.run_cli("observe", payload=sample, now="2026-12-15T20:10:05Z")
        self.assertEqual(code4, 0)
        self.assertEqual(res4["disposition"], "duplicate")

        _, st = self.run_cli("status", now="2026-12-15T20:10:06Z")
        self.assertEqual(st["tracked_deployments"], 1)

    def test_missing_evidence_silence_healthz_only_and_upload_token_are_unverified_or_blocked(
        self,
    ) -> None:
        # Pre-deploy rejects assuming SENTRY_AUTH_TOKEN upload token has read permission
        # and rejects startup-only backup as a durable rollback path.
        code, blocked_init = self.run_cli(
            "init",
            payload=make_predeploy(
                baseline_source="SENTRY_AUTH_TOKEN",
                relies_on_startup_backup_only=True,
                rollback_method="startup_backup_only",
            ),
            now="2026-12-15T20:00:00Z",
        )
        self.assertEqual(code, 1)
        self.assertEqual(blocked_init["predeploy_status"], "blocked")
        self.assertFalse(blocked_init["safe_to_rollback"])
        self.assertTrue(any("upload token" in b for b in blocked_init["blockers"]))
        self.assertTrue(any("durable path" in b for b in blocked_init["blockers"]))

        # Reset with valid predeploy, then check auth /healthz-only smoke + zero traffic silence
        code, _ = self.run_cli("init", payload=make_predeploy(), now="2026-12-15T20:00:00Z")
        self.assertEqual(code, 0)

        self.run_cli(
            "ingest-event",
            payload={
                "event_id": "evt-miss-1",
                "workflow": ".github/workflows/build-release.yml",
                "event_name": "workflow_dispatch",
                "requested_ref": "v3.12.0",
                "run_id": 210,
                "commit": SHA_CANDIDATE,
                "workflow_status": "completed",
                "conclusion": "success",
                "deploy_job_conclusion": "success",
                "completed_at": "2026-12-15T20:05:00Z",
            },
            now="2026-12-15T20:05:00Z",
        )

        # Auth /healthz alone cannot satisfy bot readiness
        code, ver = self.run_cli(
            "record-verification",
            payload={
                "running_revision": {
                    "observed_tag": "v3.12.0",
                    "observed_version": "3.12.0",
                    "startup_ready": True,
                    "invocation_id": "inv-miss-1",
                },
                "smoke_tests": {
                    "auth_healthz_only": True,
                    "commands": [],
                },
            },
            now="2026-12-15T20:06:00Z",
        )
        self.assertEqual(code, 2)
        self.assertEqual(ver["overall_status"], "unverified")
        self.assertTrue(any("/healthz" in u for u in ver["unknowns"]))

        # Zero traffic and zero errors at 30 minutes is unverified, never healthy
        code, obs = self.run_cli(
            "observe",
            payload={
                "observation_id": "obs-silent-30m",
                "observed_at": "2026-12-15T20:35:00Z",
                "source": "amp_sentry_mcp",
                "telemetry_status": "available",
                "sentry_release": "annie-mei@3.12.0",
                "error_events": 0,
                "new_issues": 0,
                "traffic_events": 0,
                "service_active": True,
            },
            now="2026-12-15T20:35:00Z",
        )
        self.assertEqual(code, 2)
        self.assertEqual(obs["evaluation"]["verdict"], "unverified")
        self.assertEqual(obs["state_status"], "unverified")
        self.assertTrue(
            any("silence is unverified" in item for item in obs["evaluation"]["missing_evidence"])
        )

    def test_failed_release_two_bounded_repairs_then_safe_rollback_and_postmortem(self) -> None:
        self.run_cli("init", payload=make_predeploy(), now="2026-12-15T20:00:00Z")

        # Initial release v3.12.0 deploys cleanly at 20:05Z
        self.run_cli(
            "ingest-event",
            payload={
                "event_id": "evt-rel-1",
                "workflow": ".github/workflows/build-release.yml",
                "event_name": "workflow_dispatch",
                "requested_ref": "v3.12.0",
                "run_id": 300,
                "commit": SHA_CANDIDATE,
                "workflow_status": "completed",
                "conclusion": "success",
                "deploy_job_conclusion": "success",
                "completed_at": "2026-12-15T20:05:00Z",
            },
            now="2026-12-15T20:05:00Z",
        )
        self.run_cli(
            "record-verification",
            payload={
                "running_revision": {
                    "observed_tag": "v3.12.0",
                    "observed_version": "3.12.0",
                    "startup_ready": True,
                    "invocation_id": "inv-300",
                },
                "smoke_tests": {
                    "auth_healthz_only": False,
                    "commands": [
                        {"name": "ping", "status": "passed"},
                        {"name": "anime", "status": "passed"},
                    ],
                },
            },
            now="2026-12-15T20:06:00Z",
        )

        # Attributable regression at 20:10Z -> repair #1 authorized
        code, reg1 = self.run_cli(
            "observe",
            payload={
                "observation_id": "obs-reg-1",
                "observed_at": "2026-12-15T20:10:00Z",
                "source": "amp_sentry_mcp",
                "telemetry_status": "available",
                "sentry_release": "annie-mei@3.12.0",
                "error_events": 4,
                "new_issues": 1,
                "critical_errors": 1,
                "traffic_events": 15,
                "service_active": True,
                "attributable": True,
                "attribution_reason": "New panic in anime command deserialization introduced in v3.12.0",
            },
            now="2026-12-15T20:10:00Z",
        )
        self.assertEqual(code, 1)
        self.assertEqual(reg1["evaluation"]["recovery"]["decision"], "repair")
        self.assertEqual(reg1["evaluation"]["recovery"]["repair_number"], 1)
        self.assertEqual(reg1["alerts"][0]["owner_action"], "notify_owner_immediately")

        # Repair #1 redeploys at 20:25Z with preserve_recovery=true -> restarts 30m window to 20:55Z
        code, rep1 = self.run_cli(
            "ingest-event",
            payload={
                "event_id": "evt-rep-1",
                "workflow": ".github/workflows/build-release.yml",
                "event_name": "workflow_dispatch",
                "requested_ref": "v3.12.1",
                "run_id": 301,
                "commit": SHA_REPAIR_1,
                "is_repair": True,
                "preserve_recovery": True,
                "workflow_status": "completed",
                "conclusion": "success",
                "deploy_job_conclusion": "success",
                "completed_at": "2026-12-15T20:25:00Z",
            },
            now="2026-12-15T20:25:00Z",
        )
        self.assertEqual(code, 0)
        self.assertTrue(rep1["restarted_observation"])
        self.assertEqual(rep1["observation_deadline_at"], "2026-12-15T20:55:00Z")
        self.assertEqual(rep1["repairs_attempted"], 1)

        # Repair #1 still regresses at 20:30Z -> repair #2 authorized
        code, reg2 = self.run_cli(
            "observe",
            payload={
                "observation_id": "obs-reg-2",
                "observed_at": "2026-12-15T20:30:00Z",
                "source": "amp_sentry_mcp",
                "telemetry_status": "available",
                "sentry_release": "annie-mei@3.12.1",
                "error_events": 3,
                "new_issues": 1,
                "traffic_events": 8,
                "service_active": True,
                "attributable": True,
                "attribution_reason": "Secondary edge case in anime payload",
            },
            now="2026-12-15T20:30:00Z",
        )
        self.assertEqual(code, 1)
        self.assertEqual(reg2["evaluation"]["recovery"]["decision"], "repair")
        self.assertEqual(reg2["evaluation"]["recovery"]["repair_number"], 2)

        # Repair #2 redeploys at 20:45Z -> restarts window to 21:15Z
        code, rep2 = self.run_cli(
            "ingest-event",
            payload={
                "event_id": "evt-rep-2",
                "workflow": ".github/workflows/build-release.yml",
                "event_name": "workflow_dispatch",
                "requested_ref": "v3.12.2",
                "run_id": 302,
                "commit": SHA_REPAIR_2,
                "is_repair": True,
                "preserve_recovery": True,
                "workflow_status": "completed",
                "conclusion": "success",
                "deploy_job_conclusion": "success",
                "completed_at": "2026-12-15T20:45:00Z",
            },
            now="2026-12-15T20:45:00Z",
        )
        self.assertEqual(code, 0)
        self.assertEqual(rep2["repairs_attempted"], 2)
        self.assertEqual(rep2["observation_deadline_at"], "2026-12-15T21:15:00Z")

        # Repair #2 fails at 20:50Z -> repair cap reached -> authorized rollback to v3.11.1
        code, reg3 = self.run_cli(
            "observe",
            payload={
                "observation_id": "obs-reg-3",
                "observed_at": "2026-12-15T20:50:00Z",
                "source": "amp_sentry_mcp",
                "telemetry_status": "available",
                "sentry_release": "annie-mei@3.12.2",
                "error_events": 5,
                "new_issues": 1,
                "traffic_events": 10,
                "service_active": True,
                "attributable": True,
                "attribution_reason": "Regression persists after repair #2",
            },
            now="2026-12-15T20:50:00Z",
        )
        self.assertEqual(code, 1)
        self.assertEqual(reg3["evaluation"]["recovery"]["decision"], "rollback")
        self.assertEqual(
            reg3["evaluation"]["recovery"]["rollback_dispatch"]["inputs"]["ref"], "v3.11.1"
        )
        self.assertEqual(
            reg3["evaluation"]["recovery"]["rollback_dispatch"]["inputs"]["operation"],
            "rollback",
        )
        self.assertEqual(reg3["state_status"], "rollback_required")

        # Attempted 3rd repair must be refused
        code, rep3 = self.run_cli(
            "ingest-event",
            payload={
                "event_id": "evt-rep-3",
                "workflow": ".github/workflows/build-release.yml",
                "event_name": "workflow_dispatch",
                "requested_ref": "v3.12.3",
                "run_id": 303,
                "commit": SHA_REPAIR_3,
                "is_repair": True,
                "preserve_recovery": True,
                "workflow_status": "completed",
                "conclusion": "success",
                "deploy_job_conclusion": "success",
                "completed_at": "2026-12-15T20:52:00Z",
            },
            now="2026-12-15T20:52:00Z",
        )
        self.assertEqual(code, 1)
        self.assertEqual(rep3["disposition"], "rejected")

        # Safe rollback deploys v3.11.1 and verifies recovery
        code, rb = self.run_cli(
            "ingest-event",
            payload={
                "event_id": "evt-rb-1",
                "workflow": ".github/workflows/build-release.yml",
                "event_name": "workflow_dispatch",
                "requested_ref": "v3.11.1",
                "run_id": 304,
                "commit": SHA_KNOWN_GOOD,
                "operation": "rollback",
                "preserve_recovery": True,
                "workflow_status": "completed",
                "conclusion": "success",
                "deploy_job_conclusion": "success",
                "completed_at": "2026-12-15T20:58:00Z",
            },
            now="2026-12-15T20:58:00Z",
        )
        self.assertEqual(code, 0)
        self.assertEqual(rb["state_status"], "verifying_rollback")

        code, rb_ver = self.run_cli(
            "record-verification",
            payload={
                "running_revision": {
                    "observed_tag": "v3.11.1",
                    "observed_version": "3.11.1",
                    "startup_ready": True,
                    "invocation_id": "inv-rb-304",
                },
                "smoke_tests": {
                    "auth_healthz_only": False,
                    "commands": [
                        {"name": "ping", "status": "passed"},
                        {"name": "anime", "status": "passed"},
                    ],
                },
            },
            now="2026-12-15T20:59:00Z",
        )
        self.assertEqual(code, 0)
        self.assertEqual(rb_ver["state_status"], "rolled_back")

        # Record incident postmortem and single unassigned backlog follow-up
        postmortem_file = self.root / "postmortem.md"
        code, inc = self.run_cli(
            "record-incident",
            payload={
                "impact": "/anime failed for 40 minutes before rollback restored v3.11.1.",
                "root_cause_or_uncertainty": "Unhandled null field in upstream anime response.",
                "recovery_verification": "v3.11.1 active (inv-rb-304); ping and anime smoke checks passed.",
                "why_checks_missed": "Fixture suite omitted null-title anime payload.",
                "prevention_title": "Add null-title anime deserialization fixture to QA journeys",
                "prevention_summary": "Cover nullable title payloads in tests and QA journeys.",
            },
            now="2026-12-15T21:05:00Z",
            extra=["--postmortem-out", str(postmortem_file)],
        )
        self.assertEqual(code, 0)
        self.assertTrue(postmortem_file.exists())
        followup = inc["prevention_followup"]["linear_issue_payload"]
        self.assertEqual(followup["status"], "Backlog")
        self.assertIsNone(followup["assignee"])
        self.assertFalse(followup["assigned_to_factory"])
        self.assertEqual(inc["prevention_followup"]["max_followups_created"], 1)
        self.assertIn("## Why Checks Missed It", postmortem_file.read_text(encoding="utf-8"))

    def test_bot_down_triggers_immediate_rollback_or_escalates_when_unsafe(self) -> None:
        # Data-incompatible release -> bot down must escalate, never roll back automatically
        code, init = self.run_cli(
            "init",
            payload=make_predeploy(
                data_compat_status="incompatible",
                has_new_migrations=True,
                data_compat_reason="Irreversible column drop in 20261215_drop_legacy.up.sql",
            ),
            now="2026-12-15T20:00:00Z",
        )
        self.assertEqual(code, 1)
        self.assertFalse(init["safe_to_rollback"])

        self.run_cli(
            "ingest-event",
            payload={
                "event_id": "evt-unsafe-1",
                "workflow": ".github/workflows/build-release.yml",
                "event_name": "workflow_dispatch",
                "requested_ref": "v3.12.0",
                "run_id": 400,
                "commit": SHA_CANDIDATE,
                "workflow_status": "completed",
                "conclusion": "success",
                "deploy_job_conclusion": "success",
                "completed_at": "2026-12-15T20:05:00Z",
            },
            now="2026-12-15T20:05:00Z",
        )

        code, obs = self.run_cli(
            "observe",
            payload={
                "observation_id": "obs-down-1",
                "observed_at": "2026-12-15T20:08:00Z",
                "source": "amp_sentry_mcp",
                "telemetry_status": "available",
                "sentry_release": "annie-mei@3.12.0",
                "error_events": 10,
                "new_issues": 2,
                "critical_errors": 2,
                "traffic_events": 10,
                "bot_down": True,
                "service_active": False,
                "attributable": True,
                "attribution_reason": "Bot crashed after migration",
            },
            now="2026-12-15T20:08:00Z",
        )
        self.assertEqual(code, 1)
        self.assertEqual(obs["evaluation"]["recovery"]["decision"], "escalate_unsafe_rollback")
        self.assertIsNone(obs["evaluation"]["recovery"]["rollback_dispatch"])
        self.assertEqual(obs["state_status"], "escalated")

        # Data-compatible release -> bot down triggers immediate rollback even before repair #1
        self.run_cli("init", payload=make_predeploy(), now="2026-12-15T21:00:00Z")
        self.run_cli(
            "ingest-event",
            payload={
                "event_id": "evt-safe-down-1",
                "workflow": ".github/workflows/build-release.yml",
                "event_name": "workflow_dispatch",
                "requested_ref": "v3.12.0",
                "run_id": 401,
                "commit": SHA_CANDIDATE,
                "workflow_status": "completed",
                "conclusion": "success",
                "deploy_job_conclusion": "success",
                "completed_at": "2026-12-15T21:05:00Z",
            },
            now="2026-12-15T21:05:00Z",
        )
        code, safe_obs = self.run_cli(
            "observe",
            payload={
                "observation_id": "obs-safe-down-1",
                "observed_at": "2026-12-15T21:07:00Z",
                "source": "amp_sentry_mcp",
                "telemetry_status": "available",
                "sentry_release": "annie-mei@3.12.0",
                "error_events": 1,
                "new_issues": 1,
                "traffic_events": 2,
                "bot_down": True,
                "service_active": False,
                "attributable": True,
                "attribution_reason": "Fatal runtime crash loop",
            },
            now="2026-12-15T21:07:00Z",
        )
        self.assertEqual(code, 1)
        self.assertEqual(safe_obs["evaluation"]["recovery"]["decision"], "rollback")
        self.assertEqual(safe_obs["state_status"], "rollback_required")

    def test_running_revision_mismatch_and_sentry_release_step_failure(self) -> None:
        self.run_cli("init", payload=make_predeploy(), now="2026-12-15T20:00:00Z")
        code, dep = self.run_cli(
            "ingest-event",
            payload={
                "event_id": "evt-sentry-fail-1",
                "workflow": ".github/workflows/build-release.yml",
                "event_name": "workflow_dispatch",
                "requested_ref": "v3.12.0",
                "run_id": 450,
                "commit": SHA_CANDIDATE,
                "workflow_status": "completed",
                "conclusion": "success",
                "deploy_job_conclusion": "success",
                "sentry_release_step": "failure",
                "completed_at": "2026-12-15T20:05:00Z",
            },
            now="2026-12-15T20:05:00Z",
        )
        self.assertEqual(code, 0)
        self.assertEqual(dep["alerts"][0]["code"], "sentry_release_step_failed")

        # Running revision tag mismatch fails verification immediately
        code, bad_ver = self.run_cli(
            "record-verification",
            payload={
                "running_revision": {
                    "observed_tag": "v3.11.1",
                    "observed_version": "3.11.1",
                    "startup_ready": True,
                    "invocation_id": "inv-stale",
                },
                "smoke_tests": {
                    "auth_healthz_only": False,
                    "commands": [
                        {"name": "ping", "status": "passed"},
                        {"name": "anime", "status": "passed"},
                    ],
                },
            },
            now="2026-12-15T20:06:00Z",
        )
        self.assertEqual(code, 1)
        self.assertEqual(bad_ver["overall_status"], "failed")
        self.assertEqual(bad_ver["state_status"], "regression_detected")

        # Even if verification passes, failed Sentry release step keeps 30m observation unverified
        code, ok_ver = self.run_cli(
            "record-verification",
            payload={
                "running_revision": {
                    "observed_tag": "v3.12.0",
                    "observed_version": "3.12.0",
                    "startup_ready": True,
                    "invocation_id": "inv-450",
                },
                "smoke_tests": {
                    "auth_healthz_only": False,
                    "commands": [
                        {"name": "ping", "status": "passed"},
                        {"name": "anime", "status": "passed"},
                    ],
                },
            },
            now="2026-12-15T20:07:00Z",
        )
        self.assertEqual(code, 0)
        code, obs = self.run_cli(
            "observe",
            payload={
                "observation_id": "obs-sentry-step-fail",
                "observed_at": "2026-12-15T20:35:00Z",
                "source": "amp_sentry_mcp",
                "telemetry_status": "available",
                "sentry_release": "annie-mei@3.12.0",
                "error_events": 0,
                "new_issues": 0,
                "traffic_events": 15,
                "service_active": True,
            },
            now="2026-12-15T20:35:00Z",
        )
        self.assertEqual(code, 2)
        self.assertEqual(obs["evaluation"]["verdict"], "unverified")
        self.assertTrue(
            any("Sentry release step failed" in m for m in obs["evaluation"]["missing_evidence"])
        )

    def test_repair_requires_preserve_recovery_and_observation_rejects_backdated_clock(self) -> None:
        self.run_cli("init", payload=make_predeploy(), now="2026-12-15T20:00:00Z")
        self.run_cli(
            "ingest-event",
            payload={
                "event_id": "evt-base-1",
                "workflow": ".github/workflows/build-release.yml",
                "event_name": "workflow_dispatch",
                "requested_ref": "v3.12.0",
                "run_id": 460,
                "commit": SHA_CANDIDATE,
                "workflow_status": "completed",
                "conclusion": "success",
                "deploy_job_conclusion": "success",
                "completed_at": "2026-12-15T20:05:00Z",
            },
            now="2026-12-15T20:05:00Z",
        )

        # Backdated observation before deployment completed_at must fail closed
        code, bad_obs = self.run_cli(
            "observe",
            payload={
                "observation_id": "obs-early",
                "observed_at": "2026-12-15T20:04:00Z",
                "source": "amp_sentry_mcp",
                "telemetry_status": "available",
                "sentry_release": "annie-mei@3.12.0",
                "error_events": 0,
                "new_issues": 0,
                "traffic_events": 5,
            },
            now="2026-12-15T20:04:00Z",
        )
        self.assertEqual(code, 1)
        self.assertIn("precedes deployment observation start", bad_obs["error"])

        # Repair deploy without preserve_recovery=true is rejected
        code, bad_rep = self.run_cli(
            "ingest-event",
            payload={
                "event_id": "evt-bad-rep",
                "workflow": ".github/workflows/build-release.yml",
                "event_name": "workflow_dispatch",
                "requested_ref": "v3.12.1",
                "run_id": 461,
                "commit": SHA_REPAIR_1,
                "is_repair": True,
                "preserve_recovery": False,
                "workflow_status": "completed",
                "conclusion": "success",
                "deploy_job_conclusion": "success",
                "completed_at": "2026-12-15T20:15:00Z",
            },
            now="2026-12-15T20:15:00Z",
        )
        self.assertEqual(code, 1)
        self.assertIn("preserve_recovery=true", bad_rep["error"])

    def test_non_attributable_regression_escalates_without_automatic_repair(self) -> None:
        self.run_cli("init", payload=make_predeploy(), now="2026-12-15T20:00:00Z")
        self.run_cli(
            "ingest-event",
            payload={
                "event_id": "evt-nonattr-1",
                "workflow": ".github/workflows/build-release.yml",
                "event_name": "workflow_dispatch",
                "requested_ref": "v3.12.0",
                "run_id": 500,
                "commit": SHA_CANDIDATE,
                "workflow_status": "completed",
                "conclusion": "success",
                "deploy_job_conclusion": "success",
                "completed_at": "2026-12-15T20:05:00Z",
            },
            now="2026-12-15T20:05:00Z",
        )

        code, obs = self.run_cli(
            "observe",
            payload={
                "observation_id": "obs-nonattr-1",
                "observed_at": "2026-12-15T20:12:00Z",
                "source": "amp_sentry_mcp",
                "telemetry_status": "available",
                "sentry_release": "annie-mei@3.12.0",
                "error_events": 5,
                "new_issues": 1,
                "traffic_events": 20,
                "service_active": True,
                "attributable": False,
                "attribution_reason": "AniList global 503 outage affecting older releases too",
            },
            now="2026-12-15T20:12:00Z",
        )
        self.assertEqual(code, 1)
        self.assertEqual(obs["evaluation"]["recovery"]["decision"], "escalate_non_attributable")
        self.assertEqual(obs["state_status"], "escalated")

    def test_failed_release_workflow_records_critical_alert(self) -> None:
        self.run_cli("init", payload=make_predeploy(), now="2026-12-15T20:00:00Z")
        code, res = self.run_cli(
            "ingest-event",
            payload={
                "event_id": "evt-fail-1",
                "workflow": ".github/workflows/build-release.yml",
                "event_name": "workflow_dispatch",
                "requested_ref": "v3.12.0",
                "run_id": 600,
                "commit": SHA_CANDIDATE,
                "workflow_status": "completed",
                "conclusion": "failure",
                "deploy_job_conclusion": "failure",
                "completed_at": "2026-12-15T20:06:00Z",
            },
            now="2026-12-15T20:06:00Z",
        )
        self.assertEqual(code, 0)
        self.assertEqual(res["state_status"], "deploy_failed")
        self.assertEqual(res["alerts"][0]["code"], "release_deploy_failed")


if __name__ == "__main__":
    unittest.main()
