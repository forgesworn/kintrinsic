#!/usr/bin/env bash
# Kept for linux/ci/linux-ci.yml; the check itself is scripts/lock-parity.mjs.
exec node "$(dirname "$0")/lock-parity.mjs" "$@"
