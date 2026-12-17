#!/usr/bin/env bash
# Re-vendors the bundled clingo sources into ./clingo (see VENDORED.md). Run from anywhere;
# needs git and network. Pruned directories are not configured by build.rs (no apps, tests,
# examples, docs, Python or Lua), and dropping them keeps the checkout small.
set -euo pipefail
TAG=v5.8.2
COMMIT=a99ffb2a58293c68b28fcc283a1d1c9ccad900fe
here="$(cd "$(dirname "$0")" && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
git -c advice.detachedHead=false clone -q --depth 1 --branch "$TAG" https://github.com/potassco/clingo.git "$tmp/clingo"
test "$(git -C "$tmp/clingo" rev-parse HEAD)" = "$COMMIT"
cd "$tmp/clingo"
rm -rf .git .envrc doc examples app libpyclingo libluaclingo \
	clasp/app clasp/doc clasp/examples clasp/tests \
	clasp/libpotassco/doc clasp/libpotassco/tests \
	libgringo/tests libclingo/tests libreify/tests \
	third_party/catch third_party/variant/3rdparty third_party/variant/test \
	third_party/wide-integer/examples third_party/wide-integer/test
find . -name .github -prune -exec rm -rf {} +
rm -rf "$here/clingo"
cp -R "$tmp/clingo" "$here/clingo"
