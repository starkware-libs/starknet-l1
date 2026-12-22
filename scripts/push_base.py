"""Choose a local comparison base for a push to an existing stacked PR."""

import json
import re
import subprocess
import sys

# Read the live ref. The PR's baseRefOid can still name a previous tip after a parent push.
QUERY = """
query($owner: String!, $name: String!, $branch: String!) {
  repository(owner: $owner, name: $name) {
    pullRequests(first: 2, states: OPEN, headRefName: $branch) {
      nodes { headRefName isCrossRepository baseRef { name target { oid } } }
    }
  }
}
"""
GITHUB = re.compile(r"(?:https://github\.com/|git@github\.com:|ssh://git@github\.com/)([\w.-]+)/([\w.-]+?)(?:\.git)?/?")


def output(*command):
    return subprocess.run(command, capture_output=True, text=True, check=True, timeout=4).stdout.strip()


def pr_base(remote, refspec):
    """Return the verified parent commit, or None to compare the whole branch with main."""
    if remote != "origin":
        return None
    destination = refspec.partition(":")[2]
    if not destination:
        # A configured push refspec can redirect an unqualified HEAD.
        if output("git", "config", "--default", "", "--get", "remote.origin.push"):
            return None
        destination = output("git", "symbolic-ref", "--quiet", "HEAD")
    if destination.startswith("refs/") and not destination.startswith("refs/heads/"):
        return None
    branch = destination.removeprefix("refs/heads/")
    url = output("git", "remote", "get-url", "--push", "--all", "origin")
    repository = GITHUB.fullmatch(url)
    if not repository or url != output("git", "remote", "get-url", "origin"):
        return None
    owner, name = repository.groups()
    response = json.loads(output(
        "gh", "api", "graphql", "--hostname", "github.com", "-f", f"query={QUERY}",
        "-f", f"owner={owner}", "-f", f"name={name}", "-f", f"branch={branch}",
    ))
    if response.get("errors"):
        return None
    requests = response["data"]["repository"]["pullRequests"]["nodes"]
    if len(requests) != 1:
        return None
    request = requests[0]
    if request["headRefName"] != branch or request["isCrossRepository"] is not False:
        return None
    base = request["baseRef"]
    if not base or base["name"] in ("main", branch):
        return None
    commit = base["target"]["oid"]
    if not re.fullmatch("[0-9a-f]{40}", commit) or commit == output("git", "rev-parse", "HEAD"):
        return None
    output("git", "merge-base", "--is-ancestor", commit, "HEAD")
    return commit


if __name__ == "__main__":
    try:
        base = pr_base(*sys.argv[1:])
    except (OSError, subprocess.SubprocessError, ValueError, TypeError, KeyError, AttributeError):
        # Missing credentials, network or local history must never narrow the selection.
        base = None
    print(base or "origin/main")
