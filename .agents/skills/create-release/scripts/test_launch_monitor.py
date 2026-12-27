#!/usr/bin/env python3
"""Offline fixture and simulated-clock rehearsal tests for launch_monitor.py."""

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("launch_monitor.py")
SHA_KG = "a" * 40
SHA_CAND = "b" * 40
SHA_REP1 = "c" * 40
SHA_REP2 = "d" * 40
SHA_REP3 = "e" * 40
BIN_SHA256 = "1" * 64
IMG_SHA256 = "2" * 64
INVOCATION_ID = "3" * 32


def predeploy(
    *,
    compat_status: str = "compatible",
    compat_reason: str = "No irreversible migrations",
    rollback_method: str = "github_release_assets",
    startup_backup_only: bool = False,
    verified_without_exec: bool = True,
    bin_sha: str | None = BIN_SHA256,
    img_sha: str | None = IMG_SHA256,
    baseline: dict | None = None,
    omit_baseline: bool = False,
) -> dict:
    doc = {
        "ticket": "ANNIE-242",
        "repository": "annie-mei/annie-mei",
        "affected_commands": ["ping", "anime"],
        "candidate": {"tag": "v3.12.0", "commit": SHA_CAND, "sentry_release": "annie-mei@3.12.0"},
        "known_good": {
            "tag": "v3.11.1",
            "commit": SHA_KG,
            "assets": {k: v for k, v in (("annie-mei", bin_sha), ("mei.jpg", img_sha)) if v is not None},
        },
        "data_compatibility": {"status": compat_status, "reason": compat_reason},
        "rollback_path": {
            "method": rollback_method,
            "relies_on_startup_backup_only": startup_backup_only,
            "verified_without_execution": verified_without_exec,
        },
    }
    if not omit_baseline:
        doc["sentry_baseline"] = baseline or {
            "organization": "annie-mei",
            "project": "annie-mei",
            "source": "amp_sentry_mcp",
            "access_status": "verified",
            "captured_at": "2026-12-15T20:00:00Z",
            "window_minutes": 1440,
            "error_events": 0,
            "unresolved_issues": 0,
            "traffic_events": 480,
        }
    return doc


def wf_event(
    event_id: str,
    *,
    run_id: int,
    commit: str,
    ref: str,
    event_name: str = "workflow_dispatch",
    operation: str = "deploy",
    status: str = "completed",
    conclusion: str | None = "success",
    deploy_job: str | None = "success",
    started_at: str = "2026-12-15T20:02:00Z",
    completed_at: str | None = "2026-12-15T20:05:00Z",
    **extra,
) -> dict:
    return {
        "event_id": event_id,
        "workflow": ".github/workflows/build-release.yml",
        "event_name": event_name,
        "requested_ref": ref,
        "run_id": run_id,
        "commit": commit,
        "operation": operation,
        "workflow_status": status,
        "conclusion": conclusion,
        "deploy_job_conclusion": deploy_job,
        "started_at": started_at,
        "completed_at": completed_at,
        **extra,
    }


def verification(tag: str, invocation_id: str = "inv-1", *, healthz_only: bool = False, commands: list | None = None) -> dict:
    return {
        "running_revision": {"observed_tag": tag, "observed_version": tag[1:], "startup_ready": True, "invocation_id": invocation_id},
        "smoke_tests": {
            "auth_healthz_only": healthz_only,
            "commands": [{"name": "ping", "status": "passed"}, {"name": "anime", "status": "passed"}] if commands is None else commands,
        },
    }


def obs_sample(
    obs_id: str,
    *,
    observed_at: str,
    window_start: str,
    window_end: str,
    release: str = "annie-mei@3.12.0",
    errors: int = 0,
    new_issues: int = 0,
    traffic: int = 10,
    **extra,
) -> dict:
    return {
        "observation_id": obs_id,
        "observed_at": observed_at,
        "window_start": window_start,
        "window_end": window_end,
        "source": "amp_sentry_mcp",
        "telemetry_status": "available",
        "sentry_release": release,
        "error_events": errors,
        "new_issues": new_issues,
        "traffic_events": traffic,
        "service_active": True,
        **extra,
    }


def automated_verification() -> dict:
    rev = {"observed_tag": "v3.12.0", "observed_version": "3.12.0", "observed_commit": SHA_CAND,
           "startup_ready": True, "invocation_id": INVOCATION_ID}
    return {
        "running_revision": rev,
        "release_probe": {"tag": "v3.12.0", "version": "3.12.0", "commit": SHA_CAND,
                          "run_id": 200, "invocation_id": INVOCATION_ID, "binary_sha256": BIN_SHA256,
                          "captured_at": "2026-12-15T20:04:50Z", "gateway_ready": True, "registration": "passed",
                          "results": {"anime": "passed", "manga": "passed", "character": "passed"}},
        "qa": {"commit": SHA_CAND, "run_id": 191, "workflow": "qa.yml", "conclusion": "success"},
    }


def closeout_sample() -> dict:
    return obs_sample("obs", observed_at="2026-12-15T20:36:05Z", window_start="2026-12-15T20:05:00Z",
                      window_end="2026-12-15T20:35:00Z", traffic_kind="organic_discord_commands",
                      running_service={"source": "bot-telemetry.yml", "captured_at": "2026-12-15T20:36:00Z",
                                       "active": True, "invocation_id": INVOCATION_ID, "binary_sha256": BIN_SHA256},
                      organic_delivery={"source": "amp_sentry_mcp", "release": "annie-mei@3.12.0", "invocation_id": INVOCATION_ID,
                                        "window_start": "2026-12-15T20:02:00Z", "window_end": "2026-12-15T20:35:00Z", "counts": {}})


class LaunchMonitorTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.state = Path(self.tmp.name) / "state.json"

    def tearDown(self) -> None:
        self.tmp.cleanup()

    def cli(self, cmd: str, *, payload: dict | None = None, now: str, extra: list[str] | None = None) -> tuple[int, dict]:
        argv = [sys.executable, str(SCRIPT), cmd, "--state", str(self.state), "--now", now]
        text = None
        if payload is not None:
            argv += ["--input", "-"]
            text = json.dumps(payload)
        if extra:
            argv += extra
        proc = subprocess.run(argv, input=text, text=True, capture_output=True, check=False)
        self.assertTrue(proc.stdout.strip(), f"Empty stdout for {cmd}; stderr={proc.stderr}")
        return proc.returncode, json.loads(proc.stdout)

    def start_verified_launch(self, *, init_payload: dict | None = None) -> None:
        self.cli("init", payload=init_payload or predeploy(), now="2026-12-15T20:00:00Z")
        code, _ = self.cli("ingest-event", payload=wf_event("ev-1", run_id=200, commit=SHA_CAND, ref="v3.12.0"), now="2026-12-15T20:05:00Z")
        self.assertEqual(code, 0)
        code, _ = self.cli("record-verification", payload=verification("v3.12.0"), now="2026-12-15T20:06:00Z")
        self.assertEqual(code, 0)

    def start_probe_launch(self, mode: str = "automated_backend") -> None:
        spec = {**predeploy(), "affected_commands": ["anime", "character"], "smoke_mode": mode}
        spec["sentry_baseline"]["traffic_kind"] = "organic_discord_commands"
        self.assertEqual(self.cli("init", payload=spec, now="2026-12-15T20:00:00Z")[0], 0)
        event = wf_event("deploy", run_id=200, commit=SHA_CAND, ref="v3.12.0")
        self.assertEqual(self.cli("ingest-event", payload=event, now="2026-12-15T20:05:00Z")[0], 0)

    def test_probe_requires_complete_revision_bound_evidence(self) -> None:
        now = "2026-12-15T20:06:00Z"
        for key, value, code in [
            ("commit", SHA_KG, 1), ("invocation_id", "9" * 32, 1), ("run_id", 999, 1),
            ("captured_at", "2026-12-15T20:01:59Z", 1), ("gateway_ready", False, 2),
            ("results", {"anime": "passed", "character": "passed"}, 2),
            ("results", {"manga": "mismatched"}, 1),
        ]:
            with self.subTest(key=key):
                self.start_probe_launch()
                payload = automated_verification()
                payload["release_probe"][key] = value
                self.assertEqual(self.cli("record-verification", payload=payload, now=now)[0], code)
        self.start_probe_launch()
        payload = automated_verification()
        payload["qa"]["commit"] = SHA_KG
        self.assertEqual(self.cli("record-verification", payload=payload, now=now)[0], 2)
        payload = automated_verification()
        payload["release_probe"]["captured_at"] = "2026-12-15T20:04:30Z"
        code, report = self.cli("record-verification", payload=payload, now=now)
        self.assertEqual(code, 1)
        self.assertIn("Cannot replace", report["error"])
        payload = automated_verification()
        self.assertEqual(self.cli("record-verification", payload=payload, now=now)[0], 0)
        code, report = self.cli("record-verification", payload=payload, now=now)
        self.assertEqual(code, 1)
        self.assertIn("Duplicate", report["error"])

    def test_probe_does_not_replace_client_checks_or_attribute_upstream_errors(self) -> None:
        self.start_probe_launch("client")  # UI change to a covered command still needs a client check.
        self.assertEqual(self.cli("record-verification", payload=automated_verification(), now="2026-12-15T20:06:00Z")[0], 2)
        spec = {**predeploy(), "smoke_mode": "automated_backend"}  # /ping is not covered.
        self.assertEqual(self.cli("init", payload=spec, now="2026-12-15T20:00:00Z")[0], 1)
        for registration, status, expected in [("failed", "passed", 1), ("passed", "mismatched", 1), ("passed", "unverified", 2)]:
            with self.subTest(registration=registration, status=status):
                self.start_probe_launch()
                payload = automated_verification()
                payload["release_probe"]["registration"] = registration
                payload["release_probe"]["results"]["manga"] = status
                code, report = self.cli("record-verification", payload=payload, now="2026-12-15T20:06:00Z")
                self.assertEqual(code, expected, report)
                if expected == 2:
                    self.assertEqual(report["state_status"], "observing", report)

    def test_improper_running_revision_is_sticky_only_with_attributable_evidence(self) -> None:
        now = "2026-12-15T20:06:00Z"
        for field, wrong in [("observed_tag", "v3.11.4"), ("observed_version", "3.11.4"), ("observed_commit", SHA_KG)]:
            with self.subTest(field=field):
                self.start_probe_launch()
                payload = automated_verification()
                payload["running_revision"][field] = wrong
                for bad_probe in [{"run_id": 999}, {"results": "not a verdict map"}]:
                    code, report = self.cli("record-verification", now=now, payload={**payload, "release_probe": {**payload["release_probe"], **bad_probe}})
                    self.assertEqual(code, 1)
                    self.assertIn("error", report)
                missing_probe = {"running_revision": payload["running_revision"]}
                code, report = self.cli("record-verification", now=now, payload=missing_probe)
                self.assertEqual((code, report["running_revision_status"], report["alerts"]), (2, "unknown", []))
                code, report = self.cli("record-verification", now=now, payload=payload)
                self.assertEqual((code, report["running_revision_status"]), (1, "failed"))
                self.assertEqual(report["alerts"][0]["code"], "verification_failed")
                self.assertEqual(self.cli("record-verification", now=now, payload=automated_verification())[0], 0)
                sample = closeout_sample()
                code, report = self.cli("observe", payload=sample, now=sample["observed_at"])
                self.assertEqual((code, report["evaluation"]["verdict"]), (1, "regression"))

    def test_client_checks_do_not_override_matching_delivery_failures(self) -> None:
        now = "2026-12-15T20:06:00Z"
        manual = verification("v3.12.0", INVOCATION_ID, commands=[
            {"name": "anime", "status": "passed"}, {"name": "character", "status": "passed"},
        ])
        sample = closeout_sample()
        evidence = sample.pop("organic_delivery")
        sampled = sample["observed_at"]
        evidence["counts"] = {"anime": {"ack": {"accepted": 1}, "reply": {"rejected": 1}}}
        other_invocation = {**evidence, "invocation_id": "4" * 32}
        for requires_delivery in (False, True):
            with self.subTest(requires_delivery=requires_delivery):
                self.start_probe_launch("client")
                if requires_delivery:
                    manual["running_revision"]["organic_delivery_supported"] = True
                self.assertEqual(self.cli("record-verification", now=now, payload=manual)[0], 0)
                self.assertEqual(self.cli("observe", now=sampled, payload=sample)[0], 2 if requires_delivery else 0)
                code, report = self.cli("observe", now=sampled, payload={**sample, "observation_id": "other", "organic_delivery": other_invocation})
                self.assertEqual((code, report["evaluation"]["verdict"]), (2, "unverified"))
                code, report = self.cli("observe", now=sampled, payload={**sample, "observation_id": "rejected", "organic_delivery": evidence})
                self.assertEqual((code, report["evaluation"]["verdict"]), (1, "regression"))
                self.assertEqual(report["evaluation"]["organic_delivery"]["anime"]["reply"], "failed")

    def test_automatic_smoke_separates_health_from_live_delivery(self) -> None:
        self.start_probe_launch()
        self.assertEqual(self.cli("record-verification", payload=automated_verification(), now="2026-12-15T20:06:00Z")[0], 0)
        sample = closeout_sample()
        sampled = sample["observed_at"]
        for i, (override, expected) in enumerate([
            ({"telemetry_status": "unavailable"}, 2), ({"traffic_events": 0}, 2), ({"traffic_kind": "all_logs"}, 2),
            ({"running_service": None}, 2), ({}, 0),
        ]):
            code, report = self.cli("observe", payload={**sample, **override, "observation_id": f"obs-{i}"}, now=sampled)
            self.assertEqual(code, expected, report)
        self.assertEqual(report["evaluation"]["organic_delivery"]["anime"], {"ack": "unverified", "reply": "unverified"})
        sample["organic_delivery"]["counts"] = {"anime": {"ack": {"accepted": 2}, "reply": {"expected": 1}}}
        code, report = self.cli("observe", payload={**sample, "observation_id": "obs-missing-reply"}, now=sampled)
        self.assertEqual((code, report["evaluation"]["verdict"]), (2, "unverified"))
        self.assertTrue(any("counts do not agree" in reason for reason in report["evaluation"]["missing_evidence"]))
        # A second in-window acknowledgement replied one second after the deadline.
        sample["organic_delivery"]["counts"]["anime"]["reply"]["expected"] = 2
        for query_end, expected in [("2026-12-15T20:36:01Z", 2), ("2026-12-15T20:35:02Z", 0)]:
            with self.subTest(query_end=query_end):
                sample["organic_delivery"]["queried_through"] = query_end
                code, report = self.cli("observe", payload={**sample, "observation_id": query_end}, now=sampled)
                self.assertEqual(code, expected, report)
        self.assertEqual(report["evaluation"]["covered_intervals"], [[sample["window_start"], sample["window_end"]]])
        sample["organic_delivery"]["counts"] = {"anime": {"ack": {"accepted": 2}, "reply": {"expected": 1, "rejected": 1}}}
        code, report = self.cli("observe", payload=sample, now=sampled)
        self.assertEqual((code, report["evaluation"]["verdict"]), (1, "regression"))
        self.assertEqual(report["evaluation"]["organic_delivery"]["anime"]["ack"], "observed")
        self.assertEqual(report["evaluation"]["organic_delivery"]["anime"]["reply"], "failed")
        self.assertEqual(report["evaluation"]["recovery"]["decision"], "investigate_attribution")

    def test_metadata_repair_requires_independent_pinned_readback(self) -> None:
        self.cli("init", payload=predeploy(), now="2026-12-15T20:00:00Z")
        now = "2026-12-15T20:40:00Z"
        for step in ("failure", "success"):
            event = wf_event(step, run_id=200, commit=SHA_CAND, ref="v3.12.0", sentry_release_step=step)
            del event["started_at"]  # Completion arrived after finalization.
            self.assertEqual(self.cli("ingest-event", payload=event, now=now)[0], 0)
        self.cli("record-verification", payload=verification("v3.12.0"), now=now)
        metadata = {"organization": "annie-mei", "project": "annie-mei", "version": "annie-mei@3.12.0",
                    "last_commit": SHA_CAND, "date_released": "2026-12-15T20:39:00Z"}
        for i, evidence in enumerate([None, {**metadata, "last_commit": SHA_KG},
                                      {**metadata, "date_released": "2026-12-15T19:59:00Z"},
                                      {**metadata, "date_released": None}, metadata]):
            sample = obs_sample(str(i), observed_at=now, window_start="2026-12-15T20:05:00Z",
                                window_end="2026-12-15T20:35:00Z", sentry_metadata=evidence)
            code, result = self.cli("observe", payload=sample, now=now)
            expected = (0, "healthy") if evidence == metadata else (2, "unverified")
            self.assertEqual((code, result["state_status"]), expected, result)
        self.assertEqual(result["evaluation"]["sentry_metadata"], metadata)

    def test_future_sample_cannot_close_the_window(self) -> None:
        self.start_verified_launch()
        sample = obs_sample("early", observed_at="2026-12-15T20:35:00Z",
                            window_start="2026-12-15T20:05:00Z", window_end="2026-12-15T20:35:00Z")
        code, result = self.cli("observe", payload=sample, now="2026-12-15T20:06:00Z")
        self.assertEqual(code, 1, result)
        self.assertIn("future", result["error"])

    def test_unknown_attribution_cannot_authorize_a_repair(self) -> None:
        self.start_verified_launch()
        now = "2026-12-15T20:10:00Z"
        sample = obs_sample("uncertain", observed_at=now, window_start="2026-12-15T20:05:00Z",
                            window_end=now, new_issues=1, attributable=None)
        _, report = self.cli("observe", payload=sample, now=now)
        self.assertEqual(report["evaluation"]["recovery"]["decision"], "investigate_attribution")
        repair = {"tag": "v3.12.1", "commit": SHA_REP1, "data_compatibility": {"status": "compatible"}}
        code, result = self.cli("plan-repair", payload=repair, now=now)
        self.assertEqual(code, 1, result)
        self.assertEqual(json.loads(self.state.read_text())["repairs_attempted"], 0)

    def test_healthy_full_window_and_cache_builds_ignored(self) -> None:
        code, init = self.cli("init", payload=predeploy(), now="2026-12-15T20:00:00Z")
        self.assertEqual(code, 0)
        self.assertTrue(init["safe_to_rollback"])
        self.assertIn(BIN_SHA256, init["rollback_dispatch"]["command"])

        # Push cache-warmer and non-tag dispatch are ignored.
        for eid, evn, ref in (("c1", "push", "main"), ("c2", "workflow_dispatch", "main")):
            code, res = self.cli("ingest-event", payload=wf_event(eid, run_id=99, commit=SHA_CAND, ref=ref, event_name=evn), now="2026-12-15T20:01:00Z")
            self.assertEqual((code, res["disposition"]), (0, "ignored"))

        # Track pinned initial deploy, then verify revision + smoke tests.
        code, dep = self.cli("ingest-event", payload=wf_event("ev-1", run_id=200, commit=SHA_CAND, ref="v3.12.0"), now="2026-12-15T20:05:00Z")
        self.assertEqual((code, dep["observation_deadline_at"]), (0, "2026-12-15T20:35:00Z"))
        self.cli("record-verification", payload=verification("v3.12.0"), now="2026-12-15T20:06:00Z")

        # Two contiguous 15m samples covering [20:05, 20:20] and [20:20, 20:35] establish full 30m health.
        code, mid = self.cli("observe", payload=obs_sample("o1", observed_at="2026-12-15T20:20:00Z", window_start="2026-12-15T20:05:00Z", window_end="2026-12-15T20:20:00Z", traffic=6), now="2026-12-15T20:20:00Z")
        self.assertEqual((code, mid["evaluation"]["verdict"]), (0, "observing_healthy"))
        # This longer prefix overlaps the tail and must not displace the usable 15-minute prefix.
        overlap = obs_sample("overlap", observed_at="2026-12-15T20:25:00Z", window_start="2026-12-15T20:05:00Z",
                             window_end="2026-12-15T20:25:00Z", traffic=8)
        self.cli("observe", payload=overlap, now=overlap["observed_at"])
        code, end = self.cli("observe", payload=obs_sample("o2", observed_at="2026-12-15T20:35:00Z", window_start="2026-12-15T20:20:00Z", window_end="2026-12-15T20:35:00Z", traffic=6), now="2026-12-15T20:35:00Z")
        self.assertEqual((code, end["evaluation"]["verdict"], end["state_status"]), (0, "healthy", "healthy"))
        self.assertEqual(end["evaluation"]["traffic_comparison"]["observed_events"], 12)

    def test_cumulative_query_replaces_split_counts(self) -> None:
        self.start_verified_launch()
        start, mid, end = (f"2026-12-15T20:{m}:00Z" for m in ("05", "20", "35"))
        for oid, until, count in [("half", mid, 5), ("full", end, 0), ("refresh", end, 10), ("tail", end, 5)]:
            sample = obs_sample(oid, observed_at=until, window_start=mid if oid == "tail" else start,
                                window_end=until, traffic=count)
            _, report = self.cli("observe", payload=sample, now=until)
            self.assertEqual(report["evaluation"]["traffic_comparison"]["observed_events"], 10 if oid == "tail" else count)
        self.assertEqual(report["state_status"], "healthy")

    def test_split_samples_use_total_errors_and_traffic(self) -> None:
        for errors, first, last, issue in ((0, 0, 1, "Traffic collapse"), (2, 10, 1, "error spike")):
            with self.subTest(issue=issue):
                spec = predeploy()
                spec["sentry_baseline"]["error_events"] = 48
                self.start_verified_launch(init_payload=spec)
                start, split, end = (f"2026-12-15T20:{m}:00Z" for m in ("05", "34", "35"))
                for a, b, traffic in [(start, split, first), (split, end, last)]:
                    sample = obs_sample(b, observed_at=b, window_start=a, window_end=b,
                                        traffic=traffic, errors=errors)
                    _, report = self.cli("observe", payload=sample, now=b)
                self.assertIn(issue, str(report["evaluation"]["issues"]))

    def test_lone_point_sample_at_minute_30_and_missing_evidence_stay_unverified(self) -> None:
        # Reject upload-token read assumption, undated baseline, missing digest, and startup-only backup.
        bad = predeploy(startup_backup_only=True, rollback_method="startup_backup_only", bin_sha="bad", baseline={"organization": "annie-mei", "project": "annie-mei", "source": "SENTRY_AUTH_TOKEN", "access_status": "verified", "window_minutes": 1440, "error_events": 0, "unresolved_issues": 0, "traffic_events": 10})
        code, res = self.cli("init", payload=bad, now="2026-12-15T20:00:00Z")
        self.assertEqual((code, res["predeploy_status"]), (1, "blocked"))
        self.assertTrue(any("captured_at" in b for b in res["blockers"]))
        self.assertTrue(any("upload token" in b for b in res["blockers"]))

        # Missing baseline at init must never yield healthy at observe.
        self.start_verified_launch(init_payload=predeploy(omit_baseline=True))
        code, res = self.cli("observe", payload=obs_sample("o-nobase", observed_at="2026-12-15T20:35:00Z", window_start="2026-12-15T20:05:00Z", window_end="2026-12-15T20:35:00Z"), now="2026-12-15T20:35:00Z")
        self.assertEqual((code, res["evaluation"]["verdict"]), (2, "unverified"))

        # Valid baseline: lone 1-minute sample at minute 30 is unverified (missing [20:05, 20:34]).
        self.start_verified_launch()
        code, res = self.cli("observe", payload=obs_sample("o-pt", observed_at="2026-12-15T20:35:00Z", window_start="2026-12-15T20:34:00Z", window_end="2026-12-15T20:35:00Z", traffic=2), now="2026-12-15T20:35:00Z")
        self.assertEqual((code, res["evaluation"]["verdict"]), (2, "unverified"))
        self.assertTrue(any("full 30-minute" in m for m in res["evaluation"]["missing_evidence"]))

        # Pre-deploy window_start before observation_started_at is rejected as unverified.
        code, pre_ws = self.cli("observe", payload=obs_sample("o-pre", observed_at="2026-12-15T20:35:00Z", window_start="2026-12-15T19:30:00Z", window_end="2026-12-15T20:35:00Z", traffic=10), now="2026-12-15T20:35:00Z")
        self.assertEqual((code, pre_ws["evaluation"]["verdict"]), (2, "unverified"))

        # Auth /healthz alone + zero traffic silence are unverified.
        self.cli("record-verification", payload=verification("v3.12.0", healthz_only=True, commands=[]), now="2026-12-15T20:35:01Z")
        code, sil = self.cli("observe", payload=obs_sample("o-sil", observed_at="2026-12-15T20:35:05Z", window_start="2026-12-15T20:05:00Z", window_end="2026-12-15T20:35:00Z", traffic=0), now="2026-12-15T20:35:05Z")
        self.assertEqual((code, sil["evaluation"]["verdict"]), (2, "unverified"))
        self.assertTrue(any("silence is unverified" in m for m in sil["evaluation"]["missing_evidence"]))

    def test_rate_normalized_errors_independent_new_issues_traffic_collapse_and_wrong_release(self) -> None:
        # 24 errors and 10 old unresolved issues over 1440m (0.5 errors/30m, 10 traffic/30m).
        base = {"organization": "annie-mei", "project": "annie-mei", "source": "amp_sentry_mcp", "access_status": "verified", "captured_at": "2026-12-15T20:00:00Z", "window_minutes": 1440, "error_events": 24, "unresolved_issues": 10, "traffic_events": 480}
        self.start_verified_launch(init_payload=predeploy(baseline=base))

        # Wrong-release Sentry errors must NOT trigger recovery.
        code, wrong = self.cli("observe", payload=obs_sample("o-wrong", observed_at="2026-12-15T20:15:00Z", window_start="2026-12-15T20:05:00Z", window_end="2026-12-15T20:15:00Z", release="annie-mei@3.11.1", errors=99, new_issues=5, critical_errors=2, attributable=True), now="2026-12-15T20:15:00Z")
        self.assertEqual((code, wrong["evaluation"]["verdict"], wrong["evaluation"]["recovery"]), (2, "observing_unverified", None))

        # 20 errors in 30m vs 24/day baseline (~0.5 expected) triggers rate-normalized spike.
        code, spike = self.cli("observe", payload=obs_sample("o-spike", observed_at="2026-12-15T20:35:00Z", window_start="2026-12-15T20:05:00Z", window_end="2026-12-15T20:35:00Z", errors=20, traffic=10, attributable=True), now="2026-12-15T20:35:00Z")
        self.assertEqual((code, spike["evaluation"]["verdict"]), (1, "regression"))
        self.assertTrue(any("Rate-normalized error spike" in i for i in spike["evaluation"]["issues"]))

        # Sticky regression: a later clean full-window sample CANNOT clear regression without recovery.
        code, sticky = self.cli("observe", payload=obs_sample("o-clean-later", observed_at="2026-12-15T20:36:00Z", window_start="2026-12-15T20:05:00Z", window_end="2026-12-15T20:35:00Z", errors=0, traffic=10, attributable=True), now="2026-12-15T20:36:00Z")
        self.assertEqual((code, sticky["evaluation"]["verdict"]), (1, "regression"))

        # Fresh state: 1 new issue is caught even when baseline had 10 old unresolved issues.
        self.start_verified_launch(init_payload=predeploy(baseline=base))
        code, new_iss = self.cli("observe", payload=obs_sample("o-new", observed_at="2026-12-15T20:20:00Z", window_start="2026-12-15T20:05:00Z", window_end="2026-12-15T20:20:00Z", errors=1, new_issues=1, traffic=5, attributable=True), now="2026-12-15T20:20:00Z")
        self.assertEqual((code, new_iss["evaluation"]["verdict"]), (1, "regression"))

        # Fresh state: >75% traffic collapse vs baseline (1 event vs ~10 expected) flags regression.
        self.start_verified_launch(init_payload=predeploy(baseline=base))
        code, drop = self.cli("observe", payload=obs_sample("o-drop", observed_at="2026-12-15T20:35:00Z", window_start="2026-12-15T20:05:00Z", window_end="2026-12-15T20:35:00Z", errors=0, new_issues=0, traffic=1, attributable=True), now="2026-12-15T20:35:00Z")
        self.assertEqual((code, drop["evaluation"]["verdict"]), (1, "regression"))
        self.assertTrue(any("Traffic collapse" in i for i in drop["evaluation"]["issues"]))

    def test_event_pinning_dedup_evidence_merge_and_stale_guards(self) -> None:
        self.cli("init", payload=predeploy(), now="2026-12-15T20:00:00Z")
        # Unplanned release tag cannot hijack the pinned launch.
        code, bad = self.cli("ingest-event", payload=wf_event("ev-rogue", run_id=201, commit=SHA_REP1, ref="v3.12.1"), now="2026-12-15T20:02:00Z")
        self.assertEqual(code, 1)
        self.assertIn("Unplanned deployment", bad["error"])

        # Complete initial deploy, then merge newly discovered sentry_release_step='failure' without resetting deadline.
        _, dep = self.cli("ingest-event", payload=wf_event("ev-done", run_id=200, commit=SHA_CAND, ref="v3.12.0"), now="2026-12-15T20:05:00Z")
        orig_deadline = dep["observation_deadline_at"]
        code, merged = self.cli("ingest-event", payload=wf_event("ev-enrich", run_id=200, commit=SHA_CAND, ref="v3.12.0", sentry_release_step="failure"), now="2026-12-15T20:07:00Z")
        self.assertEqual((code, merged["disposition"], merged["alerts"][0]["code"]), (0, "evidence_updated", "sentry_release_step_failed"))

        # Delayed in_progress event after completion does not reset observation.
        code, stale = self.cli("ingest-event", payload=wf_event("ev-late-inprog", run_id=200, commit=SHA_CAND, ref="v3.12.0", status="in_progress", conclusion=None, deploy_job=None, completed_at=None), now="2026-12-15T20:08:00Z")
        self.assertEqual((code, stale["disposition"]), (0, "stale_transition"))
        # Duplicate event_id is ignored; observation deadline stayed intact.
        code, dup = self.cli("ingest-event", payload=wf_event("ev-done", run_id=200, commit=SHA_CAND, ref="v3.12.0"), now="2026-12-15T20:09:00Z")
        self.assertEqual((code, dup["disposition"]), (0, "duplicate"))
        state_data = json.loads(self.state.read_text(encoding="utf-8"))
        self.assertEqual(state_data["deployments"][f"{SHA_CAND}:200"]["observation_deadline_at"], orig_deadline)

    def test_two_repairs_rollback_verification_postmortem_and_superseded_rejection(self) -> None:
        self.start_verified_launch()
        old_key = f"{SHA_CAND}:200"

        # Initial regression -> repair #1.
        code, r1 = self.cli("observe", payload=obs_sample("o1", observed_at="2026-12-15T20:10:00Z", window_start="2026-12-15T20:05:00Z", window_end="2026-12-15T20:10:00Z", errors=3, new_issues=1, attributable=True), now="2026-12-15T20:10:00Z")
        self.assertEqual((code, r1["evaluation"]["recovery"]["decision"]), (1, "repair"))
        code, p1 = self.cli("plan-repair", payload={"tag": "v3.12.1", "commit": SHA_REP1, "data_compatibility": {"status": "compatible", "reason": "Code-only fix"}}, now="2026-12-15T20:15:00Z")
        self.assertEqual((code, p1["repair_number"]), (0, 1))
        code, d1 = self.cli("ingest-event", payload=wf_event("ev-rep1", run_id=201, commit=SHA_REP1, ref="v3.12.1", completed_at="2026-12-15T20:25:00Z"), now="2026-12-15T20:25:00Z")
        self.assertEqual((code, d1["observation_deadline_at"], d1["role"]), (0, "2026-12-15T20:55:00Z", "repair"))

        # Superseded deployment cannot alter launch state via observe, record-verification, record-incident, or late events.
        for cmd, payload in (
            ("observe", obs_sample("o-old", observed_at="2026-12-15T20:35:00Z", window_start="2026-12-15T20:05:00Z", window_end="2026-12-15T20:35:00Z")),
            ("record-verification", verification("v3.12.0")),
            ("record-incident", {"impact": "x", "root_cause_or_uncertainty": "x", "recovery_verification": "x", "why_checks_missed": "x", "prevention_title": "x", "prevention_summary": "x"}),
        ):
            code, err = self.cli(cmd, payload=payload, now="2026-12-15T20:26:00Z", extra=["--deployment", old_key])
            self.assertEqual(code, 1)
            self.assertIn("superseded", err["error"])
        code, late = self.cli("ingest-event", payload=wf_event("ev-old-late", run_id=200, commit=SHA_CAND, ref="v3.12.0"), now="2026-12-15T20:26:00Z")
        self.assertEqual((code, late["disposition"]), (0, "stale_superseded"))

        # Repair #1 regresses -> plan repair #2 -> repair #2 fails startup -> immediate rollback required (no window needed).
        self.cli("observe", payload=obs_sample("o2", observed_at="2026-12-15T20:30:00Z", window_start="2026-12-15T20:25:00Z", window_end="2026-12-15T20:30:00Z", release="annie-mei@3.12.1", errors=2, new_issues=1, attributable=True), now="2026-12-15T20:30:00Z")
        code, p2 = self.cli("plan-repair", payload={"tag": "v3.12.2", "commit": SHA_REP2, "data_compatibility": {"status": "compatible", "reason": "Still code-only"}}, now="2026-12-15T20:35:00Z")
        self.assertEqual((code, p2["repair_number"]), (0, 2))
        pending = obs_sample("pending", observed_at="2026-12-15T20:36:00Z", window_start="2026-12-15T20:25:00Z",
                             window_end="2026-12-15T20:36:00Z", release="annie-mei@3.12.1", attributable=True)
        _, report = self.cli("observe", payload=pending, now=pending["observed_at"])
        self.assertEqual(report["evaluation"]["recovery"]["repairs_attempted"], 1)
        self.assertEqual(report["state_status"], "repair_required")
        code, d2 = self.cli("ingest-event", payload=wf_event("ev-rep2-fail", run_id=202, commit=SHA_REP2, ref="v3.12.2", conclusion="failure", deploy_job="failure", completed_at="2026-12-15T20:40:00Z"), now="2026-12-15T20:40:00Z")
        self.assertEqual((code, d2["recovery"]["decision"]), (0, "investigate_attribution"))
        code, confirmed = self.cli("observe", payload={"observation_id": "confirmed-failure", "attributable": True,
                                   "attribution_reason": "Repair failed during bot startup"}, now="2026-12-15T20:40:30Z")
        self.assertEqual((code, confirmed["state_status"], confirmed["evaluation"]["recovery"]["decision"]),
                         (1, "rollback_required", "rollback"))

        # 3rd repair cannot be planned.
        code, p3 = self.cli("plan-repair", payload={"tag": "v3.12.3", "commit": SHA_REP3, "data_compatibility": {"status": "compatible"}}, now="2026-12-15T20:41:00Z")
        self.assertEqual(code, 1)

        # Execute pinned rollback to v3.11.1, verify recovery, and record postmortem + 1 unassigned backlog follow-up.
        code, rb = self.cli("ingest-event", payload=wf_event("ev-rb", run_id=203, commit=SHA_KG, ref="v3.11.1", operation="rollback", completed_at="2026-12-15T20:45:00Z"), now="2026-12-15T20:45:00Z")
        self.assertEqual((code, rb["state_status"]), (0, "verifying_rollback"))
        code, rb_v = self.cli("record-verification", payload=verification("v3.11.1", "inv-rb"), now="2026-12-15T20:46:00Z")
        self.assertEqual((code, rb_v["state_status"]), (0, "rolled_back"))

        pm = Path(self.tmp.name) / "postmortem.md"
        code, inc = self.cli("record-incident", payload={"impact": "/anime failed 40m", "root_cause_or_uncertainty": "Null title field", "recovery_verification": "v3.11.1 restored and smoke-tested", "why_checks_missed": "No null-title fixture", "prevention_title": "Add null-title QA fixture", "prevention_summary": "Test nullable titles"}, now="2026-12-15T20:50:00Z", extra=["--postmortem-out", str(pm)])
        self.assertEqual(code, 0)
        self.assertTrue(pm.exists())
        self.assertIsNone(inc["prevention_followup"]["linear_issue_payload"]["assignee"])
        self.assertEqual(inc["prevention_followup"]["linear_issue_payload"]["status"], "Backlog")

    def test_failed_startup_repair_compat_invalidation_and_failed_rollback_escalation(self) -> None:
        # 1. Failed startup with bot down decides rollback directly without an observation window.
        self.cli("init", payload=predeploy(), now="2026-12-15T20:00:00Z")
        self.cli("ingest-event", payload=wf_event("ev-f1", run_id=300, commit=SHA_CAND, ref="v3.12.0", conclusion="failure", deploy_job="failure"), now="2026-12-15T20:05:00Z")
        code, down = self.cli("observe", payload={"observation_id": "o-down", "observed_at": "2026-12-15T20:06:00Z", "bot_down": True, "service_active": False, "attributable": True, "attribution_reason": "Candidate failed to stop cleanly"}, now="2026-12-15T20:06:00Z")
        self.assertEqual((code, down["evaluation"]["recovery"]["decision"], down["state_status"]), (1, "rollback", "rollback_required"))

        # Post-start rollback regression escalates instead of looping rollback again.
        self.cli("ingest-event", payload=wf_event("ev-rb2", run_id=301, commit=SHA_KG, ref="v3.11.1", operation="rollback", completed_at="2026-12-15T20:10:00Z"), now="2026-12-15T20:10:00Z")
        code, rb_fail = self.cli("observe", payload=obs_sample("o-rbfail", observed_at="2026-12-15T20:12:00Z", window_start="2026-12-15T20:10:00Z", window_end="2026-12-15T20:12:00Z", release="annie-mei@3.11.1", bot_down=True, service_active=False, attributable=True), now="2026-12-15T20:12:00Z")
        self.assertEqual((code, rb_fail["evaluation"]["recovery"]["decision"], rb_fail["state_status"]), (1, "escalate_rollback_failed", "escalated"))

        # 2. Repair introducing incompatible migration invalidates initial safe_to_rollback -> escalates when bot goes down.
        self.start_verified_launch()
        self.cli("observe", payload=obs_sample("o-r1", observed_at="2026-12-15T20:10:00Z", window_start="2026-12-15T20:05:00Z", window_end="2026-12-15T20:10:00Z", errors=2, new_issues=1, attributable=True), now="2026-12-15T20:10:00Z")
        code, pr = self.cli("plan-repair", payload={"tag": "v3.12.1", "commit": SHA_REP1, "data_compatibility": {"status": "incompatible", "reason": "Repair applied forward-only migration"}}, now="2026-12-15T20:12:00Z")
        self.assertEqual((code, pr["safe_to_rollback"]), (0, False))
        outage = obs_sample("during-build", observed_at="2026-12-15T20:15:00Z", window_start="2026-12-15T20:05:00Z",
                            window_end="2026-12-15T20:15:00Z", bot_down=True, attributable=True)
        _, down = self.cli("observe", payload=outage, now=outage["observed_at"])
        self.assertEqual(down["state_status"], "rollback_required")
        code, repair = self.cli("ingest-event", payload=wf_event("ev-r1m", run_id=401, commit=SHA_REP1, ref="v3.12.1", completed_at="2026-12-15T20:20:00Z"), now="2026-12-15T20:20:00Z")
        self.assertEqual(code, 0, repair)
        self.assertEqual(repair["observation_deadline_at"], "2026-12-15T20:50:00Z")
        code, esc = self.cli("observe", payload=obs_sample("o-r1down", observed_at="2026-12-15T20:22:00Z", window_start="2026-12-15T20:20:00Z", window_end="2026-12-15T20:22:00Z", release="annie-mei@3.12.1", bot_down=True, service_active=False, attributable=True), now="2026-12-15T20:22:00Z")
        self.assertEqual((code, esc["evaluation"]["recovery"]["decision"], esc["state_status"]), (1, "escalate_unsafe_rollback", "escalated"))

        # 3. Non-attributable regression escalates without automatic repair.
        self.start_verified_launch()
        code, na = self.cli("observe", payload=obs_sample("o-na", observed_at="2026-12-15T20:15:00Z", window_start="2026-12-15T20:05:00Z", window_end="2026-12-15T20:15:00Z", errors=5, new_issues=1, attributable=False, attribution_reason="AniList outage"), now="2026-12-15T20:15:00Z")
        self.assertEqual((code, na["evaluation"]["recovery"]["decision"], na["state_status"]), (1, "escalate_non_attributable", "escalated"))


if __name__ == "__main__":
    unittest.main()
