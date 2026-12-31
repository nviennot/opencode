#!/usr/bin/env bash
# Rebuild the Solid phone client served via OPENCODE_WEB_DIR. Its packages were
# removed from the main checkout when the desktop client moved to Rune.
set -euo pipefail
cd "$(dirname "$0")/../.."
mkdir -p dist
source_dir=$(mktemp -d dist/phone-source.XXXXXX)
trap 'rm -rf "$source_dir"' EXIT

# Last tree with the web app and its icon sources, plus the local math fix.
git archive e63e5a4b3f7fc50141c86d60fd38583e6d7026c5 | tar -x -C "$source_dir"
git diff ec05a93915^ ec05a93915 -- 'packages/ui/src/context/*.tsx' | git apply --directory="$source_dir"
git apply --directory="$source_dir" script/phone-web/timeline.patch
git apply --directory="$source_dir" script/phone-web/compact.patch
git apply --directory="$source_dir" script/phone-web/tabs.patch
git apply --directory="$source_dir" script/phone-web/session-stack.patch
git apply --directory="$source_dir" script/phone-web/sync.patch
# Keep the phone and TUI on the same space subscription and write ordering.
cp packages/client/src/solid/{connection,tabs}.ts "$source_dir/packages/client/src/solid/"
echo 'export * from "./tabs"' >> "$source_dir/packages/client/src/solid/index.ts"

(
  cd "$source_dir"
  bun install --frozen-lockfile --ignore-scripts --filter '@opencode/app' --filter '@opencode/lab'
  (cd packages/session-ui && bun run typecheck)
  (cd packages/app && bun test src/shell/titlebar/mobile-tabs-machine.test.ts)
  (cd packages/app && OPENCODE_CHANNEL=dev bun run build)
)
# Leave the running client alone until the new build has been reviewed.
output=$(mktemp -d dist/phone-web.XXXXXX)
rsync -a --exclude='*.map' "$source_dir/packages/app/dist/" "$output/"
echo "Phone web build: $output"
