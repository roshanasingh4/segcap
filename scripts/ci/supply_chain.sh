#!/usr/bin/env bash
# Supply-chain checks, the same locally as in CI (ci.yml, job "supply chain"):
#
#   cargo deny    licenses, advisories, banned crates and sources (deny.toml),
#                 for the server workspace and for the app's workspace
#   cargo audit   the RustSec database once more, over both lockfiles
#   npm audit     dashboard/, app/ and tests/a11y/: fails on high or critical
#
# Needs cargo-deny and cargo-audit on PATH (cargo install --locked
# cargo-deny cargo-audit). Advisories that are accepted, with the reason,
# are listed only in deny.toml; cargo audit is given the same list.
#
#   scripts/ci/supply_chain.sh            everything
#   scripts/ci/supply_chain.sh rust       only cargo deny and cargo audit
#   scripts/ci/supply_chain.sh npm        only npm audit
set -euo pipefail

repo="$(cd "$(dirname "$0")/../.." && pwd)"
what="${1:-all}"
failed=()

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

  step "cargo deny (server workspace)" \
    cargo deny --manifest-path "$repo/Cargo.toml" --config "$repo/deny.toml" check
  # The tray app ships for Windows only; its Linux build (for CI) pulls in
  # D-Bus crates that are never shipped.
  step "cargo deny (app, Windows)" \
    cargo deny --manifest-path "$repo/app/src-tauri/Cargo.toml" --config "$repo/deny.toml" \
      --target x86_64-pc-windows-msvc check
  # cargo audit reads the whole lockfile, crates that are never built
  # included. RUSTSEC-2023-0071 (rsa, no fixed version) is in Cargo.lock
  # only through sqlx's MySQL driver, which this project does not enable:
  # `cargo tree -i rsa --target all` prints nothing, and cargo deny,
  # which reads the built graph, does not report it.
  step "cargo audit (server workspace)" \
    cargo audit --file "$repo/Cargo.lock" --deny unsound --deny yanked "${ignores[@]}" \
      --ignore RUSTSEC-2023-0071
  step "cargo audit (app)" \
    cargo audit --file "$repo/app/src-tauri/Cargo.lock" --target-os windows \
      --deny unsound --deny yanked "${ignores[@]}"
fi

if [[ "$what" == all || "$what" == npm ]]; then
  for dir in dashboard app tests/a11y; do
    step "npm audit ($dir)" \
      npm audit --prefix "$repo/$dir" --audit-level=high
  done
fi

if ((${#failed[@]})); then
  echo
  echo "failed: ${failed[*]}"
  exit 1
fi
echo "all supply-chain checks passed"
