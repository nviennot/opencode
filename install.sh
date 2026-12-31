#!/bin/bash

set -euo pipefail
cd "$(dirname "$0")"

bun install --frozen-lockfile
(
  cd packages/cli
  set -- --single
  if [[ -z "${OPENCODE_WEB_DIR:-}" && ! -d ../desktop/target/web ]]; then
    echo "Rune web bundle not found; building the CLI without the embedded web UI."
    set -- "$@" --skip-web-ui
  fi
  OPENCODE_CHANNEL=dev bun run build "$@"
)

mkdir -p "$HOME/bin"
ln -sfn "$PWD/packages/cli/dist/cli-$(bun -p 'process.platform + "-" + process.arch')/bin/opencode" "$HOME/bin/opencode"
"$HOME/bin/opencode" --version

if [[ "$(uname -s)" == Darwin ]]; then
  cd packages/desktop
  ./apps/desktop/scripts/dev.sh
fi
