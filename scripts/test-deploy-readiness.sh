#!/usr/bin/env bash

set -euo pipefail

repo_root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
workflow_file="$repo_root/.github/workflows/build-release.yml"
temp_dir="$(mktemp -d)"
cleanup() {
  local status=$? log
  if (( status != 0 )) && [[ -f "$temp_dir/current" ]]; then
    for log in "$(cat "$temp_dir/current")"/{stdout,calls}.log; do
      if [[ -f "$log" ]]; then
        echo "--- $log ---" >&2
        cat "$log" >&2
      fi
    done
  fi
  rm -rf "$temp_dir"
}
trap cleanup EXIT

if ! command -v timeout >/dev/null; then
  if ! command -v gtimeout >/dev/null; then
    echo 'GNU timeout is required. On macOS, run: brew install coreutils' >&2
    exit 1
  fi
  ln -s "$(command -v gtimeout)" "$temp_dir/timeout"
  export PATH="$temp_dir:$PATH"
fi

extracted_script="$temp_dir/restart-service.sh"
metadata_script="$temp_dir/release-meta.sh"
rollback_download_script="$temp_dir/rollback-download.sh"
probe_script="$temp_dir/release-probe.sh"

# Exercise the exact workflow scripts and keep the auth health check after restart.
python3 - "$workflow_file" "$extracted_script" "$metadata_script" "$rollback_download_script" "$probe_script" <<'PY'
import re
import sys
from pathlib import Path

workflow_path = Path(sys.argv[1])
out_path, meta_path, dl_path, probe_path = map(Path, sys.argv[2:6])
text = workflow_path.read_text()

def extract(pattern: str, label: str) -> str:
    match = re.search(pattern, text, re.DOTALL)
    assert match, f"Could not find {label} in build-release.yml"
    lines = match.group(1).splitlines()
    non_empty = [line for line in lines if line.strip()]
    indent = min(len(line) - len(line.lstrip(" ")) for line in non_empty)
    return "\n".join(line[indent:] if len(line) >= indent else "" for line in lines) + "\n"

meta_path.write_text(extract(
    r"- name: Determine release metadata\n.*?run: \|\n(.*?)\n[ ]*- name: Install Rust\n",
    "Determine release metadata step",
))
dl_path.write_text(extract(
    r"- name: Download and verify rollback release assets\n.*?run: \|\n(.*?)\n[ ]*- name: Install cloudflared\n",
    "Download and verify rollback release assets step",
))
restart_match = re.search(
    r"- name: Restart service\n.*?ssh oci-via-cloudflare bash -s -- \"\$RELEASE_TAG\" <<'EOF'[^\n]*\n(.*?)\n[ ]*EOF\n",
    text,
    re.DOTALL,
)
assert restart_match, "Could not find Restart service ssh heredoc in build-release.yml"
healthz_match = re.search(
    r"- name: Verify /healthz over Cloudflare\n.*?https://\$\{\{ secrets\.AUTH_HEALTHZ_HOSTNAME \}\}/healthz",
    text[restart_match.end():],
    re.DOTALL,
)
assert healthz_match, "Verify /healthz over Cloudflare step missing after Restart service"
probe_path.write_text(extract(
    r"- name: Collect deployed release smoke evidence\n.*?<<'EOF'\n(.*?)\n[ ]*EOF\n",
    "Collect deployed release smoke evidence ssh heredoc",
))

lines = restart_match.group(1).splitlines()
non_empty = [line for line in lines if line.strip()]
indent = min(len(line) - len(line.lstrip(" ")) for line in non_empty)
out_path.write_text("\n".join(line[indent:] if len(line) >= indent else "" for line in lines) + "\n")
PY

bash -n "$extracted_script"
bash -n "$metadata_script"
bash -n "$rollback_download_script"
bash -n "$probe_script"

setup_case() {
  local name=$1
  local case_dir="$temp_dir/$name"
  printf '%s\n' "$case_dir" > "$temp_dir/current"
  mkdir -p "$case_dir/deploy/annie-mei.new" "$case_dir/bin" "$case_dir/state"

  printf '#!/usr/bin/env bash\necho old-binary\n' > "$case_dir/deploy/annie-mei"
  chmod +x "$case_dir/deploy/annie-mei"
  printf 'v3.2.0\t2026-01-01T00:00:00Z\n' > "$case_dir/deploy/VERSION"
  printf 'old-image\n' > "$case_dir/deploy/mei.jpg"

  printf '#!/usr/bin/env bash\necho new-binary\n' > "$case_dir/deploy/annie-mei.new/annie-mei"
  chmod +x "$case_dir/deploy/annie-mei.new/annie-mei"
  printf 'new-image\n' > "$case_dir/deploy/annie-mei.new/mei.jpg"

  printf '0\n' > "$case_dir/state/poll_count"
  printf 'inv-old-000\n' > "$case_dir/state/invocation_id"
  printf 'active\n' > "$case_dir/state/running"

  cat > "$case_dir/bin/sudo" <<'EOF'
#!/usr/bin/env bash
exec "$@"
EOF

  cat > "$case_dir/bin/ldd" <<'EOF'
#!/usr/bin/env bash
printf '\tlibc.so.6 => /lib/aarch64-linux-gnu/libc.so.6 (0x0000ffff00000000)\n'
EOF

  cat > "$case_dir/bin/sleep" <<'EOF'
#!/usr/bin/env bash
printf 'sleep %s\n' "$*" >> "$MOCK_CALL_LOG"
# Advance time slightly when REAL_SLEEP=true, otherwise keep tests fast
if [[ "${MOCK_REAL_SLEEP:-false}" == true ]]; then
  /bin/sleep "$1"
fi
EOF

  cat > "$case_dir/bin/systemctl" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
printf 'systemctl %s\n' "$*" >> "$MOCK_CALL_LOG"
cmd=$1
shift

case "$cmd" in
  stop)
    if [[ "${MOCK_STOP_FAIL:-false}" == true && -f annie-mei.backup && ! -d annie-mei.new ]]; then
      exit 1
    fi
    printf 'stopped\n' > "$MOCK_STATE_DIR/running"
    ;;
  start)
    if [[ "${MOCK_START_DELAY:-0}" != 0 && -f annie-mei.backup ]]; then
      /bin/sleep "$MOCK_START_DELAY"
    fi
    printf 'running\n' > "$MOCK_STATE_DIR/running"
    if [[ -n "${MOCK_NEW_INVOCATION_ID:-}" ]]; then
      printf '%s\n' "$MOCK_NEW_INVOCATION_ID" > "$MOCK_STATE_DIR/invocation_id"
    fi
    ;;
  is-active)
    poll=$(cat "$MOCK_STATE_DIR/poll_count")
    poll=$((poll + 1))
    printf '%s\n' "$poll" > "$MOCK_STATE_DIR/poll_count"
    IFS=',' read -r -a states <<< "$MOCK_STATES"
    idx=$((poll - 1))
    if (( idx >= ${#states[@]} )); then
      idx=$((${#states[@]} - 1))
    fi
    state="${states[$idx]}"
    printf '%s\n' "$state"
    [[ "$state" == "active" ]] && exit 0 || exit 3
    ;;
  show)
    prop=""
    while [[ $# -gt 0 ]]; do
      if [[ "$1" == "-p" ]]; then
        prop="$2"
        shift 2
      else
        shift
      fi
    done
    poll=$(cat "$MOCK_STATE_DIR/poll_count")
    if [[ "$prop" == "SubState" ]]; then
      if [[ -n "${MOCK_SUBSTATES:-}" && "$poll" -gt 0 ]]; then
        IFS=',' read -r -a subs <<< "$MOCK_SUBSTATES"
        idx=$((poll - 1))
        if (( idx >= ${#subs[@]} )); then
          idx=$((${#subs[@]} - 1))
        fi
        printf '%s\n' "${subs[$idx]}"
      else
        printf 'start\n'
      fi
    elif [[ "$prop" == "InvocationID" ]]; then
      if [[ -n "${MOCK_INVOCATION_BY_POLL:-}" && "$poll" -gt 0 ]]; then
        IFS=',' read -r -a invs <<< "$MOCK_INVOCATION_BY_POLL"
        idx=$((poll - 1))
        if (( idx >= ${#invs[@]} )); then
          idx=$((${#invs[@]} - 1))
        fi
        printf '%s\n' "${invs[$idx]}"
      else
        cat "$MOCK_STATE_DIR/invocation_id"
      fi
    else
      echo "Unexpected systemctl show property: $prop" >&2
      exit 97
    fi
    ;;
  *)
    echo "Unexpected systemctl command: $cmd" >&2
    exit 99
    ;;
esac
EOF

  cat > "$case_dir/bin/journalctl" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
printf 'journalctl %s\n' "$*" >> "$MOCK_CALL_LOG"

requested_inv=""
for arg in "$@"; do
  if [[ "$arg" == _SYSTEMD_INVOCATION_ID=* ]]; then
    requested_inv="${arg#_SYSTEMD_INVOCATION_ID=}"
  fi
done

if [[ -z "$requested_inv" ]]; then
  echo "journalctl must scope queries by _SYSTEMD_INVOCATION_ID" >&2
  exit 98
fi

poll=$(cat "$MOCK_STATE_DIR/poll_count")
log_file="$MOCK_STATE_DIR/journal_${requested_inv}_poll_${poll}.log"
fallback_file="$MOCK_STATE_DIR/journal_${requested_inv}.log"
if [[ -f "$log_file" ]]; then
  cat "$log_file"
elif [[ -f "$fallback_file" ]]; then
  cat "$fallback_file"
fi
EOF

  chmod +x "$case_dir/bin/"*
  printf '%s\n' "$case_dir"
}

run_case() {
  local case_dir=$1
  shift
  set +e
  (
    export PATH="$case_dir/bin:$PATH"
    export DEPLOY_DIR="$case_dir/deploy"
    export DEPLOY_SERVICE_NAME="annie-mei"
    export MOCK_STATE_DIR="$case_dir/state"
    export MOCK_CALL_LOG="$case_dir/calls.log"
    export "$@"
    bash "$extracted_script" "v3.3.0"
  ) > "$case_dir/stdout.log" 2>&1
  local status=$?
  set -e
  printf '%s\n' "$status"
}

assert_contains() {
  local file=$1 needle=$2
  if ! grep -Fq "$needle" "$file"; then
    echo "Expected '$needle' in $file; got:" >&2
    cat "$file" >&2
    exit 1
  fi
}

assert_rolled_back() {
  local case_dir=$1
  grep -Fq "old-binary" "$case_dir/deploy/annie-mei"
  grep -Fq "v3.2.0" "$case_dir/deploy/VERSION"
  grep -Fq "old-image" "$case_dir/deploy/mei.jpg"
  test ! -e "$case_dir/deploy/annie-mei.backup"
  test ! -e "$case_dir/deploy/VERSION.backup"
  test ! -e "$case_dir/deploy/mei.jpg.backup"

  # Rollback must stop the candidate before starting the restored service
  awk '
    /systemctl stop annie-mei/ { stops++ }
    /systemctl start annie-mei/ { starts++; last_start_stops = stops }
    END {
      if (stops < 2 || starts < 2 || last_start_stops < 2) {
        print "Expected rollback stop before restore start; stops=" stops " starts=" starts > "/dev/stderr"
        exit 1
      }
    }
  ' "$case_dir/calls.log"
}

# 1. Slow startup: activating -> activating -> active (migrations then Ready) -> succeeds and cleans backups
c1=$(setup_case "slow-startup-success")
cat > "$c1/state/journal_inv-old-000.log" <<'EOF'
Database migrations completed
Annie Mei is connected!
EOF
cat > "$c1/state/journal_inv-new-001_poll_3.log" <<'EOF'
2026-12-15T17:00:01Z INFO annie_mei: Annie Mei starting version="3.3.0"
2026-12-15T17:00:02Z INFO annie_mei::utils::database: Database migrations completed
EOF
cat > "$c1/state/journal_inv-new-001_poll_4.log" <<'EOF'
2026-12-15T17:00:01Z INFO annie_mei: Annie Mei starting version="3.3.0"
2026-12-15T17:00:02Z INFO annie_mei::utils::database: Database migrations completed
2026-12-15T17:00:05Z INFO annie_mei: Annie Mei is connected!
EOF

status=$(run_case "$c1" \
  DEPLOY_READINESS_TIMEOUT_SECS=10 \
  DEPLOY_READINESS_POLL_SECS=1 \
  MOCK_STATES="activating,activating,active,active" \
  MOCK_NEW_INVOCATION_ID="inv-new-001")
test "$status" -eq 0
grep -Fq "new-binary" "$c1/deploy/annie-mei"
grep -Fq "v3.3.0" "$c1/deploy/VERSION"
grep -Fq "new-image" "$c1/deploy/mei.jpg"
test ! -e "$c1/deploy/annie-mei.backup"
test ! -e "$c1/deploy/VERSION.backup"
test ! -e "$c1/deploy/mei.jpg.backup"
assert_contains "$c1/stdout.log" "Service is activating; waiting for active state..."
assert_contains "$c1/stdout.log" "Database migrations confirmed for invocation inv-new-001"
assert_contains "$c1/stdout.log" "Discord Ready confirmed for invocation inv-new-001"
assert_contains "$c1/stdout.log" "Service annie-mei is ready"

# 2. Immediate failure: activating -> failed rolls back immediately without sleeping for timeout
c2=$(setup_case "immediate-failed-rollback")
status=$(run_case "$c2" \
  DEPLOY_READINESS_TIMEOUT_SECS=60 \
  DEPLOY_READINESS_POLL_SECS=2 \
  MOCK_STATES="activating,failed" \
  MOCK_NEW_INVOCATION_ID="inv-new-002")
test "$status" -ne 0
assert_rolled_back "$c2"
assert_contains "$c2/stdout.log" "Service entered terminal state 'failed' during startup"
assert_contains "$c2/stdout.log" "Deployment failed (service state: failed), rolling back"
test "$(cat "$c2/state/poll_count")" -eq 2

# 3. Active process that completes migrations but never reaches Discord Ready -> stops running candidate and rolls back on timeout
c3=$(setup_case "active-without-discord-ready-timeout")
cat > "$c3/state/journal_inv-old-000.log" <<'EOF'
Database migrations completed
Annie Mei is connected!
EOF
cat > "$c3/state/journal_inv-new-003.log" <<'EOF'
2026-12-15T17:00:01Z INFO annie_mei: Annie Mei starting version="3.3.0"
2026-12-15T17:00:02Z INFO annie_mei::utils::database: Database migrations completed
2026-12-15T17:00:03Z INFO annie_mei: Starting Discord client
EOF
status=$(run_case "$c3" \
  DEPLOY_READINESS_TIMEOUT_SECS=2 \
  DEPLOY_READINESS_POLL_SECS=1 \
  MOCK_REAL_SLEEP=true \
  MOCK_STATES="active" \
  MOCK_NEW_INVOCATION_ID="inv-new-003")
test "$status" -ne 0
assert_rolled_back "$c3"
assert_contains "$c3/stdout.log" "Timed out after 2s waiting for readiness (state=active, invocation=inv-new-003, migrations=true, discord_ready=false)"
assert_contains "$c3/stdout.log" "Deployment failed (readiness timeout after 2s), rolling back"

# 4. Active process with stale previous-invocation logs only (new invocation never reported) -> rolls back on timeout
c4=$(setup_case "stale-invocation-id-rejected")
cat > "$c4/state/journal_inv-old-000.log" <<'EOF'
Database migrations completed
Annie Mei is connected!
EOF
status=$(run_case "$c4" \
  DEPLOY_READINESS_TIMEOUT_SECS=2 \
  DEPLOY_READINESS_POLL_SECS=1 \
  MOCK_REAL_SLEEP=true \
  MOCK_STATES="active" \
  MOCK_NEW_INVOCATION_ID="inv-old-000")
test "$status" -ne 0
assert_rolled_back "$c4"
assert_contains "$c4/stdout.log" "waiting for new systemd InvocationID"
assert_contains "$c4/stdout.log" "invocation=missing, migrations=false, discord_ready=false"

# 5. Active process that reaches Discord Ready without migration log -> rolls back on timeout
c5=$(setup_case "missing-migration-evidence-timeout")
cat > "$c5/state/journal_inv-new-005.log" <<'EOF'
2026-12-15T17:00:05Z INFO annie_mei: Annie Mei is connected!
EOF
status=$(run_case "$c5" \
  DEPLOY_READINESS_TIMEOUT_SECS=2 \
  DEPLOY_READINESS_POLL_SECS=1 \
  MOCK_REAL_SLEEP=true \
  MOCK_STATES="active" \
  MOCK_NEW_INVOCATION_ID="inv-new-005")
test "$status" -ne 0
assert_rolled_back "$c5"
assert_contains "$c5/stdout.log" "migrations=false, discord_ready=true"

# 6. Crash-loop restart: invocation ID changes mid-startup (Restart=always) -> immediate rollback
c6=$(setup_case "crash-loop-new-invocation-rollback")
cat > "$c6/state/journal_inv-new-006a.log" <<'EOF'
2026-12-15T17:00:02Z INFO annie_mei::utils::database: Database migrations completed
EOF
status=$(run_case "$c6" \
  DEPLOY_READINESS_TIMEOUT_SECS=60 \
  DEPLOY_READINESS_POLL_SECS=1 \
  MOCK_STATES="active,active" \
  MOCK_NEW_INVOCATION_ID="inv-new-006a" \
  MOCK_INVOCATION_BY_POLL="inv-new-006a,inv-new-006b")
test "$status" -ne 0
assert_rolled_back "$c6"
assert_contains "$c6/stdout.log" "service restarted with new invocation (inv-new-006b)"

# 7. Never exits activating before timeout -> stops candidate and rolls back
c7=$(setup_case "stuck-activating-timeout")
status=$(run_case "$c7" \
  DEPLOY_READINESS_TIMEOUT_SECS=2 \
  DEPLOY_READINESS_POLL_SECS=1 \
  MOCK_REAL_SLEEP=true \
  MOCK_STATES="activating" \
  MOCK_NEW_INVOCATION_ID="inv-new-007")
test "$status" -ne 0
assert_rolled_back "$c7"
assert_contains "$c7/stdout.log" "Timed out after 2s waiting for readiness (state=activating"

# 8. activating with SubState=auto-restart (Restart=always after crash) -> immediate rollback
c8=$(setup_case "auto-restart-immediate-rollback")
status=$(run_case "$c8" \
  DEPLOY_READINESS_TIMEOUT_SECS=60 \
  DEPLOY_READINESS_POLL_SECS=2 \
  MOCK_STATES="activating,activating" \
  MOCK_SUBSTATES="start,auto-restart" \
  MOCK_NEW_INVOCATION_ID="inv-new-008")
test "$status" -ne 0
assert_rolled_back "$c8"
assert_contains "$c8/stdout.log" "Service entered activating (auto-restart) during startup"
assert_contains "$c8/stdout.log" "Deployment failed (service entered auto-restart), rolling back"
test "$(cat "$c8/state/poll_count")" -eq 2

# 9. Rollback removes VERSION when there was no previous VERSION file
c9=$(setup_case "rollback-without-prior-version")
rm -f "$c9/deploy/VERSION"
status=$(run_case "$c9" \
  DEPLOY_READINESS_TIMEOUT_SECS=10 \
  DEPLOY_READINESS_POLL_SECS=1 \
  MOCK_STATES="failed" \
  MOCK_NEW_INVOCATION_ID="inv-new-009")
test "$status" -ne 0
grep -Fq "old-binary" "$c9/deploy/annie-mei"
test ! -e "$c9/deploy/VERSION"
test ! -e "$c9/deploy/annie-mei.backup"

# 10. Crash right after logging Ready is caught by the final active re-check
c10=$(setup_case "crash-after-ready-log-rollback")
cat > "$c10/state/journal_inv-new-010.log" <<'EOF'
2026-12-15T17:00:02Z INFO annie_mei::utils::database: Database migrations completed
2026-12-15T17:00:05Z INFO annie_mei: Annie Mei is connected!
EOF
status=$(run_case "$c10" \
  DEPLOY_READINESS_TIMEOUT_SECS=10 \
  DEPLOY_READINESS_POLL_SECS=1 \
  MOCK_STATES="active,failed" \
  MOCK_NEW_INVOCATION_ID="inv-new-010")
test "$status" -ne 0
assert_rolled_back "$c10"
assert_contains "$c10/stdout.log" "Service stopped being active after logging readiness"

# A replacement process can already be active when the final check runs.
c11=$(setup_case "restart-after-ready")
cp "$c10/state/journal_inv-new-010.log" "$c11/state/journal_inv-new-011a.log"
status=$(run_case "$c11" MOCK_STATES="active,active" \
  MOCK_INVOCATION_BY_POLL="inv-new-011a,inv-new-011b")
test "$status" -ne 0
assert_rolled_back "$c11"
assert_contains "$c11/stdout.log" "invocation changed after readiness logs"

c12=$(setup_case "blocked-start")
status=$(run_case "$c12" DEPLOY_READINESS_TIMEOUT_SECS=1 MOCK_START_DELAY=3 MOCK_STATES=failed)
test "$status" -ne 0
assert_rolled_back "$c12"
assert_contains "$c12/stdout.log" "systemctl start failed or timed out"
test "$(cat "$c12/state/poll_count")" -eq 0

c13=$(setup_case "candidate-stop-failed")
status=$(run_case "$c13" MOCK_STATES=failed MOCK_STOP_FAIL=true)
test "$status" -ne 0
assert_contains "$c13/stdout.log" "could not stop candidate; backups retained"
assert_contains "$c13/deploy/annie-mei.backup" "old-binary"
assert_contains "$c13/deploy/annie-mei" "new-binary"

# Staging cleanup can fail after replacement but before systemctl start.
c14=$(setup_case "staging-cleanup-failed")
cat > "$c14/bin/rm" <<'EOF'
#!/usr/bin/env bash
if [[ "$*" == "-rf annie-mei.new" ]]; then exit 1; fi
exec /bin/rm "$@"
EOF
chmod +x "$c14/bin/rm"
status=$(run_case "$c14" MOCK_STATES=failed)
test "$status" -ne 0
assert_contains "$c14/stdout.log" "unexpected error after stopping service"
assert_contains "$c14/deploy/annie-mei" "old-binary"
assert_contains "$c14/deploy/mei.jpg" "old-image"
assert_contains "$c14/deploy/VERSION" "v3.2.0"
assert_contains "$c14/state/running" "running"

# 15. Release metadata verification for normal deploys and pinned rollbacks
meta_dir="$temp_dir/meta"
printf '%s\n' "$meta_dir" > "$temp_dir/current"
mkdir -p "$meta_dir"
git -C "$meta_dir" init --quiet
git -C "$meta_dir" config user.email test@example.com
git -C "$meta_dir" config user.name Test
git -C "$meta_dir" config commit.gpgSign false
printf '[package]\nname = "annie-mei"\nversion = "3.11.1"\n' > "$meta_dir/Cargo.toml"
git -C "$meta_dir" add Cargo.toml
git -C "$meta_dir" commit --quiet -m "release v3.11.1"
kg_sha="$(git -C "$meta_dir" rev-parse HEAD)"
bin_hash="1111111111111111111111111111111111111111111111111111111111111111"
img_hash="2222222222222222222222222222222222222222222222222222222222222222"

run_meta() {
  local out_file="$meta_dir/out"
  : > "$out_file"
  set +e
  (
    cd "$meta_dir"
    export GITHUB_OUTPUT="$out_file"
    export "$@"
    bash "$metadata_script"
  ) > "$meta_dir/stdout.log" 2>&1
  local status=$?
  set -e
  printf '%s\n' "$status"
}

status=$(run_meta EVENT_NAME="push" INPUT_REF="v3.11.1" INPUT_OPERATION="rollback")
test "$status" -eq 0
assert_contains "$meta_dir/out" "is_release=false"
assert_contains "$meta_dir/out" "operation=deploy"

# An explicit tag ref must exist; a same-named branch at HEAD is not enough.
status=$(run_meta EVENT_NAME="workflow_dispatch" INPUT_REF="refs/tags/v3.11.1" INPUT_OPERATION="deploy")
assert_contains "$meta_dir/stdout.log" "refs/tags/v3.11.1 could not be resolved"
test "$status" -ne 0
test ! -s "$meta_dir/out"

git -C "$meta_dir" branch v3.11.1 "$kg_sha"
# Even a branch with the requested qualified name can't stand in for a tag ref.
git -C "$meta_dir" branch refs/tags/v3.11.1 "$kg_sha"
status=$(run_meta EVENT_NAME="workflow_dispatch" INPUT_REF="v3.11.1" INPUT_OPERATION="deploy")
assert_contains "$meta_dir/stdout.log" "refs/tags/v3.11.1 could not be resolved"
test "$status" -ne 0
test ! -s "$meta_dir/out"

status=$(run_meta EVENT_NAME="workflow_dispatch" INPUT_REF="refs/heads/v3.11.1" INPUT_OPERATION="deploy")
test "$status" -eq 0
assert_contains "$meta_dir/out" "is_release=false"

git -C "$meta_dir" -c tag.gpgSign=false tag v3.11.1 "$kg_sha"
status=$(run_meta EVENT_NAME="workflow_dispatch" INPUT_REF="v3.11.1" INPUT_OPERATION="deploy")
test "$status" -eq 0
assert_contains "$meta_dir/out" "is_release=true"
assert_contains "$meta_dir/out" "tag_name=v3.11.1"

git -C "$meta_dir" -c tag.gpgSign=false tag v3.11.2 "$kg_sha"
status=$(run_meta EVENT_NAME="workflow_dispatch" INPUT_REF="v3.11.2" INPUT_OPERATION="deploy")
assert_contains "$meta_dir/stdout.log" "does not match Cargo.toml version"
test "$status" -ne 0
test ! -s "$meta_dir/out"

status=$(run_meta EVENT_NAME="workflow_dispatch" INPUT_REF="v3.11.1" INPUT_OPERATION="rollback" \
  INPUT_ROLLBACK_COMMIT="$kg_sha" INPUT_ROLLBACK_BINARY_SHA256="$bin_hash" INPUT_ROLLBACK_IMAGE_SHA256="$img_hash")
test "$status" -eq 0
assert_contains "$meta_dir/out" "is_release=true"
assert_contains "$meta_dir/out" "operation=rollback"
assert_contains "$meta_dir/out" "rollback_binary_sha256=$bin_hash"

# Mismatched rollback commit SHA fails before staging
status=$(run_meta EVENT_NAME="workflow_dispatch" INPUT_REF="v3.11.1" INPUT_OPERATION="rollback" \
  INPUT_ROLLBACK_COMMIT="0000000000000000000000000000000000000000" \
  INPUT_ROLLBACK_BINARY_SHA256="$bin_hash" INPUT_ROLLBACK_IMAGE_SHA256="$img_hash")
test "$status" -ne 0
assert_contains "$meta_dir/stdout.log" "does not match expected"

# Missing/invalid SHA256 digest fails before staging
status=$(run_meta EVENT_NAME="workflow_dispatch" INPUT_REF="v3.11.1" INPUT_OPERATION="rollback" \
  INPUT_ROLLBACK_COMMIT="$kg_sha" INPUT_ROLLBACK_BINARY_SHA256="not-a-sha" INPUT_ROLLBACK_IMAGE_SHA256="$img_hash")
test "$status" -ne 0
assert_contains "$meta_dir/stdout.log" "64-character lowercase SHA256 digests"

# Replace the lightweight fixture tag with an annotated tag at the same commit.
git -C "$meta_dir" -c tag.gpgSign=false tag --force --annotate v3.11.1 -m 'release v3.11.1' "$kg_sha" >/dev/null
for ref in v3.11.1 refs/tags/v3.11.1; do
  status=$(run_meta EVENT_NAME="workflow_dispatch" INPUT_REF="$ref" INPUT_OPERATION="deploy")
  test "$status" -eq 0
  assert_contains "$meta_dir/out" "is_release=true"
  assert_contains "$meta_dir/out" "tag_name=v3.11.1"
done

# Keep Cargo.toml identical so only tag-to-checkout verification can reject this.
git -C "$meta_dir" commit --quiet --allow-empty -m 'different checkout, same version'
status=$(run_meta EVENT_NAME="workflow_dispatch" INPUT_REF="v3.11.1" INPUT_OPERATION="deploy")
assert_contains "$meta_dir/stdout.log" "does not match checkout"
test "$status" -ne 0
test ! -s "$meta_dir/out"

# 16. Rollback asset download verifies SHA256 digests for both annie-mei and mei.jpg and rejects tampering
dl_dir="$temp_dir/rollback-dl"
mkdir -p "$dl_dir/bin" "$dl_dir/assets" "$dl_dir/work"
printf 'known-good-binary\n' > "$dl_dir/assets/annie-mei"
printf 'known-good-image\n' > "$dl_dir/assets/mei.jpg"
good_bin_sha="$(sha256sum "$dl_dir/assets/annie-mei" | awk '{print $1}')"
good_img_sha="$(sha256sum "$dl_dir/assets/mei.jpg" | awk '{print $1}')"

cat > "$dl_dir/bin/gh" <<EOF
#!/usr/bin/env bash
set -euo pipefail
cp "$dl_dir/assets/annie-mei" ./annie-mei
cp "$dl_dir/assets/mei.jpg" ./mei.jpg
EOF
chmod +x "$dl_dir/bin/gh"

(
  cd "$dl_dir/work"
  PATH="$dl_dir/bin:$PATH" GITHUB_REPOSITORY="annie-mei/annie-mei" RELEASE_TAG="v3.11.1" \
    ROLLBACK_BINARY_SHA256="$good_bin_sha" ROLLBACK_IMAGE_SHA256="$good_img_sha" \
    bash "$rollback_download_script"
) > "$dl_dir/ok.log" 2>&1
test -x "$dl_dir/work/annie-mei"

# Tampered asset digest must fail closed
printf 'tampered-binary\n' > "$dl_dir/assets/annie-mei"
set +e
(
  cd "$dl_dir/work"
  PATH="$dl_dir/bin:$PATH" GITHUB_REPOSITORY="annie-mei/annie-mei" RELEASE_TAG="v3.11.1" \
    ROLLBACK_BINARY_SHA256="$good_bin_sha" ROLLBACK_IMAGE_SHA256="$good_img_sha" \
    bash "$rollback_download_script"
) > "$dl_dir/bad.log" 2>&1
status=$?
set -e
test "$status" -ne 0
assert_contains "$dl_dir/bad.log" "FAILED"

# 17. Only the deployed executable in the ready invocation may supply evidence.
probe_dir=$(setup_case release-probe)
printf '#!/bin/bash\ncase "$1" in\n  --version) echo "annie-mei 3.3.0";;\n  release-smoke) echo '\''{"anime":"passed","manga":"passed","character":"passed"}'\'';;\n  *) exit 1;;\nesac\n' > "$probe_dir/deploy/annie-mei"
digest=$(sha256sum "$probe_dir/deploy/annie-mei" | awk '{print $1}')
invocation=abcdef0123456789abcdef0123456789
printf '%s\n' "$invocation" > "$probe_dir/state/invocation_id"
cat > "$probe_dir/bin/ps" <<'EOF'
#!/bin/bash
printf '9001\n9002\n'
EOF
cat > "$probe_dir/bin/sudo" <<'EOF'
#!/bin/bash
case "$*" in
  'systemctl show -p ControlGroup --value annie-mei') echo /system.slice/annie-mei.service ;;
  'awk '*'/proc/9001/cgroup') exit 1 ;;
  'awk '*'/proc/9002/cgroup') exit 0 ;;
  'sha256sum --check --strict --status')
    # Stand in for /proc/9002/exe, which represents the running image.
    read -r expected path
    [[ "$path" == /proc/9002/exe && "$expected" == "${MOCK_RUNNING_DIGEST:-$PROBE_DIGEST}" ]] ;;
  *) exec "$@" ;;
esac
EOF
chmod +x "$probe_dir/bin/ps" "$probe_dir/bin/sudo"
run_probe() (
  export PATH="$probe_dir/bin:$PATH" DEPLOY_DIR="$probe_dir/deploy" MOCK_STATES=active
  export MOCK_STATE_DIR="$probe_dir/state" MOCK_CALL_LOG="$probe_dir/calls.log" PROBE_DIGEST="$digest"
  bash "$probe_script" v3.3.0 "$kg_sha" "$1" "$digest" 200
)
printf 'annie_mei_readiness: Global command registration: %s\n' passed passed > "$probe_dir/state/journal_$invocation.log"
run_probe "$invocation" > "$probe_dir/stdout.log"
assert_contains "$probe_dir/stdout.log" '"registration":"passed"'
assert_contains "$probe_dir/stdout.log" '"character":"passed"'
assert_contains "$probe_dir/stdout.log" "\"invocation_id\":\"$invocation\""
for verdict in mismatched failed; do
  printf 'annie_mei_readiness: Global command registration: %s\n' passed "$verdict" passed > "$probe_dir/state/journal_$invocation.log"
  run_probe "$invocation" > "$probe_dir/stdout.log"
  assert_contains "$probe_dir/stdout.log" "\"registration\":\"$verdict\""
done
if MOCK_RUNNING_DIGEST=wrong run_probe "$invocation" || run_probe 0123456789abcdef0123456789abcdef; then
  echo 'Release smoke evidence unexpectedly accepted a different binary or invocation' >&2
  exit 1
fi

echo "All deploy readiness workflow tests passed"
