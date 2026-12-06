#!/usr/bin/env bash
# The ledger's fraud run: uploads synthetic sessions (honest, idle
# padding, injected input, scripted input, replayed segments,
# overlapping sessions) to a throwaway server, runs the ledger over them
# and prints what each was accepted for and which signals fired. Fails if
# any result differs from what docs/ledger.md says it should be.
#
# Needs a Postgres the tests may create databases in:
#   TEST_DATABASE_URL=postgres://user:password@localhost/postgres scripts/fraud-run.sh
set -euo pipefail
cd "$(dirname "$0")/.."
: "${TEST_DATABASE_URL:?set TEST_DATABASE_URL to a Postgres the tests may create databases in}"
CI=true cargo test -p segcap-server --test fraud_run -- --nocapture
