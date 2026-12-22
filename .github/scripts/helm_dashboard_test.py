"""Tests of helm_dashboard.py. Run with `python3 -m unittest discover -s .github/scripts -p 'helm_dashboard_test.py'`."""

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import helm_dashboard
from helm_dashboard import DashboardError, helm_dashboard as make

SCRIPT = Path(__file__).with_name("helm_dashboard.py")
GUIDE = "Intro.\n\n" + "\n".join(old for old, _ in helm_dashboard.GUIDE_SENTENCES)


def source(queries=("max by (pod) (spq_peers)",), legend="${labels.pod}", guide=GUIDE):
    """The smallest devnet dashboard the script accepts: a chart of `queries`, each with `legend`,
    the two numbers with thresholds it changes, the processes table and the guide."""
    return {
        "displayName": "Starknet L1 devnet",
        "annotations": {
            "eventAnnotations": [
                {
                    "displayName": "Pod crashes",
                    "filter": 'resource.labels.cluster_name="dev-01" AND '
                    'resource.labels.namespace_name="starknet-pq"',
                }
            ]
        },
        "mosaicLayout": {
            "tiles": [
                {
                    "widget": {
                        "title": "Processes reporting",
                        "scorecard": {
                            "thresholds": [{"value": 6.5, "color": "RED", "direction": "BELOW"}],
                            "timeSeriesQuery": {"prometheusQuery": "count(spq_info)"},
                        },
                    }
                },
                {
                    "widget": {
                        "title": "Payments waiting",
                        "scorecard": {
                            "thresholds": [
                                {"value": 119.5, "color": "YELLOW", "direction": "ABOVE"}
                            ],
                            "timeSeriesQuery": {
                                "prometheusQuery": "sum(spq_tx_simulator_txs_pending)"
                            },
                        },
                    }
                },
                {
                    "widget": {
                        "title": "Processes",
                        "timeSeriesTable": {
                            "dataSets": [
                                {"timeSeriesQuery": {"prometheusQuery": "max by (pod) (spq_peers)"}}
                            ],
                            "columnSettings": [
                                {"column": "pod", "visible": True},
                                {"column": "value", "displayName": "Peers", "visible": True},
                            ],
                        },
                    }
                },
                {
                    "widget": {
                        "title": "Chart",
                        "xyChart": {
                            "dataSets": [
                                {
                                    "legendTemplate": legend,
                                    "timeSeriesQuery": {"prometheusQuery": query},
                                }
                                for query in queries
                            ]
                        },
                    }
                },
                {
                    "widget": {
                        "title": "Restarts",
                        "scorecard": {
                            "timeSeriesQuery": {
                                "prometheusQuery": "sum(kubernetes_io:container_restart_count"
                                '{namespace_name="starknet-pq"})'
                            }
                        },
                    }
                },
                {"widget": {"title": "Guide", "text": {"content": guide}}},
            ]
        },
    }


def widget(dashboard, title):
    tiles = dashboard["mosaicLayout"]["tiles"]
    [found] = [tile["widget"] for tile in tiles if tile["widget"]["title"] == title]
    return found


def chart_queries(dashboard):
    data_sets = widget(dashboard, "Chart")["xyChart"]["dataSets"]
    return [data_set["timeSeriesQuery"]["prometheusQuery"] for data_set in data_sets]


class HelmDashboardTest(unittest.TestCase):
    def test_puts_location_before_pod_in_every_grouping_that_names_pod(self):
        queries = [
            "max by (pod) (spq_peers)",
            "spq_pool_txs and on (pod) spq_info",
            "sum by (pod, message) (spq_messages)",
            "sum by (message) (spq_messages) / ignoring (message) spq_total",
            "max by (location, pod) (spq_peers)",
            "max by(pod) (spq_peers) and on  (pod) spq_info",
        ]
        self.assertEqual(
            chart_queries(make(source(queries=queries))),
            [
                "max by (location, pod) (spq_peers)",
                "spq_pool_txs and on (location, pod) spq_info",
                "sum by (location, pod, message) (spq_messages)",
                "sum by (message) (spq_messages) / ignoring (message) spq_total",
                "max by (location, pod) (spq_peers)",
                "max by (location, pod) (spq_peers) and on (location, pod) spq_info",
            ],
        )

    def test_names_the_location_before_the_pod_in_legends(self):
        dashboard = make(source(legend="${labels.pod} proof failed"))
        self.assertEqual(
            widget(dashboard, "Chart")["xyChart"]["dataSets"][0]["legendTemplate"],
            "${labels.location} ${labels.pod} proof failed",
        )

    def test_moves_queries_and_annotations_to_the_chart_namespace_without_a_cluster(self):
        dashboard = make(source())
        self.assertEqual(
            widget(dashboard, "Restarts")["scorecard"]["timeSeriesQuery"]["prometheusQuery"],
            'sum(kubernetes_io:container_restart_count{namespace_name="starknet-l1"})',
        )
        self.assertEqual(
            dashboard["annotations"]["eventAnnotations"][0]["filter"],
            'resource.labels.namespace_name="starknet-l1"',
        )
        self.assertEqual(dashboard["displayName"], "Starknet L1 testnet")

    def test_names_the_region_in_the_first_column_of_a_table_of_pods(self):
        dashboard = make(source())
        self.assertEqual(
            widget(dashboard, "Processes")["timeSeriesTable"]["columnSettings"],
            [
                {"column": "location", "displayName": "Region", "visible": True},
                {"column": "pod", "visible": True},
                {"column": "value", "displayName": "Peers", "visible": True},
            ],
        )

    def test_sets_the_thresholds_and_the_guide_for_three_clusters(self):
        dashboard = make(source())
        self.assertEqual(
            widget(dashboard, "Processes reporting")["scorecard"]["thresholds"],
            [{"value": 8.5, "color": "RED", "direction": "BELOW"}],
        )
        self.assertEqual(
            widget(dashboard, "Payments waiting")["scorecard"]["thresholds"],
            [{"value": 359.5, "color": "YELLOW", "direction": "ABOVE"}],
        )
        self.assertEqual(
            widget(dashboard, "Guide")["text"]["content"],
            "Intro.\n\n" + "\n".join(new for _, new in helm_dashboard.GUIDE_SENTENCES),
        )

    def test_leaves_the_source_unchanged(self):
        original = source()
        unchanged = json.loads(json.dumps(original))
        make(original)
        self.assertEqual(original, unchanged)

    def test_refuses_a_guide_without_a_sentence_it_replaces(self):
        old = helm_dashboard.GUIDE_SENTENCES[1][0]
        with self.assertRaisesRegex(DashboardError, "0 copies"):
            make(source(guide=GUIDE.replace(old, "Reworded.")))

    def test_refuses_a_guide_with_a_sentence_twice(self):
        old = helm_dashboard.GUIDE_SENTENCES[0][0]
        with self.assertRaisesRegex(DashboardError, "2 copies"):
            make(source(guide=GUIDE + "\n" + old))

    def test_refuses_an_annotation_that_names_no_cluster(self):
        dashboard = source()
        [annotation] = dashboard["annotations"]["eventAnnotations"]
        annotation["filter"] = 'resource.labels.namespace_name="starknet-pq"'
        with self.assertRaisesRegex(DashboardError, "names no cluster"):
            make(dashboard)

    def test_refuses_a_dashboard_without_the_processes_number(self):
        dashboard = source()
        widget(dashboard, "Processes reporting")["title"] = "Processes"
        with self.assertRaisesRegex(DashboardError, "0 of the number"):
            make(dashboard)

    def test_refuses_a_threshold_that_looks_the_other_way(self):
        dashboard = source()
        [threshold] = widget(dashboard, "Payments waiting")["scorecard"]["thresholds"]
        threshold["direction"] = "BELOW"
        with self.assertRaisesRegex(DashboardError, "'Payments waiting' no longer looks above"):
            make(dashboard)

    def test_refuses_a_dashboard_without_a_table_of_pods(self):
        dashboard = source()
        [pod_column, _] = widget(dashboard, "Processes")["timeSeriesTable"]["columnSettings"]
        pod_column["column"] = "instance"
        with self.assertRaisesRegex(DashboardError, "no table has a pod column"):
            make(dashboard)

    def test_accepts_a_namespace_that_starts_with_the_source_namespace(self):
        with mock.patch.object(helm_dashboard, "NAMESPACE", "starknet-pq-staging"):
            dashboard = make(source())
        self.assertEqual(
            dashboard["annotations"]["eventAnnotations"][0]["filter"],
            'resource.labels.namespace_name="starknet-pq-staging"',
        )

    def test_refuses_queries_without_a_pod_grouping(self):
        dashboard = source(queries=["max(spq_peers)"])
        [data_set] = widget(dashboard, "Processes")["timeSeriesTable"]["dataSets"]
        data_set["timeSeriesQuery"]["prometheusQuery"] = "max(spq_peers)"
        with self.assertRaisesRegex(DashboardError, "grouping"):
            make(dashboard)

    def test_refuses_a_source_name_it_does_not_replace(self):
        dashboard = source()
        widget(dashboard, "Chart")["title"] = "Pods of starknet-pq"
        with self.assertRaisesRegex(DashboardError, "'starknet-pq' is left"):
            make(dashboard)


class CommandTest(unittest.TestCase):
    def run_script(self, root, *arguments):
        return subprocess.run(
            [sys.executable, str(SCRIPT), *arguments, str(root)], capture_output=True, text=True
        )

    def test_check_passes_on_the_file_it_writes_and_fails_on_a_stale_one(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / helm_dashboard.SOURCE).parent.mkdir(parents=True)
            (root / helm_dashboard.TARGET).parent.mkdir(parents=True)
            (root / helm_dashboard.SOURCE).write_text(json.dumps(source()), encoding="utf-8")
            self.assertEqual(self.run_script(root, "--check").returncode, 1)
            self.assertEqual(self.run_script(root).returncode, 0)
            self.assertEqual(self.run_script(root, "--check").returncode, 0)
            stale = source(queries=["max by (pod) (spq_pool_txs)"])
            (root / helm_dashboard.SOURCE).write_text(json.dumps(stale), encoding="utf-8")
            failed = self.run_script(root, "--check")
            self.assertEqual(failed.returncode, 1)
            self.assertIn("is not generated from", failed.stderr)

    def test_names_the_source_change_it_cannot_handle(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / helm_dashboard.SOURCE).parent.mkdir(parents=True)
            reworded = json.dumps(source(guide="Reworded."))
            (root / helm_dashboard.SOURCE).write_text(reworded, encoding="utf-8")
            failed = self.run_script(root)
            self.assertEqual(failed.returncode, 1)
            self.assertIn("update helm_dashboard.py", failed.stderr)
            self.assertFalse((root / helm_dashboard.TARGET).exists())


if __name__ == "__main__":
    unittest.main()
