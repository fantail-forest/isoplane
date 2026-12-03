#!/usr/bin/env bash
# Deploy the prepared search snapshot to Fly. Run after pnpm run search:index.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")"

if [ -f .env ]; then
  set -a
  # shellcheck disable=SC1091
  . ./.env
  set +a
fi
: "${DOCS_SEARCH_KEY:?set DOCS_SEARCH_KEY in search/.env to the value build-index.sh was given}"
app="$(sed -n 's/^app = "\(.*\)"$/\1/p' fly.toml)"
[ -s snapshot/VERSION ] || { echo "no snapshot; run pnpm run search:index first" >&2; exit 1; }

# Nothing is deployed from a tree that differs from its commit, as it does when the site build
# regenerated a stale reference page.
task --dir "$(git rev-parse --show-toplevel)" release:unmodified

app_exists=$(flyctl apps list --json | jq --arg app "$app" 'any(.[]; .Name == $app)')
if [ "$app_exists" = false ]; then
  flyctl apps create "$app" --yes
fi

# The admin key is generated once and never read by anything in this repo;
# Typesense needs one to start. The search-only key may change with .env.
fly_secrets="DOCS_SEARCH_KEY=$DOCS_SEARCH_KEY"
has_admin_key=$(flyctl secrets list --app "$app" --json | jq 'any(.[]; .name == "TYPESENSE_API_KEY")')
if [ "$has_admin_key" = false ]; then
  fly_secrets="$fly_secrets
TYPESENSE_API_KEY=$(openssl rand -hex 24)"
fi
printf '%s\n' "$fly_secrets" | flyctl secrets import --app "$app" --stage
flyctl deploy --ha=false
