#!/usr/bin/env bash
# Supply-chain checks, the same locally as in CI (ci.yml, job "supply chain";
# nightly.yml runs them strict):
#
#   cargo deny    licenses, banned crates, sources and advisories (deny.toml),
#                 for the server workspace and for the app's workspace
#   cargo audit   the RustSec database once more, over both lockfiles
#   npm audit     dashboard/, app/ and tests/a11y/: fails on high or critical
#
# What gates: licenses, bans, sources, and advisories that are
# vulnerabilities. What is reported but does not gate (a warning on the
# run and in this output): advisories that a crate is unmaintained or
# unsound, and yanked versions. Those can appear in the live advisory
# database overnight with no change here, and must not stop a release by
# themselves; they are looked at, and fail the nightly run, which sets
# SUPPLY_CHAIN_STRICT=1.
#
# Needs cargo-deny and cargo-audit on PATH (cargo install --locked
# cargo-deny cargo-audit). Accepted advisories, with the reason, are listed
# in deny.toml; cargo audit is given the same list.
#
#   scripts/ci/supply_chain.sh            everything
#   scripts/ci/supply_chain.sh rust       only cargo deny and cargo audit
#   scripts/ci/supply_chain.sh npm        only npm audit
set -euo pipefail

repo="$(cd "$(dirname "$0")/../.." && pwd)"
what="${1:-all}"
strict="${SUPPLY_CHAIN_STRICT:-0}"
failed=()
reported=()

step() {
  local name="$1"
  shift
  echo "::group::$name"
  if "$@"; then
    echo "::endgroup::"
    echo "ok: $name"
  else
    echo "::endgroup::"
    echo "FAILED: $name"
    failed+=("$name")
  fi
}

# An informational check: a failure is a warning, unless strict. `gate`
# names the gating step over the same lockfile: when that one failed, a
# vulnerability is among what this check found, and the failure already
# stands as such rather than as a warning about unmaintained crates.
report() {
  local name="$1" gate="$2"
  shift 2
  echo "::group::$name"
  if "$@"; then
    echo "::endgroup::"
    echo "ok: $name"
  else
    echo "::endgroup::"
    local f
    for f in "${failed[@]}"; do
      if [[ "$f" == "$gate" ]]; then
        echo "FAILED: $name (\"$gate\" failed too, and gates; see both logs)"
        return
      fi
    done
    if [[ "$strict" == 1 ]]; then
      echo "FAILED: $name"
      failed+=("$name")
    else
      echo "::warning title=Supply chain (not gating)::$name found advisories that do not gate this run (unmaintained, unsound or yanked); see the log of the supply chain job"
      echo "REPORTED: $name"
      reported+=("$name")
    fi
  fi
}

if [[ "$what" == all || "$what" == rust ]]; then
  ignores=()
  while IFS= read -r id; do
    ignores+=(--ignore "$id")
  done < <(python3 -c '
import sys, tomllib
with open(sys.argv[1], "rb") as f:
    for entry in tomllib.load(f)["advisories"].get("ignore", []):
        print(entry["id"] if isinstance(entry, dict) else entry)
' "$repo/deny.toml")

  server=(--manifest-path "$repo/Cargo.toml" --config "$repo/deny.toml")
  # The tray app ships for Windows only; its Linux build (for CI) pulls in
  # D-Bus crates that are never shipped.
  app=(--manifest-path "$repo/app/src-tauri/Cargo.toml" --config "$repo/deny.toml"
       --target x86_64-pc-windows-msvc)
  informational=(-A unmaintained -A unsound -A yanked)
  step "cargo deny (server workspace)" cargo deny "${server[@]}" check "${informational[@]}"
  step "cargo deny (app, Windows)" cargo deny "${app[@]}" check "${informational[@]}"
  report "cargo deny advisories, informational (server workspace)" "cargo deny (server workspace)" cargo deny "${server[@]}" check advisories
  report "cargo deny advisories, informational (app, Windows)" "cargo deny (app, Windows)" cargo deny "${app[@]}" check advisories

  # cargo audit reads the whole lockfile, crates that are never built
  # included. Without --deny, it fails only on vulnerabilities.
  audit_server=(--file "$repo/Cargo.lock" "${ignores[@]}")
  audit_app=(--file "$repo/app/src-tauri/Cargo.lock" --target-os windows "${ignores[@]}")
  step "cargo audit (server workspace)" cargo audit "${audit_server[@]}"
  step "cargo audit (app)" cargo audit "${audit_app[@]}"
  # Informational advisories of the app come from cargo deny alone, which
  # leaves out what the Windows build never compiles: --target-os only
  # drops advisories about other systems, not crates only other systems
  # build (the D-Bus crates above are reported unmaintained).
  report "cargo audit, informational (server workspace)" "cargo audit (server workspace)" cargo audit "${audit_server[@]}" --deny warnings
fi

if [[ "$what" == all || "$what" == npm ]]; then
  for dir in dashboard app tests/a11y; do
    step "npm audit ($dir)" \
      npm audit --prefix "$repo/$dir" --audit-level=high
  done
fi

if ((${#reported[@]})); then
  echo
  echo "reported, not gating: ${reported[*]}"
fi
if ((${#failed[@]})); then
  echo
  echo "failed: ${failed[*]}"
  exit 1
fi
echo "all supply-chain checks passed"
