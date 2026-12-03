#!/usr/bin/env bash
# Publish build/docs to Cloudflare. After deploying a new search snapshot,
# pass --with-search-config to publish its cache version and search key too.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

[ -s build/docs/sitemap.xml ] || { echo "Run pnpm run build first." >&2; exit 1; }
task --dir "$(git rev-parse --show-toplevel)" release:unmodified

if [ "$#" = 0 ]; then
  exec pnpm exec wrangler deploy --keep-vars
fi
if [ "$#" != 1 ] || [ "$1" != --with-search-config ]; then
  echo "Usage: pnpm run deploy:docs:site [--with-search-config]" >&2
  exit 2
fi

version="$(cat search/snapshot/VERSION)"
if [ -f search/.env ]; then
  . ./search/.env
fi
: "${DOCS_SEARCH_KEY:?set DOCS_SEARCH_KEY to the key in the deployed search index}"
worker_secrets="$(mktemp)"
trap 'rm -f "$worker_secrets"' EXIT
printf 'DOCS_SEARCH_KEY=%s\n' "$DOCS_SEARCH_KEY" > "$worker_secrets"
pnpm exec wrangler deploy --keep-vars --secrets-file "$worker_secrets" --var "SEARCH_INDEX_VERSION:$version"
