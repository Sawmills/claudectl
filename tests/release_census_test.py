"""Drive scripts/release_census.py through its command line."""

from datetime import datetime
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts/release_census.py"
FIXTURE = ROOT / "tests/fixtures/release-census/20261212-v0.1.60"
START = "2026-12-12T07:00:41Z"


class CheckTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.inputs = Path(directory.name) / "inputs"
        shutil.copytree(FIXTURE, self.inputs)

    def check(self, cutoff, *extra):
        return subprocess.run(
            [
                sys.executable,
                str(SCRIPT),
                "check",
                "--start",
                str(self.inputs / "start.json"),
                "--receipts",
                str(self.inputs / "receipts"),
                "--dispositions",
                str(self.inputs / "dispositions.json"),
                "--target",
                "0.1.60",
                "--since",
                START,
                "--cutoff",
                cutoff,
                *extra,
            ],
            capture_output=True,
            text=True,
            check=False,
        )

    def row(self, result, tab):
        rows = [line.split() for line in result.stdout.splitlines()]
        found = [row for row in rows if row and row[0] == tab]
        self.assertEqual(len(found), 1, result.stdout + result.stderr)
        return found[0]

    def test_a_missing_receipt_keeps_the_roll_open_despite_newer_tabs(self):
        (self.inputs / "receipts/roll160-t1014-20261212.log").unlink()

        result = self.check(
            "2026-12-13T01:14:00Z", "--current", str(self.inputs / "later.json")
        )

        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertEqual(
            self.row(result, "t1014")[:5],
            ["t1014", "73012", "server", "run", "0.1.59"],
        )
        self.assertEqual(self.row(result, "t1014")[5], "missing")
        self.assertIn("eligible starting tabs on 0.1.60: 7 of 8\n", result.stdout)
        self.assertIn("later arrivals: 3 (3 on 0.1.60)", result.stdout)
        self.assertIn("result: OPEN\n", result.stdout)

    def test_the_replay_follows_the_recorded_counts_to_completion(self):
        counts = {}
        for clock in ("08:56:39", "10:02:05", "10:13:35", "10:14:20"):
            result = self.check("2026-12-12T" + clock + "Z")
            summary = [
                line for line in result.stdout.splitlines() if line.startswith("eligible")
            ]
            counts[clock] = (result.returncode, summary)

        self.assertEqual(
            counts,
            {
                "08:56:39": (1, ["eligible starting tabs on 0.1.60: 6 of 8"]),
                "10:02:05": (1, ["eligible starting tabs on 0.1.60: 7 of 8"]),
                "10:13:35": (1, ["eligible starting tabs on 0.1.60: 7 of 8"]),
                "10:14:20": (0, ["eligible starting tabs on 0.1.60: 8 of 8"]),
            },
        )
        self.assertEqual(
            self.row(self.check("2026-12-12T10:13:35Z"), "t1014")[4:6],
            ["0.1.59", "missing"],
        )

    def test_the_complete_roll_lists_each_tab_in_receipt_order(self):
        result = self.check("2026-12-12T10:14:20Z")

        lines = result.stdout.splitlines()
        self.assertEqual(
            [line.split()[0] for line in lines[3:12]],
            ["t73q", "t1g9", "t1mf", "t1hd", "t1cf", "t1mm", "t704", "t1014", "t39s"],
        )
        self.assertEqual(
            self.row(result, "t1014")[:9],
            ["t1014", "73012", "server", "run", "0.1.59", "rolled",
             "2026-12-12T10:14:20Z", "new", "PID"],
        )
        self.assertEqual(self.row(result, "t1014")[9], "23550")
        self.assertEqual(self.row(result, "t39s")[4], "exempt")
        self.assertEqual(
            lines[12:],
            [
                "eligible starting tabs on 0.1.60: 8 of 8",
                "exemptions: 1",
                "retirements: 0",
                "open: 0",
                "elapsed: 3h13m39s",
                "result: COMPLETE",
            ],
        )

    def test_the_same_inputs_and_cutoff_give_the_same_output(self):
        (self.inputs / "receipts/roll160-t1014-20261212.log").unlink()
        current = ("--current", str(self.inputs / "later.json"))
        first = self.check("2026-12-13T01:14:00Z", *current)
        second = self.check("2026-12-13T01:14:00Z", *current)

        self.assertEqual(
            (first.returncode, first.stdout), (second.returncode, second.stdout)
        )
        self.assertIn("result: OPEN\n", first.stdout)

    def test_a_receipt_bound_to_another_pid_is_a_conflict(self):
        log = self.inputs / "receipts/roll160-t1014-20261212.log"
        log.write_text(log.read_text().replace("old=73012", "old=73013"))

        result = self.check("2026-12-12T10:14:20Z")

        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertEqual(self.row(result, "t1014")[5], "conflict")
        self.assertIn("ARMED row binds PID 73013", result.stdout)
        self.assertIn("result: OPEN\n", result.stdout)

    def test_a_log_named_for_another_tab_is_a_conflict(self):
        receipts = self.inputs / "receipts"
        (receipts / "roll160-t1014-20261212.log").rename(
            receipts / "roll160-t704b-20261212.log"
        )

        result = self.check("2026-12-12T10:14:20Z")

        self.assertEqual(self.row(result, "t1014")[5], "conflict")
        self.assertEqual(result.returncode, 1)

    def test_a_receipt_for_another_version_does_not_close_the_tab(self):
        log = self.inputs / "receipts/roll160-t1014-20261212.log"
        log.write_text(log.read_text().replace("ver=0.1.60", "ver=0.1.59"))

        result = self.check("2026-12-12T10:14:20Z")

        self.assertEqual(self.row(result, "t1014")[5], "missing")
        self.assertIn("NEW wrapper row loaded 0.1.59", result.stdout)
        self.assertEqual(result.returncode, 1)

    def test_a_tab_without_its_exemption_is_open(self):
        (self.inputs / "dispositions.json").write_text(
            json.dumps({"schema": 1, "dispositions": []})
        )

        result = self.check("2026-12-12T10:14:20Z")

        self.assertEqual(self.row(result, "t39s")[4], "missing")
        self.assertIn("eligible starting tabs on 0.1.60: 8 of 9\n", result.stdout)
        self.assertEqual(result.returncode, 1)

    def test_an_exemption_for_another_pid_is_a_conflict(self):
        path = self.inputs / "dispositions.json"
        path.write_text(path.read_text().replace("11934", "11935"))

        result = self.check("2026-12-12T10:14:20Z")

        self.assertEqual(self.row(result, "t39s")[4], "conflict")
        self.assertEqual(result.returncode, 1)

    def test_a_recorded_retirement_closes_a_tab_without_a_receipt(self):
        (self.inputs / "receipts/roll160-t1014-20261212.log").unlink()
        path = self.inputs / "dispositions.json"
        records = json.loads(path.read_text())
        records["dispositions"].append(
            {
                "tab": "t1014",
                "pid": 73012,
                "kind": "retirement",
                "at": "2026-12-12T10:10:00Z",
                "owner": "Guide hc:t1mm",
                "reason": "terminal removed",
            }
        )
        path.write_text(json.dumps(records))

        early = self.check("2026-12-12T10:09:59Z")
        late = self.check("2026-12-12T10:10:00Z")

        self.assertEqual(self.row(early, "t1014")[5], "missing")
        self.assertEqual(self.row(late, "t1014")[5], "retired")
        self.assertIn("eligible starting tabs on 0.1.60: 7 of 7\n", late.stdout)
        self.assertIn("retirements: 1\n", late.stdout)
        self.assertIn("elapsed: 3h01m17s\n", late.stdout)
        self.assertEqual(late.returncode, 0)

    def test_an_unknown_tab_in_the_starting_snapshot_is_open(self):
        path = self.inputs / "start.json"
        path.write_text(path.read_text().replace('"t1014"', '"unknown"'))

        result = self.check("2026-12-12T10:14:20Z")

        self.assertEqual(self.row(result, "unknown")[5], "unknown")
        self.assertIn("eligible starting tabs on 0.1.60: 7 of 8\n", result.stdout)
        self.assertEqual(result.returncode, 1)

    def test_a_starting_pid_seen_after_its_receipt_is_a_conflict(self):
        path = self.inputs / "later.json"
        path.write_text(
            path.read_text().replace('"pid": 23550', '"pid": 73012')
        )

        result = self.check("2026-12-13T01:14:00Z", "--current", str(path))

        self.assertEqual(self.row(result, "t1014")[5], "conflict")
        self.assertEqual(result.returncode, 1)

    def test_a_receipt_older_than_the_starting_snapshot_is_a_conflict(self):
        log = self.inputs / "receipts/roll160-t1014-20261212.log"
        log.write_text(log.read_text().replace("T10:14:20Z", "T07:00:40Z"))

        result = self.check("2026-12-12T10:14:20Z")

        self.assertEqual(self.row(result, "t1014")[5], "conflict")
        self.assertEqual(result.returncode, 1)

    def test_a_census_from_after_the_cutoff_is_refused(self):
        result = self.check(
            "2026-12-12T10:14:20Z", "--current", str(self.inputs / "later.json")
        )

        self.assertEqual(result.returncode, 2)
        self.assertEqual(result.stdout, "")
        self.assertIn("--current was captured after --cutoff", result.stderr)

    def test_later_arrivals_are_counted_apart_from_a_complete_roll(self):
        result = self.check(
            "2026-12-13T01:14:00Z", "--current", str(self.inputs / "later.json")
        )

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("eligible starting tabs on 0.1.60: 8 of 8\n", result.stdout)
        self.assertIn(
            "later arrivals: 3 (3 on 0.1.60) at 2026-12-13T01:14:00Z: t10kk t10mj t10mm\n",
            result.stdout,
        )
        self.assertIn("elapsed: 3h13m39s\n", result.stdout)

    def rewrite(self, name, old, new):
        path = self.inputs / name
        text = path.read_text()
        self.assertIn(old, text)
        path.write_text(text.replace(old, new))

    def test_a_receipt_must_name_the_exact_loaded_version(self):
        for loaded in ("ver=unknown target=0.1.60", "ver=0.1.60-rc.1", "0.1.60"):
            with self.subTest(loaded=loaded):
                log = self.inputs / "receipts/roll160-t1014-20261212.log"
                log.write_text(
                    "ARMED tab=t1014 old=73012 ver=0.1.59\n"
                    f"2026-12-12T10:14:20Z NEW wrapper pid=23550 {loaded}\n"
                )

                result = self.check("2026-12-12T10:14:20Z")

                self.assertEqual(self.row(result, "t1014")[5], "missing")
                self.assertEqual(result.returncode, 1)

    def test_a_receipt_from_before_the_release_start_is_a_conflict(self):
        self.rewrite("start.json", "2026-12-12T07:00:41Z", "2026-12-12T06:00:00Z")
        self.rewrite(
            "receipts/roll160-t1014-20261212.log", "T10:14:20Z", "T06:30:00Z"
        )

        result = self.check("2026-12-12T10:14:20Z")

        self.assertEqual(self.row(result, "t1014")[5], "conflict")
        self.assertEqual(result.returncode, 1)

    def test_a_retirement_dated_before_the_starting_snapshot_is_a_conflict(self):
        (self.inputs / "receipts/roll160-t1014-20261212.log").unlink()
        records = json.loads((self.inputs / "dispositions.json").read_text())
        records["dispositions"].append(
            {"tab": "t1014", "pid": 73012, "kind": "retirement",
             "at": "2026-12-12T07:00:40Z", "owner": "Guide hc:t1mm", "reason": "closed"}
        )
        (self.inputs / "dispositions.json").write_text(json.dumps(records))

        result = self.check("2026-12-12T10:14:20Z")

        self.assertEqual(self.row(result, "t1014")[5], "conflict")
        self.assertEqual(result.returncode, 1)

    def test_a_standing_exemption_from_before_the_release_still_counts(self):
        self.rewrite("dispositions.json", "2026-12-12T07:00:41Z", "2026-12-01T00:00:00Z")

        result = self.check("2026-12-12T10:14:20Z")

        self.assertEqual(self.row(result, "t39s")[4], "exempt")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_fractions_of_a_second_count_at_the_cutoff(self):
        self.rewrite(
            "receipts/roll160-t1014-20261212.log", "T10:14:20Z", "T10:14:20.900Z"
        )

        early = self.check("2026-12-12T10:14:20.100Z")
        late = self.check("2026-12-12T10:14:20.900Z")

        self.assertEqual(early.returncode, 1, early.stdout + early.stderr)
        self.assertEqual(self.row(early, "t1014")[5], "missing")
        self.assertEqual(late.returncode, 0, late.stdout + late.stderr)
        self.assertIn("elapsed: 3h13m39s\n", late.stdout)

    def test_a_replacement_pid_must_be_a_new_process(self):
        # 0 is no PID. 11934 is the wrapper of the exempt tab t39s.
        for pid in ("0", "11934"):
            with self.subTest(pid=pid):
                log = self.inputs / "receipts/roll160-t1014-20261212.log"
                log.write_text(
                    "ARMED tab=t1014 old=73012 ver=0.1.59\n"
                    f"2026-12-12T10:14:20Z NEW wrapper pid={pid} ver=0.1.60\n"
                )

                result = self.check("2026-12-12T10:14:20Z")

                self.assertEqual(self.row(result, "t1014")[5], "conflict")
                self.assertEqual(result.returncode, 1)

    def test_a_replacement_pid_seen_later_in_another_tab_is_a_conflict(self):
        later = json.loads((self.inputs / "later.json").read_text())
        moved = [row for row in later["wrappers"] if row["tab"] == "t10kk"]
        self.assertEqual(len(moved), 1)
        moved[0]["pid"] = 23550
        later["wrappers"] = [
            row for row in later["wrappers"] if row["tab"] != "t1014"
        ]
        path = self.inputs / "moved.json"
        path.write_text(json.dumps(later))

        result = self.check("2026-12-13T01:14:00Z", "--current", str(path))

        self.assertEqual(self.row(result, "t1014")[5], "conflict")
        self.assertEqual(result.returncode, 1)

    def test_an_archived_log_does_not_take_a_reused_pid(self):
        (self.inputs / "receipts/roll159-t73q-20261101.log").write_text(
            "ARMED tab=t73q old=500 ver=0.1.58\n"
            "2026-11-01T09:00:00Z NEW wrapper pid=23550 ver=0.1.59\n"
        )

        result = self.check("2026-12-12T10:14:20Z")

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.row(result, "t1014")[5], "rolled")
        self.assertEqual(self.row(result, "t73q")[4], "rolled")

    def test_later_arrivals_are_tabs_and_unknown_tabs_are_apart(self):
        later = json.loads((self.inputs / "later.json").read_text())
        later["wrappers"] += [
            {"tab": "t10kk", "pid": 99001, "form": "run", "version": "0.1.60"},
            {"tab": "unknown", "pid": 99002, "form": "run", "version": "0.1.60"},
        ]
        path = self.inputs / "more.json"
        path.write_text(json.dumps(later))

        result = self.check("2026-12-13T01:14:00Z", "--current", str(path))

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn(
            "later arrivals: 3 (3 on 0.1.60) at 2026-12-13T01:14:00Z: t10kk t10mj t10mm\n",
            result.stdout,
        )
        self.assertIn("wrappers with an unknown tab in that census: 1\n", result.stdout)

    def test_a_census_from_before_the_starting_snapshot_is_refused(self):
        self.rewrite("later.json", "2026-12-13T01:14:00Z", "2026-12-12T07:00:40Z")

        result = self.check(
            "2026-12-12T10:14:20Z", "--current", str(self.inputs / "later.json")
        )

        self.assertEqual(result.returncode, 2)
        self.assertEqual(result.stdout, "")

    def test_a_malformed_disposition_kind_is_unusable_input(self):
        self.rewrite("dispositions.json", '"exemption"', '["exemption"]')

        result = self.check("2026-12-12T10:14:20Z")

        self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
        self.assertEqual(result.stdout, "")

    def test_only_one_plain_version_field_names_the_loaded_version(self):
        for loaded in (
            "target-ver=0.1.60 ver=unknown",
            "ver=0.1.60 ver=0.1.59",
        ):
            with self.subTest(loaded=loaded):
                log = self.inputs / "receipts/roll160-t1014-20261212.log"
                log.write_text(
                    "ARMED tab=t1014 old=73012 ver=0.1.59\n"
                    f"2026-12-12T10:14:20Z NEW wrapper pid=23550 {loaded}\n"
                )

                result = self.check("2026-12-12T10:14:20Z")

                self.assertEqual(self.row(result, "t1014")[5], "missing")
                self.assertEqual(result.returncode, 1)

    def test_a_replacement_cannot_be_a_starting_pid_of_the_same_tab(self):
        start = json.loads((self.inputs / "start.json").read_text())
        start["wrappers"].append(
            {"tab": "t1014", "pid": 20, "form": "run", "version": "0.1.60"}
        )
        (self.inputs / "start.json").write_text(json.dumps(start))
        self.rewrite("receipts/roll160-t1014-20261212.log", "pid=23550", "pid=20")

        result = self.check("2026-12-12T10:14:20Z")

        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("conflict", result.stdout)

    def later_census(self, change):
        later = json.loads((self.inputs / "later.json").read_text())
        change(later)
        path = self.inputs / "changed.json"
        path.write_text(json.dumps(later))
        return ("--current", str(path))

    def test_a_replacement_seen_later_on_another_version_is_a_conflict(self):
        def change(later):
            row = [row for row in later["wrappers"] if row["tab"] == "t1014"]
            self.assertEqual([one["pid"] for one in row], [23550])
            row[0]["version"] = "0.1.59"

        result = self.check("2026-12-13T01:14:00Z", *self.later_census(change))

        self.assertEqual(self.row(result, "t1014")[5], "conflict")
        self.assertEqual(result.returncode, 1)

    def test_a_retired_pid_seen_later_in_its_tab_is_a_conflict(self):
        (self.inputs / "receipts/roll160-t1014-20261212.log").unlink()
        records = json.loads((self.inputs / "dispositions.json").read_text())
        records["dispositions"].append(
            {"tab": "t1014", "pid": 73012, "kind": "retirement",
             "at": "2026-12-12T10:01:58Z", "owner": "Guide hc:t1mm", "reason": "closed"}
        )
        (self.inputs / "dispositions.json").write_text(json.dumps(records))

        def change(later):
            row = [row for row in later["wrappers"] if row["tab"] == "t1014"]
            row[0]["pid"] = 73012

        result = self.check("2026-12-13T01:14:00Z", *self.later_census(change))

        self.assertEqual(self.row(result, "t1014")[5], "conflict")
        self.assertEqual(result.returncode, 1)

    def test_a_row_that_is_not_a_receipt_does_not_take_a_pid(self):
        (self.inputs / "receipts/roll160-t10zz-20261212.log").write_text(
            "ARMED tab=t10zz old=600 ver=0.1.59\n"
            "2026-12-12T09:00:00Z NEW wrapper pid=23550 ver=unknown\n"
        )

        result = self.check("2026-12-12T10:14:20Z")

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.row(result, "t1014")[5], "rolled")

    def test_a_census_from_another_host_is_refused(self):
        self.rewrite("later.json", '"mac-mini"', '"devbox"')

        result = self.check(
            "2026-12-13T01:14:00Z", "--current", str(self.inputs / "later.json")
        )

        self.assertEqual(result.returncode, 2)
        self.assertEqual(result.stdout, "")
        self.assertIn("host", result.stderr)

    def t1014_log(self, *rows):
        (self.inputs / "receipts/roll160-t1014-20261212.log").write_text(
            "".join(row + "\n" for row in rows)
        )

    def test_a_malformed_armed_row_binds_nothing(self):
        for armed in (
            "ARMED tab=t704 tab=t73q old=73012",
            "ARMED tab=t1014 old=unknown old=73012",
            "ARMED tab=t1014 old=73012-old",
            "ARMED old=73012",
            # pid= on an ARMED row is the helper, not the starting wrapper.
            "ARMED pid=73012 tab=t1014",
            "2026-12-12T10:14:21Z ARMED tab=t1014 old=73012 ver=0.1.59",
            "ARMED tab=t1014 old=73012 ver=0.1.58",
            "ARMED tab=t1014 old=73012 ver=0.1.58 ver=0.1.57",
            "ARMED tab=t1014 old=73012",
            "ARMED tab=t1014 old=73012 ver=0.1.59\n2026-12-12T10:14:00Z STOP deadline, no roll",
            # A retry row with a time that cannot be read still ends the row before it.
            "ARMED tab=t1014 old=73012 ver=0.1.59\n2026-12-12T10:14:00.1234567Z STOP deadline",
            "ARMED tab=t1014 old=73012 ver=0.1.59\n"
            "2026-12-12T10:13:36.1234567Z ARMED tab=t1014 old=99999 ver=0.1.59",
            "ARMED tab=t1014 old=73012 ver=0.1.59\n"
            "2026-12-12 10:13:36Z ARMED tab=t1014 old=99999 ver=0.1.59",
            # A time that is not on the calendar.
            "ARMED tab=t1014 old=73012 ver=0.1.59\n"
            "2026-12-12T10:61:00Z ARMED tab=t1014 old=73012 ver=0.1.59",
            # An earlier attempt used up the ARMED row.
            "ARMED tab=t1014 old=73012 ver=0.1.59\n"
            "2026-12-12T10:14:00Z NEW wrapper pid=111 ver=0.1.59",
        ):
            with self.subTest(armed=armed):
                self.t1014_log(
                    armed, "2026-12-12T10:14:20Z NEW wrapper pid=23550 ver=0.1.60"
                )

                result = self.check("2026-12-12T10:14:20Z")

                self.assertEqual(self.row(result, "t1014")[5], "conflict")
                self.assertEqual(result.returncode, 1)

    def test_a_row_that_only_mentions_a_new_wrapper_is_not_a_receipt(self):
        for row in (
            "2026-12-12T10:14:20Z waiting for NEW wrapper pid=23550 ver=0.1.60",
            "NEW wrapper pid=23550 ver=0.1.60 seen 2026-12-12T10:14:20Z",
            "2026-12-12T10:14:20Z NEW wrapper pid=23550-old ver=0.1.60",
            "2026-12-12T10:14:20Z NEW wrapper tab=t704 pid=23550 ver=0.1.60",
            "2026-12-12T10:14:20Z NEW wrapper tab=t1014 tab=t1014 pid=23550 ver=0.1.60",
        ):
            with self.subTest(row=row):
                self.t1014_log("ARMED tab=t1014 old=73012 ver=0.1.59", row)

                result = self.check("2026-12-12T10:14:20Z")

                self.assertIn(self.row(result, "t1014")[5], ("missing", "conflict"))
                self.assertEqual(result.returncode, 1)

    def test_a_log_with_another_name_is_not_a_roll_log(self):
        log = self.inputs / "receipts/roll160-t1014-20261212.log"
        for other in ("notes.log", "roll-t1014-20261212.log"):
            with self.subTest(other=other):
                log = log.rename(self.inputs / "receipts" / other)

                result = self.check("2026-12-12T10:14:20Z")

                self.assertEqual(self.row(result, "t1014")[5], "missing")
                self.assertEqual(result.returncode, 1)

    def test_a_row_without_a_good_armed_row_does_not_take_a_pid(self):
        for armed in ("", "2026-12-12T09:00:01Z ARMED tab=t10zz old=600 ver=0.1.59\n"):
            with self.subTest(armed=armed):
                (self.inputs / "receipts/roll160-t10zz-20261212.log").write_text(
                    armed + "2026-12-12T09:00:00Z NEW wrapper pid=23550 ver=0.1.60\n"
                )

                result = self.check("2026-12-12T10:14:20Z")

                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual(self.row(result, "t1014")[5], "rolled")

    def test_a_receipt_for_another_starting_identity_does_not_take_a_pid(self):
        log = self.inputs / "receipts/roll160-t704-20261212.log"
        log.write_text(
            log.read_text()
            + "ARMED tab=t704 old=54792 ver=0.1.58\n"
            + "2026-12-12T10:05:00Z NEW wrapper pid=23550 ver=0.1.60\n"
        )

        result = self.check("2026-12-12T10:14:20Z")

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.row(result, "t1014")[5], "rolled")

    def test_a_receipt_beside_a_command_that_is_not_a_wrapper_takes_its_pid(self):
        start = json.loads((self.inputs / "start.json").read_text())
        start["wrappers"].append(
            {"tab": "t10zz", "pid": 500, "form": "unclassified", "version": "0.1.59"}
        )
        (self.inputs / "start.json").write_text(json.dumps(start))
        (self.inputs / "receipts/roll160-t10zz-20261212.log").write_text(
            "ARMED tab=t10zz old=600 ver=0.1.59\n"
            "2026-12-12T09:00:00Z NEW wrapper pid=23550 ver=0.1.60\n"
        )

        result = self.check("2026-12-12T10:14:20Z")

        self.assertEqual(self.row(result, "t1014")[5], "conflict")
        self.assertEqual(result.returncode, 1)

    def test_a_retry_after_a_contradicted_receipt_closes_the_tab(self):
        self.t1014_log(
            "ARMED tab=t1014 old=73012 ver=0.1.59",
            "2026-12-12T08:00:00Z NEW wrapper pid=111 ver=0.1.60",
            "ARMED tab=t1014 old=73012 ver=0.1.59",
            "2026-12-12T10:14:20Z NEW wrapper pid=23550 ver=0.1.60",
        )

        def change(later):
            later["captured_at"] = "2026-12-12T09:00:00Z"
            later["wrappers"] = [
                {"tab": "t1014", "pid": 73012, "form": "server run", "version": "0.1.59"}
            ]

        result = self.check("2026-12-12T10:14:20Z", *self.later_census(change))

        self.assertEqual(self.row(result, "t1014")[5:7], ["rolled", "2026-12-12T10:14:20Z"])

    def test_a_replacement_seen_later_as_another_command_is_a_conflict(self):
        def change(later):
            row = [row for row in later["wrappers"] if row["pid"] == 23550]
            row[0]["form"] = "unclassified"

        result = self.check("2026-12-13T01:14:00Z", *self.later_census(change))

        self.assertEqual(self.row(result, "t1014")[5], "conflict")
        self.assertEqual(result.returncode, 1)

    def test_a_row_that_only_mentions_a_stop_keeps_the_binding(self):
        self.t1014_log(
            "ARMED tab=t1014 old=73012 ver=0.1.59",
            "2026-12-12T10:14:00Z waiting for STOP signal",
            "2026-12-12T10:14:20Z NEW wrapper pid=23550 ver=0.1.60",
        )

        result = self.check("2026-12-12T10:14:20Z")

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.row(result, "t1014")[5], "rolled")

    def test_a_receipt_that_replaces_a_pid_with_itself_does_not_take_it(self):
        (self.inputs / "receipts/roll160-t10zz-20261212.log").write_text(
            "ARMED tab=t10zz old=23550 ver=0.1.59\n"
            "2026-12-12T09:00:00Z NEW wrapper pid=23550 ver=0.1.60\n"
        )

        result = self.check("2026-12-12T10:14:20Z")

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.row(result, "t1014")[5], "rolled")

    def test_a_receipt_time_that_is_not_on_the_calendar_is_no_receipt(self):
        self.t1014_log(
            "ARMED tab=t1014 old=73012 ver=0.1.59",
            "2026-12-12T10:61:20Z NEW wrapper pid=23550 ver=0.1.60",
        )

        result = self.check("2026-12-12T10:14:20Z")

        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertEqual(self.row(result, "t1014")[5], "missing")

    def test_an_exemption_at_the_start_holds_for_a_wrapper_on_the_target(self):
        start = json.loads((self.inputs / "start.json").read_text())
        for row in start["wrappers"]:
            if row["tab"] == "t39s":
                row["version"] = "0.1.60"
        (self.inputs / "start.json").write_text(json.dumps(start))

        result = self.check("2026-12-12T10:14:20Z")

        self.assertEqual(self.row(result, "t39s")[4], "exempt")
        self.assertIn("eligible starting tabs on 0.1.60: 8 of 8", result.stdout)

    def test_a_starting_pid_seen_later_in_an_unknown_tab_is_a_conflict(self):
        def change(later):
            later["wrappers"].append(
                {"tab": "unknown", "pid": 73012, "form": "server run", "version": "0.1.59"}
            )

        result = self.check("2026-12-13T01:14:00Z", *self.later_census(change))

        self.assertEqual(self.row(result, "t1014")[5], "conflict")
        self.assertEqual(result.returncode, 1)

    def test_a_replacement_on_another_version_in_an_unknown_tab_is_a_conflict(self):
        def change(later):
            row = [row for row in later["wrappers"] if row["tab"] == "t1014"]
            row[0].update(tab="unknown", version="0.1.59")

        result = self.check("2026-12-13T01:14:00Z", *self.later_census(change))

        self.assertEqual(self.row(result, "t1014")[5], "conflict")
        self.assertEqual(result.returncode, 1)

    def test_two_starting_wrappers_in_one_tab_leave_the_tab_open(self):
        start = json.loads((self.inputs / "start.json").read_text())
        start["wrappers"].append(
            {"tab": "t73q", "pid": 20, "form": "run", "version": "0.1.60"}
        )
        (self.inputs / "start.json").write_text(json.dumps(start))

        result = self.check("2026-12-12T10:14:20Z")

        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        # Two wrapper rows, one tab: the summary counts tabs.
        self.assertIn("eligible starting tabs on 0.1.60: 7 of 8\n", result.stdout)
        self.assertIn("open: 1\n", result.stdout)

    def test_a_blank_armed_version_is_the_one_of_the_starting_pid(self):
        # The v0.1.61 recovery of t704: the old wrapper exited before ARMED.
        def rows(old, version, *more):
            return (
                f"2026-12-12T10:14:07Z ARMED pid=58589 tab=t1014 old={old} ver={version} zsh=1508",
                "2026-12-12T10:14:07Z RELAUNCH_ONLY: old wrapper must be gone",
                "2026-12-12T10:14:11Z OLD wrapper gone; tab now: none zsh",
                *more,
                "2026-12-12T10:14:20Z NEW wrapper pid=58647 ver=0.1.60",
            )

        for rolled, armed in (
            (True, rows(73012, "")),
            (False, rows(73013, "")),
            (False, rows(73012, "0.1.58")),
            (False, rows(73012, "unknown")),
            (False, rows(73012, " ver=0.1.58")),
            (False, rows(73012, " 0.1.58")),
            (False, rows(73012, "", "2026-12-12T10:14:12Z STOP deadline, no roll")),
        ):
            with self.subTest(armed=armed[0], rows=len(armed)):
                self.t1014_log(*armed)

                result = self.check("2026-12-12T10:14:20Z")

                self.assertEqual(
                    self.row(result, "t1014")[5], "rolled" if rolled else "conflict"
                )
                self.assertEqual(result.returncode, 0 if rolled else 1)

    def test_a_blank_armed_version_needs_a_known_starting_version(self):
        self.rewrite(
            "start.json",
            '"pid": 73012, "form": "server run", "version": "0.1.59"',
            '"pid": 73012, "form": "server run", "version": "0.1.59-old"',
        )
        self.t1014_log(
            "ARMED tab=t1014 old=73012 ver=",
            "2026-12-12T10:14:20Z NEW wrapper pid=58647 ver=0.1.60",
        )

        result = self.check("2026-12-12T10:14:20Z")

        self.assertEqual(self.row(result, "t1014")[5], "conflict")

    def test_a_blank_armed_version_of_a_later_arrival_does_not_take_a_pid(self):
        (self.inputs / "receipts/roll160-t10zz-20261212.log").write_text(
            "ARMED tab=t10zz old=600 ver=\n"
            "2026-12-12T09:00:00Z NEW wrapper pid=23550 ver=0.1.60\n"
        )

        result = self.check("2026-12-12T10:14:20Z")

        self.assertEqual(self.row(result, "t1014")[5], "rolled")

    def test_a_manual_receipt_closes_a_recovered_tab(self):
        # The v0.1.61 recovery of t1mm, which the roll helper did not do.
        row = (
            "2026-12-12T10:14:20Z RECEIPT tab=t1014 new_pid=54793 claude_pid=54874"
            " ver=claudectl 0.1.60 acct=<redacted> sid=<redacted> model=claude-opus-5-5;"
            " recovered by hand about 09:58Z to 10:05Z (login failure),"
            " not by the roll helper; ps and version verified"
        )
        for state, rows in (
            ("rolled", (row,)),
            ("rolled", (row, row)),
            ("rolled", (row.replace("claudectl 0.1.60", "0.1.60"),)),
            ("rolled", ("2026-12-12T10:14:20Z RECEIPT tab=t1014 new_pid=54793 ver=0.1.60; ok",)),
            ("rolled", ("2026-12-12T10:14:20Z RECEIPT tab=t1014 new_pid=54793 ver=0.1.60 ; ok",)),
            ("conflict", (row.replace("10:14:20Z", "07:00:40Z"),)),
            ("conflict", (row.replace("new_pid=54793", "new_pid=73012"),)),
            ("conflict", (row.replace("new_pid=54793", "new_pid=11934"),)),
            ("conflict", (row.replace("new_pid=54793 ", ""),)),
            ("conflict", (row.replace("tab=t1014", "tab=t704"),)),
            ("conflict", (row.replace("tab=t1014 ", ""),)),
            ("conflict", (row, row.replace("new_pid=54793", "new_pid=54794"))),
            ("conflict", (
                row,
                row.replace("0.1.60", "0.1.59").replace("new_pid=54793", "new_pid=54794"),
            )),
            ("conflict", (
                row.replace("0.1.60", "0.1.59"),
                row.replace("0.1.60", "0.1.59").replace("new_pid=54793", "new_pid=54794"),
            )),
            ("conflict", (row, row.replace("0.1.60", "0.1.59"))),
            ("missing", (row.replace("0.1.60", "0.1.59"),)),
            ("missing", (row.replace("10:14:20Z", "10:14:21Z"),)),
            ("missing", (row.replace("RECEIPT", "expected RECEIPT"),)),
        ):
            with self.subTest(rows=rows):
                self.t1014_log(*rows)

                census = self.recovered_census(54793, "0.1.60")
                result = self.check("2026-12-12T10:14:20Z", *census)

                self.assertEqual(self.row(result, "t1014")[5], state)
                self.assertEqual(result.returncode, 0 if state == "rolled" else 1)

    def recovered_census(self, pid, version, **fields):
        def change(later):
            later["captured_at"] = fields.pop("at", "2026-12-12T10:14:20Z")
            row = [row for row in later["wrappers"] if row["tab"] == "t1014"]
            row[0].update(pid=pid, version=version, **fields)

        return self.later_census(change)

    def test_a_later_census_must_confirm_a_manual_receipt(self):
        self.t1014_log("2026-12-12T10:14:20Z RECEIPT tab=t1014 new_pid=54793 ver=0.1.60")
        for state, pid, version, fields in (
            ("rolled", 54793, "0.1.60", {}),
            ("rolled", 54793, "0.1.60", {"form": "unknown"}),
            ("rolled", 60000, "0.1.60", {}),
            ("missing", None, None, {}),
            ("missing", 54793, "0.1.60", {"at": "2026-12-12T10:14:19Z"}),
            ("missing", 54793, "unknown", {}),
            ("missing", 54793, "0.1.60", {"tab": "unknown"}),
            # A process that is not certainly a wrapper, and not the one of the receipt.
            ("missing", 60000, "0.1.60", {"form": "unknown"}),
            ("conflict", 54793, "0.1.60", {"tab": "t10zz"}),
            ("conflict", 54793, "0.1.60", {"form": "unclassified"}),
            ("conflict", 54793, "0.1.59", {}),
            ("conflict", 60000, "0.1.59", {}),
            ("conflict", 73012, "0.1.59", {}),
            ("conflict", 73012, "0.1.60", {}),
        ):
            with self.subTest(pid=pid, version=version, fields=fields):
                extra = self.recovered_census(pid, version, **fields) if pid else ()

                result = self.check("2026-12-12T10:14:20Z", *extra)

                self.assertEqual(self.row(result, "t1014")[5], state)
                self.assertEqual(result.returncode, 0 if state == "rolled" else 1)

    def test_a_manual_receipt_counts_for_each_tab_that_it_names(self):
        self.t1014_log("2026-12-12T10:14:20Z RECEIPT tab=t1014 new_pid=54793 ver=0.1.60")
        (self.inputs / "receipts/roll160-t10zz-20261212.log").write_text(
            "2026-12-12T10:14:20Z RECEIPT tab=t1014 tab=t1014 new_pid=54794 ver=0.1.60\n"
        )

        result = self.check("2026-12-12T10:14:20Z", *self.recovered_census(54793, "0.1.60"))

        self.assertEqual(self.row(result, "t1014")[5], "conflict")

    def test_a_manual_receipt_takes_its_pid(self):
        self.t1014_log("2026-12-12T10:14:20Z RECEIPT tab=t1014 new_pid=23101 ver=0.1.60")

        result = self.check("2026-12-12T10:14:20Z")

        self.assertEqual(self.row(result, "t1014")[5], "conflict")
        self.assertEqual(self.row(result, "t704")[4], "conflict")

    def test_a_shared_directory_can_hold_the_logs_of_the_prior_release(self):
        # One prior log is a roll and one is a manual recovery, both before --since.
        for tab, row in (
            ("t1014", "ARMED tab=t1014 old=500 ver=0.1.58\n"
                      "2026-12-11T09:00:00Z NEW wrapper pid=73012 ver={}\n"),
            ("t704", "2026-12-11T09:00:00Z RECEIPT tab=t704 new_pid=54792 ver=claudectl {}\n"),
        ):
            with self.subTest(tab=tab):
                receipts = self.inputs / "receipts"
                prior = receipts / f"roll159-{tab}-20261211.log"
                prior.write_text(row.format("0.1.59"))

                result = self.check("2026-12-12T10:14:20Z")
                self.assertIn("result: COMPLETE\n", result.stdout)
                self.assertNotIn("conflict", result.stdout)

                # Without its own receipt the tab is open, and the prior log is no conflict.
                own = receipts / f"roll160-{tab}-20261212.log"
                kept = own.read_text()
                own.unlink()
                state = 5 if tab == "t1014" else 4
                result = self.check("2026-12-12T10:14:20Z")
                self.assertEqual(self.row(result, tab)[state], "missing")
                self.assertIn("no 0.1.60 receipt", result.stdout)

                # The same row for the target version is a reused receipt.
                prior.write_text(row.format("0.1.60"))
                result = self.check("2026-12-12T10:14:20Z")
                self.assertEqual(self.row(result, tab)[state], "conflict")
                self.assertEqual(result.returncode, 1)
                own.write_text(kept)
                prior.unlink()

    def test_unusable_input_is_an_error_not_a_result(self):
        (self.inputs / "start.json").write_text("{}")

        result = self.check("2026-12-12T10:14:20Z")

        self.assertEqual(result.returncode, 2)
        self.assertEqual(result.stdout, "")
        self.assertIn("schema 1", result.stderr)


TOOL = r'''#!/usr/bin/env python3
import json, os, sys
host = json.load(open(os.environ["CENSUS_HOST"]))
name, args = os.path.basename(sys.argv[0]), sys.argv[1:]
def finish(text, code=0):
    sys.stdout.write(text)
    sys.exit(code)
if name == "pgrep":
    # The macOS pgrep leaves out its own ancestors unless it gets -a.
    assert args == (["-a"] if sys.platform == "darwin" else []) + ["-x", "claudectl"], args
    finish("".join(pid + "\n" for pid in host["commands"]))
if name == "ps" and args == ["-axo", "pid=,ppid="]:
    finish("".join("%7s %5s\n" % pair for pair in sorted(host["parents"].items())))
if name == "ps":
    assert args[0] == "-p" and args[2:] == ["-o", "command="], args
    command = host["commands"].get(args[1])
    finish(command + "\n" if command else "", 0 if command else 1)
if name == "lsof":
    assert args[:2] == ["-a", "-p"] and args[3:] == ["-d", "txt", "-Fn"], args
    image = host["images"].get(args[2])
    if image is None:
        finish("", 1)
    finish("p%s\nftxt\nn%s\nftxt\nn/usr/lib/dyld\n" % (args[2], image))
if name == "hc" and args == ["ls", "--json"]:
    finish(json.dumps({"terminals": [{"address": tab} for tab in sorted(host["tabs"])]}))
if name == "hc":
    assert args[0] == "get" and args[2:] == ["--json"], args
    finish(json.dumps({"address": args[1], "pid": host["tabs"][args[1]]}))
raise AssertionError((name, args))
'''
CELLAR = "/opt/homebrew/Cellar/claudectl/%s/bin/claudectl"
MAC = {
    "commands": {
        "88716": "claudectl run amir4 -- --model claude-opus-5-5",
        "73012": "claudectl server run amir5",
        "11934": "/opt/homebrew/bin/claudectl run amir3",
        "4242": "claudectl status --json",
        "5555": "",
        "6666": "claudectl run amir4",
        "7777": "/Users/Shared Tools/claudectl run amir4",
        "8888": "/opt/claudectl builds/bin/claudectl run amir4",
    },
    "parents": {
        "88716": "500", "500": "1",
        "73012": "1",
        "11934": "777", "777": "1",
        "4242": "88716",
        "5555": "1",
        "6666": "601", "601": "600", "600": "1",
        "7777": "500",
        "8888": "500",
    },
    "images": {
        "88716": CELLAR % "0.1.59",
        "73012": CELLAR % "0.1.59",
        "4242": CELLAR % "0.1.60",
        "6666": CELLAR % "0.1.60_1",
        "7777": CELLAR % "0.1.59",
        "8888": CELLAR % "0.1.59",
    },
    "tabs": {"t73q": 500, "t1014": 73012, "t600": 600, "t601": 601},
}


PGREP_THAT_DATES_ITS_EXIT = r'''#!/usr/bin/env python3
import json, os, sys, time
from datetime import datetime, timezone
host = json.load(open(os.environ["CENSUS_HOST"]))
time.sleep(0.2)
sys.stdout.write("".join(pid + "\n" for pid in host["commands"]))
sys.stdout.flush()
with open(os.environ["CENSUS_HOST"] + ".pgrep-exit", "w") as out:
    out.write(datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.%fZ"))
'''


def utc(text):
    """A census time; it has no fraction or one of up to six digits."""
    shape = "%Y-%m-%dT%H:%M:%S.%fZ" if "." in text else "%Y-%m-%dT%H:%M:%SZ"
    return datetime.strptime(text, shape)


class SnapshotTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.tools = self.root / "bin"
        self.tools.mkdir()
        (self.root / "proc").mkdir()
        for name in ("pgrep", "ps", "lsof", "hc"):
            self.install(name, TOOL)

    def install(self, name, text):
        tool = self.tools / name
        tool.write_text(text)
        tool.chmod(0o755)

    def snapshot(self, host):
        (self.root / "host.json").write_text(json.dumps(host))
        return subprocess.run(
            [sys.executable, str(SCRIPT), "snapshot", "--host", "mac-mini",
             "--proc-root", str(self.root / "proc")],
            capture_output=True,
            text=True,
            check=False,
            env=dict(
                os.environ,
                PATH=str(self.tools) + os.pathsep + os.environ["PATH"],
                CENSUS_HOST=str(self.root / "host.json"),
            ),
        )

    def wrappers(self, result):
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        return {row["pid"]: row for row in json.loads(result.stdout)["wrappers"]}

    def test_a_snapshot_names_tab_form_and_loaded_version(self):
        result = self.snapshot(MAC)

        value = json.loads(result.stdout)
        self.assertEqual((value["schema"], value["host"]), (1, "mac-mini"))
        self.assertRegex(
            value["captured_at"], r"^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(\.\d{1,6})?Z$"
        )
        self.assertEqual(
            self.wrappers(result),
            {
                # A wrapper below its tab's root process.
                88716: {"tab": "t73q", "pid": 88716, "form": "run", "version": "0.1.59"},
                # A server-run wrapper that is its tab's root process.
                73012: {"tab": "t1014", "pid": 73012, "form": "server run", "version": "0.1.59"},
                # No readable image and no tab above it.
                11934: {"tab": "unknown", "pid": 11934, "form": "run", "version": "unknown"},
                # Another claudectl command in a tab.
                4242: {"tab": "t73q", "pid": 4242, "form": "unclassified", "version": "0.1.60"},
                # A process that ended before its command was read.
                5555: {"tab": "unknown", "pid": 5555, "form": "unknown", "version": "unknown"},
                # A program path with a space: the form is not certain.
                7777: {"tab": "t73q", "pid": 7777, "form": "unknown", "version": "0.1.59"},
                8888: {"tab": "t73q", "pid": 8888, "form": "unknown", "version": "0.1.59"},
                # Two tabs above one wrapper.
                6666: {"tab": "unknown", "pid": 6666, "form": "run", "version": "0.1.60"},
            },
        )

    def test_the_snapshot_time_is_not_before_the_pid_list(self):
        # A wrapper that starts while pgrep runs is in the PID list, so the
        # snapshot time must not come before the end of the listing.
        self.install("pgrep", PGREP_THAT_DATES_ITS_EXIT)

        result = self.snapshot(MAC)

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        captured = utc(json.loads(result.stdout)["captured_at"])
        listed = utc((self.root / "host.json.pgrep-exit").read_text())
        self.assertGreaterEqual(captured, listed)

    def test_a_snapshot_is_valid_input_for_the_check(self):
        start = self.root / "start.json"
        start.write_text(self.snapshot(MAC).stdout)
        (self.root / "receipts").mkdir()
        captured = json.loads(start.read_text())["captured_at"]

        result = subprocess.run(
            [sys.executable, str(SCRIPT), "check", "--start", str(start),
             "--receipts", str(self.root / "receipts"), "--target", "0.1.60",
             "--since", captured, "--cutoff", captured],
            capture_output=True,
            text=True,
            check=False,
        )

        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        # The wrapper on 0.1.60 has no certain tab, so it stays open.
        self.assertIn("eligible starting tabs on 0.1.60: 0 of 5\n", result.stdout)
        self.assertIn("open: 5\n", result.stdout)
        self.assertIn("unclassified processes: 1\n", result.stdout)

    def test_without_the_terminal_list_each_tab_is_unknown(self):
        self.install("hc", "#!/bin/sh\nexit 1\n")

        result = self.snapshot(MAC)

        self.assertEqual(
            {row["tab"] for row in self.wrappers(result).values()}, {"unknown"}
        )
        self.assertIn("hc", result.stderr)

    def test_one_unreadable_terminal_leaves_each_tab_unknown(self):
        # Without the root PID of t601, no wrapper has a certain single tab.
        self.install(
            "hc",
            "#!/bin/sh\n"
            'if [ "$1" = ls ]; then\n'
            """  echo '{"terminals":[{"address":"t600"},{"address":"t601"}]}'\n"""
            "  exit 0\n"
            "fi\n"
            """if [ "$2" = t600 ]; then echo '{"pid":6000}'; exit 0; fi\n"""
            "exit 1\n",
        )

        result = self.snapshot(MAC)

        self.assertEqual(
            {row["tab"] for row in self.wrappers(result).values()}, {"unknown"}
        )
        self.assertIn("hc", result.stderr)

    def test_a_terminal_without_a_root_pid_leaves_each_tab_unknown(self):
        host = {
            "commands": {"100": "claudectl run amir4"},
            "parents": {"100": "1", "1": "0"},
            "images": {},
            "tabs": {"t0": 0},
        }

        result = self.snapshot(host)

        self.assertEqual(self.wrappers(result)[100]["tab"], "unknown")
        self.assertIn("hc", result.stderr)

    def linux_host(self, program, answer):
        """One wrapper whose /proc image links to the program."""
        program.parent.mkdir(parents=True, exist_ok=True)
        program.write_text(f"#!/bin/sh\necho ran >> {self.root}/ran\necho '{answer}'\n")
        program.chmod(0o755)
        (self.root / "proc/935885").mkdir()
        (self.root / "proc/935885/exe").symlink_to(program)
        return {
            "commands": {"935885": "claudectl run amir4"},
            "parents": {"935885": "3682"},
            "images": {},
            "tabs": {"t19w3": 935885},
        }

    def test_linux_does_not_run_an_image_outside_the_installed_path(self):
        self.install("claudectl", "#!/bin/sh\necho 'claudectl 0.1.60'\n")
        host = self.linux_host(self.root / "elsewhere/claudectl", "claudectl 0.1.60")

        self.assertEqual(self.wrappers(self.snapshot(host))[935885]["version"], "unknown")
        self.assertFalse((self.root / "ran").exists())

    def test_linux_does_not_read_a_version_from_a_path(self):
        self.install("claudectl", "#!/bin/sh\necho 'claudectl 0.1.59'\n")
        host = self.linux_host(
            self.root / "Cellar/claudectl/0.1.60/bin/claudectl", "claudectl 0.1.60"
        )

        self.assertEqual(self.wrappers(self.snapshot(host))[935885]["version"], "unknown")
        self.assertFalse((self.root / "ran").exists())

    def test_linux_reads_only_an_exact_version_from_the_image(self):
        host = self.linux_host(self.tools / "claudectl", "claudectl 0.1.60-rc.1")

        self.assertEqual(self.wrappers(self.snapshot(host))[935885]["version"], "unknown")

    def test_linux_reads_the_version_from_the_process_image(self):
        host = self.linux_host(self.tools / "claudectl", "claudectl 0.1.60")

        self.assertEqual(
            self.wrappers(self.snapshot(host)),
            {935885: {"tab": "t19w3", "pid": 935885, "form": "run", "version": "0.1.60"}},
        )

    def test_a_failed_process_listing_is_an_error(self):
        self.install("pgrep", "#!/bin/sh\nexit 3\n")

        result = self.snapshot(MAC)

        self.assertEqual(result.returncode, 2)
        self.assertEqual(result.stdout, "")


if __name__ == "__main__":
    unittest.main()
