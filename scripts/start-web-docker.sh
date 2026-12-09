#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
set -euo pipefail
cd "$(dirname "$0")/.."

if [[ "${1:-}" == "--help" && $# -eq 1 ]]; then
  echo "Usage: PORT=8080 scripts/start-web-docker.sh"
  echo "Build the web release locally, package it into Docker, and serve it on localhost."
  exit 0
fi
if [[ $# -ne 0 ]]; then
  echo "Usage: PORT=8080 scripts/start-web-docker.sh" >&2
  exit 2
fi

port="${PORT:-8080}"
if [[ ! "$port" =~ ^[1-9][0-9]{0,4}$ ]] || (( port > 65535 )); then
  echo "PORT must be an integer between 1 and 65535." >&2
  exit 2
fi

image=ibis-office-web:local
container=ibis-office-web
label=com.ibis-office.web.managed
docker info >/dev/null
if [[ -n "$(docker container ls -aq --filter "name=^/${container}$")" ]]; then
  if [[ "$(docker inspect --type container -f "{{ index .Config.Labels \"$label\" }}" "$container")" != true ]]; then
    echo "A container named $container already exists and was not created by this script." >&2
    exit 1
  fi
fi

bash scripts/start-web.sh --build-only
version=$(awk -F '\t' '$1 == "wasm" { sub(/\r$/, "", $2); print $2; exit }' crates/build-version.txt)
bash scripts/package-web.sh "$version"

context=$(mktemp -d)
trap 'rm -rf "$context"' EXIT
unzip -q "target/dist/ibisOffice-$version-Web.zip" -d "$context/site"
cp scripts/web-docker.nginx.conf "$context/default.conf"
docker build --tag "$image" -f - "$context" <<'DOCKERFILE'
FROM nginx:1.30-alpine
COPY site/ /usr/share/nginx/html/
COPY default.conf /etc/nginx/conf.d/default.conf
DOCKERFILE

if [[ -n "$(docker container ls -aq --filter "name=^/${container}$" --filter "label=$label=true")" ]]; then
  docker rm -f "$container" >/dev/null
fi
docker run --detach --name "$container" --label "$label=true" \
  --publish "127.0.0.1:$port:80" "$image" >/dev/null
echo "Open http://localhost:$port/"
