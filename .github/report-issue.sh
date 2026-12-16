#!/usr/bin/env bash
# Runs a check and reports it in an issue: opens one when the check fails,
# updates it when the output changes, closes it when the check passes. A check
# that cannot run (no network, say) counts as failed, so it is not missed.
#
# usage: report-issue.sh <issue title> <command> [args...]
# Needs GH_TOKEN with issues: write.
set -euo pipefail
title=$1
shift

report=$(mktemp)
status=0
"$@" >"$report" 2>&1 || status=$?
cat "$report"

# By creator: anyone can open an issue with the same title. Not `gh issue list
# --app github-actions`, which finds nothing.
issue=$(gh api "repos/$GITHUB_REPOSITORY/issues?creator=github-actions%5Bbot%5D&per_page=100" |
  jq -r --arg title "$title" 'map(select(.title == $title))[0].number // empty')

if [ "$status" -eq 0 ]; then
  [ -z "$issue" ] || gh issue close "$issue" --comment "The check passes again."
  exit
fi

# Indented, so that the output cannot end the code block.
# shortcut: cut at 50000 bytes because an issue holds 65536 characters. The run
# log has the rest. Send one issue per finding if that ever gets reached.
body="The scheduled \`$GITHUB_WORKFLOW\` workflow found this on \`main\`. This issue closes itself once the check passes.

$(head -c 50000 "$report" | sed 's/^/    /')"

if [ -z "$issue" ]; then
  gh issue create --title "$title" --body "$body"
elif [ "$(gh issue view "$issue" --json body --jq .body)" != "$body" ]; then
  gh issue edit "$issue" --body "$body"
  # An edit notifies nobody.
  gh issue comment "$issue" --body "The output changed, see the description."
fi
