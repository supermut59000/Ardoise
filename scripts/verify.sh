#!/usr/bin/env bash
# Gate local de verification : ce que la CI ferait, a lancer avant tout push.
#   scripts/verify.sh
# Chaque ligne doit sortir 0 ; « ça devrait marcher » ne compte pas.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"

echo "==> rust : tests (release)"
(cd "$ROOT/rust" && cargo test --release 2>&1 | grep -E "^test result|^warning: |^error")

echo "==> rust : build release sans warning"
(cd "$ROOT/rust" && out=$(cargo build --release 2>&1); if echo "$out" | grep -q "^warning"; then echo "$out" | grep "^warning" | head -5; exit 1; fi)

echo "==> frontend : vitest"
(cd "$ROOT/frontend-react" && npm run test 2>&1 | grep -E "Test Files|Tests ")

echo "==> frontend : typecheck"
(cd "$ROOT/frontend-react" && npx tsc -b)

echo "==> frontend : build web"
(cd "$ROOT/frontend-react" && npx vite build 2>&1 | tail -2)

echo "==> artefacts de store presents / valides"
for f in "$ROOT"/dist/*.aab; do
  [ -e "$f" ] || { echo "aucun .aab dans dist/ (scripts/release-mobile.sh)"; continue; }
  java -jar "${BUNDLETOOL:-$HOME/.local/android-tools/bundletool.jar}" validate --bundle="$f" >/dev/null 2>&1 \
    && echo "  OK  $f" || echo "  INVALIDE  $f"
done

echo "verify: tout vert."
