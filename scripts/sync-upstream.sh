#!/usr/bin/env bash
# Merges danieldaeschle/rusty-teams:main into your separate `custom` branch
# without modifying `main` or any upstream PR feature branch.
set -euo pipefail

UPSTREAM_URL="${UPSTREAM_URL:-https://github.com/danieldaeschle/rusty-teams.git}"
UPSTREAM_BRANCH="${UPSTREAM_BRANCH:-main}"
TARGET_BRANCH="${TARGET_BRANCH:-custom}"

if [[ "$TARGET_BRANCH" == "main" ]]; then
  echo "Refusing to merge directly into 'main'. Keep 'main' clean for upstream PRs." >&2
  exit 1
fi

current_branch="$(git rev-parse --abbrev-ref HEAD)"
if [[ "$current_branch" != "$TARGET_BRANCH" ]]; then
  echo "You are currently on '${current_branch}', not '${TARGET_BRANCH}'." >&2
  echo "Switch first: git checkout ${TARGET_BRANCH}" >&2
  exit 1
fi

if ! git diff --quiet || ! git diff --cached --quiet; then
  echo "Working tree has uncommitted changes. Commit or stash them before syncing." >&2
  exit 1
fi

if ! git remote get-url upstream >/dev/null 2>&1; then
  echo "Adding remote 'upstream' -> ${UPSTREAM_URL}"
  git remote add upstream "$UPSTREAM_URL"
fi

echo "Fetching upstream/${UPSTREAM_BRANCH}..."
git fetch upstream "$UPSTREAM_BRANCH"

if git merge-base --is-ancestor "upstream/${UPSTREAM_BRANCH}" HEAD; then
  echo "'${TARGET_BRANCH}' is already up to date with upstream/${UPSTREAM_BRANCH}."
  exit 0
fi

echo "Merging upstream/${UPSTREAM_BRANCH} into '${TARGET_BRANCH}'..."
if ! git merge --no-edit "upstream/${UPSTREAM_BRANCH}"; then
  echo ""
  echo "Resolve the conflicts above, then run:"
  echo "  git add <resolved-files> && git commit && git push origin ${TARGET_BRANCH}"
  exit 1
fi

echo "Done! Push when ready: git push origin ${TARGET_BRANCH}"
