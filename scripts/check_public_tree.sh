#!/usr/bin/env bash
# Public tree hygiene gate: fail when tracked files leak internal-only content.
# Run locally with: bash scripts/check_public_tree.sh
# CI runs the same script on every push / pull request.
set -euo pipefail

cd "$(dirname "$0")/.."

fail=0
report() {
  echo "PUBLIC-TREE VIOLATION: $1" >&2
  fail=1
}

# 1) Files that must never be tracked in the public repository.
forbidden_paths=(
  "CLAUDE.md" "PROJECT_VARIANTS.md" "AGENTS.md"
  "docs/development" ".trae" ".workbuddy" ".claude" ".cursor" ".kiro"
  ".agents" ".gemini" ".agent" ".mcp.json" "skills-lock.json"
  "testdata" "data" "logs" "backend" "ruanzhu" "artifacts" "bin" "uploads"
  "frontend/node_modules" "frontend/dist" "rust/target"
)
for p in "${forbidden_paths[@]}"; do
  hits=$(git ls-files -- "$p" | head -3 || true)
  if [ -n "$hits" ]; then
    report "forbidden path tracked: $p (e.g. $hits)"
  fi
done

# 2) Binary / data extensions that should not be committed.
bad_ext=$(git ls-files | grep -E '\.(exe|msi|zip|db|sqlite3?|rdb|pt|pth|mp4|avi|mov|mkv|log|pem|key|p12|pfx)$' || true)
if [ -n "$bad_ext" ]; then
  report "binary/data file tracked: $(echo "$bad_ext" | head -3 | tr '\n' ' ')"
fi

# 3) Content patterns that leak internal planning / local machine details.
# Only text files are scanned; generated schema/JSON lock files are excluded.
# .gitignore legitimately lists internal ignore patterns, so it is excluded from the content scan.
files=$(git ls-files | grep -vE '\.(png|jpe?g|gif|webp|ico|woff2?|ttf|onnx|lock)$|^(SBOM\.json|docs/api/openapi\.json|\.gitignore|scripts/check_public_tree\.sh)$' || true)
if [ -n "$files" ]; then
  leaks=$(echo "$files" | while IFS= read -r f; do
    [ -f "$f" ] || continue
    grep -nIE '\b(M[0-9]-[0-9]{2}|P-[A-C][0-9]{2})\b|docs/development|development-plan|delivery-report|PROJECT_VARIANTS|CLAUDE\.md|\.trae/|ANTIGRAVITY|antigravity|D://Anaconda|DESKTOP-[A-Z0-9]+|E://FireGuard|fireguard-(dev|gitlab|github|ruanzhu)' "$f" 2>/dev/null | sed "s|^|$f:|" | head -3 || true
  done)
  if [ -n "$leaks" ]; then
    report "internal reference found:"
    echo "$leaks" >&2
  fi
fi

if [ "$fail" -ne 0 ]; then
  echo "Public tree check FAILED." >&2
  exit 1
fi
echo "Public tree check passed."
