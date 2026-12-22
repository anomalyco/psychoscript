#!/usr/bin/env bash
# Stages pkg/regex (and its test_deps sibling pkg/verify) into the workspace until anomalyco/blood
# publishes a public release tag for `Dep { name: "regex", source: .Blood }`.
# Run from the workspace containing psychoscript/; pkg/{regex,verify} are generated.
set -euo pipefail
pin=2d107f137191b2c89b36998034017627a48fbf34
repo=${BLOOD_REPO:-../blood-private}
if ! git -C "$repo" cat-file -e "$pin^{commit}" 2>/dev/null; then
    repo=${XDG_CACHE_HOME:-$HOME/.cache}/psychoscript/blood-private.git
    [[ -d $repo ]] || git init -q --bare "$repo"
    git -C "$repo" cat-file -e "$pin^{commit}" 2>/dev/null ||
        git -C "$repo" fetch -q --depth=1 https://github.com/anomalyco/blood-private.git "$pin"
fi

mkdir -p pkg
stage=$(mktemp -d pkg/.regex.XXXXXXXX)
trap 'rm -rf "$stage"' EXIT
git -C "$repo" archive "$pin" pkg/regex pkg/verify | tar xf - -C "$stage"
rm -rf pkg/regex pkg/verify
mv "$stage/pkg/regex" pkg/regex
mv "$stage/pkg/verify" pkg/verify
