#!/usr/bin/env bash
# Prepare a clean deployment commit from the selected source and saved snapshots.
# Usage: scripts/prepare-deployment.sh [next|RELEASE_VERSION]
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
site=docs/userdocs
state=refs/heads/docs-snapshots
snapshots=("$site/versioned_docs" "$site/versioned_sidebars" "$site/versions.json")
if [[ $# -gt 0 ]]; then snapshots+=("$site/since.json"); fi

# Check the remote separately so a failed fetch cannot look like a first deploy.
remote=$(git ls-remote --heads origin "$state")
parents=(-p HEAD)
if [[ -n "$remote" ]]; then
  git fetch --no-tags origin "$state"
  previous=$(git rev-parse FETCH_HEAD)
  git restore --source="$previous" --staged --worktree -- "${snapshots[@]}"
  parents+=(-p "$previous")
fi

if [[ $# -gt 0 ]]; then
  pnpm --dir "$site" run snapshot "$1"
  git add -- "${snapshots[@]}" "$site/docs"
fi

# The deployment checks the build against this tree. Its parents record the
# source revision and let a normal fast-forward push retain earlier snapshots.
tree=$(git write-tree)
commit=$(git -c user.name=github-actions -c user.email=github-actions@users.noreply.github.com \
  commit-tree "$tree" "${parents[@]}" -m "docs(site): prepare ${1:-saved} snapshot from $(git rev-parse --short HEAD)")
git checkout --detach "$commit"
