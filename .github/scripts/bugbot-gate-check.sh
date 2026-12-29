#!/usr/bin/env bash
# Fails (exit 1) if PR $PR_NUMBER has a review thread that is unresolved, not outdated (GitHub
# marks a thread outdated once its anchored lines change), and opened by either
#   - cursor[bot] at any severity but Low (Bugbot puts "**<Severity> Severity**" in every finding
#     body; only a body with the Low marker and no other severity's passes, so one that quotes
#     another finding's marker blocks, and so does a change of that wording), or
#   - Starky, at any level: Starky findings carry no severity, so every one blocks. Threads by
#     either of Starky's logins, starky-lib-bot[bot] and starky-bot[bot], count.
#
# Requires env: GH_TOKEN, OWNER, REPO, PR_NUMBER.
set -euo pipefail

: "${OWNER:?OWNER is required}"
: "${REPO:?REPO is required}"
: "${PR_NUMBER:?PR_NUMBER is required}"

query='
query($owner: String!, $repo: String!, $number: Int!, $after: String) {
  repository(owner: $owner, name: $repo) {
    pullRequest(number: $number) {
      reviewThreads(first: 100, after: $after) {
        pageInfo { hasNextPage endCursor }
        nodes {
          isResolved
          isOutdated
          comments(first: 1) {
            nodes { author { login } body url }
          }
        }
      }
    }
  }
}'

threads='[]'
after='null'
while :; do
  page=$(gh api graphql -f query="$query" -F owner="$OWNER" -F repo="$REPO" -F number="$PR_NUMBER" -F after="$after")
  # Fail closed: an unreadable PR must not count as "no findings".
  if [ "$(echo "$page" | jq -r '.data.repository.pullRequest // "null"')" = "null" ]; then
    echo "::error::Bugbot Gate could not read review threads for PR #$PR_NUMBER (null GraphQL response)."
    echo "$page" | jq -r '.errors[]?.message | "  graphql error: " + .' >&2 || true
    exit 1
  fi
  # Both arrays go through stdin: a large thread payload passed via --argjson exceeds the
  # per-argument size limit.
  threads=$(printf '%s\n%s\n' "$threads" "$(echo "$page" | jq '.data.repository.pullRequest.reviewThreads.nodes // []')" | jq -s '.[0] + .[1]')
  hasNext=$(echo "$page" | jq -r '.data.repository.pullRequest.reviewThreads.pageInfo.hasNextPage')
  after=$(echo "$page" | jq -r '.data.repository.pullRequest.reviewThreads.pageInfo.endCursor')
  [ "$hasNext" = "true" ] || break
done

# Starky's GraphQL logins: a thread opened by either blocks.
starky='["starky-lib-bot", "starky-bot"]'

blocking=$(echo "$threads" | jq --argjson starky "$starky" '
  [ .[]
    | select(.isResolved == false and .isOutdated == false)
    # Exact GraphQL logins of Cursor Bugbot and Starky. author can be null (deleted account), and
    # a null passed to test() aborts jq, so default both fields to "".
    | (.comments.nodes[0].author.login // "") as $login
    | (.comments.nodes[0].body // "") as $body
    | select(
        ($login == "cursor" and ($body
          | test("\\*\\*(Critical|High|Medium) Severity\\*\\*")
            or (test("\\*\\*Low Severity\\*\\*") | not)))
        or any($starky[]; . == $login)
      )
  ]')

count=$(echo "$blocking" | jq 'length')
if [ "$count" -gt 0 ]; then
  echo "::error::$count unresolved blocking review finding(s) on PR #$PR_NUMBER (Cursor Bugbot not of Low severity, or any Starky)."
  {
    echo "PR #$PR_NUMBER: $count unresolved blocking review finding(s):"
    # Bugbot titles are "### <title>"; Starky's are a leading "**<title>**" line.
    echo "$blocking" | jq -r --argjson starky "$starky" '.[]
      | .comments.nodes[0] as $comment
      | ($comment.author.login // "") as $login
      | (if any($starky[]; . == $login) then "Starky" else "Bugbot" end) as $reviewer
      | ($comment.body // "" | (try capture("### (?<title>.*)").title catch null)
          // (try capture("^\\*\\*(?<title>[^\n]*)\\*\\*").title catch null)
          // "finding") as $title
      | "- [" + $reviewer + "] " + $title + " — " + $comment.url'
    echo "Fix and resolve each thread, or reply with a NOT-A-BUG rationale and resolve it."
    echo "Resolving a thread does not rerun this check; rerun it afterwards (see AGENTS.md)."
  } >> "$GITHUB_STEP_SUMMARY"
  exit 1
fi

echo "No unresolved blocking review finding on PR #$PR_NUMBER (Cursor Bugbot not of Low severity, or any Starky)." >> "$GITHUB_STEP_SUMMARY"
