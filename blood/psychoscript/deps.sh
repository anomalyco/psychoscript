#!/usr/bin/env bash
# Fetch regex from the pinned Blood release. The workspace owns the lockfile.
set -euo pipefail
cd "$(dirname "$0")/.."
blood pkg fetch
