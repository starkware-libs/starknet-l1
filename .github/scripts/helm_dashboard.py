#!/usr/bin/env python3
"""Writes the Helm chart's Cloud Monitoring dashboard from the single-cluster devnet's.

`deploy/k8s/dashboard.json` is the one dashboard anyone edits. The chart deploys one cluster's
part of a devnet spread over several, where every cluster has a pod of the same name, so its
dashboard, `deploy/helm/starknet-l1/dashboard.json`, is that file with these changes:
  - every `by (...)` and `on (...)` that names `pod` names `location` before it, and every
    legend that shows `${labels.pod}` shows `${labels.location}` before it;
  - the namespace is `starknet-l1`, in the queries and the event annotations, which no longer
    name a cluster;
  - the processes table has a column of the location, the region, before the pod;
  - the title, the thresholds of "Processes reporting" and "Payments waiting", which count
    every cluster's processes and payments, and the guide's sentences about the deployment.
A step that does not find what it changes fails, so a change to the source that this script
does not know of stops CI rather than leaving the chart's copy stale.

Usage: helm_dashboard.py [--check] [repository root, default the current directory]. Writes
the chart's file, or with `--check` exits 1 when it differs from what this script writes.
"""

import argparse
import copy
import json
import re
import sys
from pathlib import Path

SOURCE = "deploy/k8s/dashboard.json"
TARGET = "deploy/helm/starknet-l1/dashboard.json"

SOURCE_NAMESPACE = "starknet-pq"
# The namespace the chart is installed in, the same in every cluster.
NAMESPACE = "starknet-l1"
DISPLAY_NAME = "Starknet L1 testnet"
CLUSTERS = 3
# The guide's word for CLUSTERS: change it with it.
CLUSTERS_IN_WORDS = "three"
# Each cluster has a producer, its miner and a transaction simulator.
PROCESSES_EXPECTED = 3 * CLUSTERS
# The source's yellow for one transaction simulator: three blocks of 20 seconds at its default
# rate of 2 payments per second. "Payments waiting" adds up the simulators of every cluster.
SIMULATOR_PAYMENTS_WAITING = 120
# Each number's title, the direction its threshold looks in, and the whole number it turns at.
THRESHOLDS = [
    ("Processes reporting", "BELOW", PROCESSES_EXPECTED),
    ("Payments waiting", "ABOVE", SIMULATOR_PAYMENTS_WAITING * CLUSTERS),
]
# A table that names the pod in a column names the location first: every cluster has a pod of
# each name.
LOCATION_COLUMN = {"column": "location", "displayName": "Region", "visible": True}

# Each annotation filter of the source starts with this, which names the devnet's one cluster.
CLUSTER_CLAUSE = re.compile(r'^resource\.labels\.cluster_name="[^"]*" AND ')
# PromQL allows any space, or none, between `by` or `on` and its labels.
GROUPING = re.compile(r"\b(by|on)\s*\(([^)]*)\)")
POD_LEGEND = "${labels.pod}"
# Sentences of the guide (the text tile, in Markdown) about the deployment: each is in the source
# exactly once and is replaced by the chart's. A name in angle brackets is in a code span, which
# Markdown does not read as a tag.
GUIDE_SENTENCES = [
    (
        "The nodes are producer-0, producer-1, producer-2 and tx-simulator-0; the producers also "
        "serve the API.",
        "Each cluster runs a producer, `<release>-producer-0`, which also serves the API, and a "
        "transaction simulator, `<release>-simulator-0`. Every cluster has pods of the same names, "
        "so a row or a line is named by its location, the cluster's region, and its pod.",
    ),
    (
        "how many processes Prometheus scrapes. 7 for the nodes and the miners, 8 with the "
        "prover, 9 with the syncer too. Red below 7.",
        f"how many processes Prometheus scrapes. {PROCESSES_EXPECTED} for {CLUSTERS_IN_WORDS} "
        "clusters: the producers, their miners and the transaction simulators, more with the "
        f"prover and the syncer. Red below {PROCESSES_EXPECTED}.",
    ),
    (
        f"every pod of the namespace {SOURCE_NAMESPACE}.",
        f"every pod of the namespace {NAMESPACE}, in every cluster.",
    ),
    (
        "A producer sees the other two producers and the transaction simulator.",
        "A producer sees the other producers and every cluster's transaction simulator.",
    ),
    (
        "Yellow from 120, which is three blocks of 20 seconds at the default rate of 2 payments "
        "per second.",
        f"Yellow from {SIMULATOR_PAYMENTS_WAITING * CLUSTERS}, which is three blocks of 20 seconds "
        f"at the default rate of 2 payments per second, for each of the {CLUSTERS_IN_WORDS} "
        "simulators.",
    ),
]
# Names of the devnet that must not reach the chart's file, whole: not part of a longer name,
# such as another namespace that starts with the source's.
SOURCE_ONLY_NAMES = [
    re.compile(rf"(?<![\w-]){re.escape(name)}(?![\w-])") for name in (SOURCE_NAMESPACE, "dev-01")
]


class DashboardError(Exception):
    """The source has changed in a way this script does not handle."""


def helm_dashboard(source):
    """The chart's dashboard, a dict, made from `source`, the parsed devnet dashboard."""
    dashboard = copy.deepcopy(source)
    dashboard["displayName"] = DISPLAY_NAME
    rewrite_annotations(dashboard)
    widgets = [tile["widget"] for tile in dashboard["mosaicLayout"]["tiles"]]
    counts = {"grouping": 0, "legend": 0, "namespace": 0}
    for data_set in each_data_set(widgets):
        query = data_set.get("timeSeriesQuery", {})
        if "prometheusQuery" in query:
            query["prometheusQuery"] = rewrite_query(query["prometheusQuery"], counts)
        if POD_LEGEND in data_set.get("legendTemplate", ""):
            data_set["legendTemplate"] = data_set["legendTemplate"].replace(
                POD_LEGEND, "${labels.location} " + POD_LEGEND
            )
            counts["legend"] += 1
    for kind, count in counts.items():
        if count == 0:
            raise DashboardError(f"no query or legend has a {kind} to change")
    add_location_columns(widgets)
    set_thresholds(widgets)
    rewrite_guide(widgets)
    text = render(dashboard)
    for name in SOURCE_ONLY_NAMES:
        if left := name.search(text):
            raise DashboardError(f"{left.group(0)!r} is left in the chart's dashboard")
    return dashboard


def rewrite_annotations(dashboard):
    annotations = dashboard["annotations"]["eventAnnotations"]
    if not annotations:
        raise DashboardError("the source has no event annotations")
    for annotation in annotations:
        cluster_free, found = CLUSTER_CLAUSE.subn("", annotation["filter"])
        if found != 1:
            raise DashboardError(f"annotation {annotation['displayName']!r} names no cluster")
        annotation["filter"] = replace_namespace(cluster_free)


def rewrite_query(query, counts):
    def with_location(match):
        labels = [label.strip() for label in match.group(2).split(",")]
        if "pod" not in labels or "location" in labels:
            return match.group(0)
        counts["grouping"] += 1
        labels.insert(labels.index("pod"), "location")
        return f"{match.group(1)} ({', '.join(labels)})"

    rewritten = GROUPING.sub(with_location, query)
    if SOURCE_NAMESPACE in rewritten:
        counts["namespace"] += 1
        rewritten = replace_namespace(rewritten)
    return rewritten


def replace_namespace(text):
    """Returns `text` with the source's namespace, quoted or as a path segment, replaced by the
    chart's."""
    for template in ('"{}"', "/namespaces/{}/"):
        text = text.replace(template.format(SOURCE_NAMESPACE), template.format(NAMESPACE))
    return text


def add_location_columns(widgets):
    tables = [widget["timeSeriesTable"] for widget in widgets if "timeSeriesTable" in widget]
    added = 0
    for table in tables:
        columns = [setting["column"] for setting in table.get("columnSettings", [])]
        if "pod" in columns and "location" not in columns:
            table["columnSettings"].insert(0, dict(LOCATION_COLUMN))
            added += 1
    if added == 0:
        raise DashboardError("no table has a pod column to name the location before")


def set_thresholds(widgets):
    for title, direction, whole_number in THRESHOLDS:
        scorecard = only(
            [widget["scorecard"] for widget in widgets if widget.get("title") == title],
            f"number titled {title!r}",
        )
        threshold = only(scorecard.get("thresholds", []), f"threshold of {title!r}")
        if threshold["direction"] != direction:
            raise DashboardError(f"{title!r} no longer looks {direction.lower()} its threshold")
        # Half a step before the whole number, as the source's thresholds are.
        threshold["value"] = whole_number - 0.5


def rewrite_guide(widgets):
    text = only([widget["text"] for widget in widgets if "text" in widget], "text tile")
    content = text["content"]
    for old, new in GUIDE_SENTENCES:
        found = content.count(old)
        if found != 1:
            raise DashboardError(f"the guide has {found} copies of {old!r}, not one")
        content = content.replace(old, new)
    text["content"] = content


def only(items, what):
    """The one item of `items`, which should hold one `what`."""
    if len(items) != 1:
        raise DashboardError(f"the source has {len(items)} of the {what}, not one")
    return items[0]


def each_data_set(widgets):
    for widget in widgets:
        for kind in ("xyChart", "timeSeriesTable"):
            yield from widget.get(kind, {}).get("dataSets", [])
        if "scorecard" in widget:
            yield widget["scorecard"]


def render(dashboard):
    """The file's text, in the source's format."""
    return json.dumps(dashboard, indent=2, ensure_ascii=False) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--check", action="store_true", help="fail when the file is not current")
    parser.add_argument("root", nargs="?", default=".")
    arguments = parser.parse_args()
    root = Path(arguments.root)
    source = json.loads((root / SOURCE).read_text(encoding="utf-8"))
    try:
        expected = render(helm_dashboard(source))
    except DashboardError as error:
        print(f"{SOURCE}: {error}; update {Path(__file__).name}", file=sys.stderr)
        return 1
    target = root / TARGET
    if not arguments.check:
        target.write_text(expected, encoding="utf-8")
        return 0
    if not target.exists() or target.read_text(encoding="utf-8") != expected:
        print(
            f"{TARGET} is not generated from {SOURCE}: "
            f"run python3 .github/scripts/{Path(__file__).name}",
            file=sys.stderr,
        )
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
