#!/bin/bash
# The one issue that the daily monitor, the WebKitGTK update and the Linux
# runtime build report to.
#   tracking-issue.sh report <text>    comment on the open issue, or open it
#   tracking-issue.sh resolve <text>   comment on the open issue and close it
set -euo pipefail
action=${1:?report or resolve}
body=${2:?the text to post}
title='Daily monitor: dependency or runtime update needed'
number="$(gh api "repos/$GITHUB_REPOSITORY/issues?state=open&per_page=100" \
  --jq "map(select(.title == \"$title\")) | .[0].number // empty")"
case "$action" in
  report)
    if [[ -n "$number" ]]; then
      gh api "repos/$GITHUB_REPOSITORY/issues/$number/comments" -f body="$body" > /dev/null
    else
      gh api "repos/$GITHUB_REPOSITORY/issues" -f title="$title" -f body="$body" > /dev/null
    fi
    ;;
  resolve)
    [[ -n "$number" ]] || exit 0
    gh api "repos/$GITHUB_REPOSITORY/issues/$number/comments" -f body="$body" > /dev/null
    gh api -X PATCH "repos/$GITHUB_REPOSITORY/issues/$number" -f state=closed > /dev/null
    ;;
  *)
    echo 'Usage: tracking-issue.sh report|resolve <text>' >&2
    exit 2
    ;;
esac
