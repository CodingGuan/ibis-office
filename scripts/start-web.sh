#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
set -euo pipefail
cd "$(dirname "$0")/.."

if [[ "${1:-}" == "--help" && $# -eq 1 ]]; then
  echo "Usage: PORT=8080 scripts/start-web.sh [--build-only]"
  echo "Build the browser release from local source and serve it on localhost."
  exit 0
fi
build_only=false
if [[ "${1:-}" == "--build-only" && $# -eq 1 ]]; then
  build_only=true
elif [[ $# -ne 0 ]]; then
  echo "Usage: PORT=8080 scripts/start-web.sh [--build-only]" >&2
  exit 2
fi

for command in git rustup cargo node npm python3 unzip; do
  if ! command -v "$command" >/dev/null; then
    echo "Required command not found: $command" >&2
    exit 1
  fi
done

port="${PORT:-8080}"
if ! "$build_only"; then
  python3 - "$port" <<'PY'
import socket
import sys

try:
    port = int(sys.argv[1])
    if not 1 <= port <= 65535:
        raise ValueError
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", port))
except ValueError:
    sys.exit("PORT must be an integer between 1 and 65535.")
except OSError as error:
    sys.exit(f"Cannot listen on 127.0.0.1:{port}: {error}. Set PORT to a free port.")
PY
fi

# Initialize missing submodules without changing the checked-out local revisions.
submodules=$(git submodule status)
while read -r revision path _; do
  if [[ "$revision" == -* ]]; then
    git submodule update --init --recursive -- "$path"
  fi
done <<< "$submodules"

bindgen_version=$(awk -F '"' '$1 == "name = " && $2 == "wasm-bindgen" { getline; print $2; exit }' Cargo.lock)
if [[ -z "$bindgen_version" ]]; then
  echo "Cannot determine the wasm-bindgen version from Cargo.lock." >&2
  exit 1
fi
export PATH="${CARGO_HOME:-$HOME/.cargo}/bin:$PATH"
if [[ "$(wasm-bindgen --version 2>/dev/null || true)" != "wasm-bindgen $bindgen_version" ]]; then
  # Install separately so a different version already on the machine is preserved.
  bindgen_root="$PWD/target/web-tools/wasm-bindgen-$bindgen_version"
  export PATH="$bindgen_root/bin:$PATH"
  if [[ "$(wasm-bindgen --version 2>/dev/null || true)" != "wasm-bindgen $bindgen_version" ]]; then
    cargo install --root "$bindgen_root" --locked --version "$bindgen_version" wasm-bindgen-cli
  fi
fi

npm ci
bash scripts/build-web.sh --release
if "$build_only"; then
  exit 0
fi
echo "Open http://localhost:$port/ (press Ctrl+C to stop)."
exec python3 -m http.server "$port" --bind 127.0.0.1 --directory www
