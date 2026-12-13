#!/usr/bin/env python3
"""Read-only release census for claudectl wrappers.

snapshot  Print a dated census of the claudectl processes on this host: tab,
          PID, wrapper form and loaded version. A field that cannot be read,
          and a tab mapping that is ambiguous, is "unknown".
check     Compare a starting snapshot with the dated records of a release and
          print the disposition of each starting tab. The roll is COMPLETE
          only when each starting tab has its own target-version receipt, an
          owner exemption or a recorded retirement dated at or before the
          cutoff. Tabs that arrive later have a separate count. The result
          depends only on the input files and the cutoff.

Exit status of check: 0 COMPLETE, 1 OPEN, 2 unusable input.
"""

import argparse
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys

UNKNOWN = "unknown"
UNCLASSIFIED = "unclassified"
FORMS = ("run", "server run", UNCLASSIFIED, UNKNOWN)
KINDS = {"exemption": "exempt", "retirement": "retired"}
OPEN = ("missing", "conflict", UNKNOWN)
ON_TARGET = ("rolled", "on-target-at-start")

TIME = re.compile(r"\b(\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d)(?:\.(\d{1,6}))?Z")
VERSION = re.compile(r"\b(\d+\.\d+\.\d+)\b")
CELLAR = re.compile(r"/Cellar/claudectl/(\d+\.\d+\.\d+)(?:_\d+)?/bin/claudectl$")
LOG_NAME = re.compile(r"^roll[^-]+-(?P<tab>[^-]+)-\d{8}\.log$")
STAMP = r"(\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d{1,6})?Z)"
ARMED = re.compile(r"(?:" + STAMP + r"\s+)?ARMED((?:\s+\S+)*)")
# A STOP row, or an ARMED row that cannot be read: each ends the ARMED row before it.
# Up to two words, such as a date and a time, can stand before the record type.
CONTROL = re.compile(r"(?:\S+\s+){0,2}(?:ARMED|STOP)(?:\s|$)")
NEW_WRAPPER = re.compile(r"(?:" + STAMP + r"\s+)?NEW wrapper((?:\s+\S+)*)")
# The Guide writes this row for a tab that was recovered without the roll helper.
RECEIPT = re.compile(r"(?:" + STAMP + r"\s+)?RECEIPT((?:\s+\S+)*)")
TAB_VALUE = re.compile(r"[0-9A-Za-z]+")
PID_VALUE = re.compile(r"[1-9]\d*")
VERSION_VALUE = re.compile(r"v?(\d+\.\d+\.\d+)")
VERSION_ANSWER = re.compile(r"claudectl (\d+\.\d+\.\d+)")


class InputError(Exception):
    """An input that the check cannot use."""


def parse_time(text, what):
    match = TIME.fullmatch(text) if isinstance(text, str) else None
    if not match:
        raise InputError(f"{what}: expected UTC time YYYY-MM-DDTHH:MM:SSZ, got {text!r}")
    try:
        moment = datetime.strptime(match.group(1), "%Y-%m-%dT%H:%M:%S")
    except ValueError as error:
        raise InputError(f"{what}: {error}") from error
    micros = int((match.group(2) or "").ljust(6, "0"))
    return moment.replace(microsecond=micros, tzinfo=timezone.utc)


def show_time(moment):
    fraction = f".{moment.microsecond:06d}".rstrip("0") if moment.microsecond else ""
    return moment.strftime("%Y-%m-%dT%H:%M:%S") + fraction + "Z"


def show_elapsed(delta):
    seconds = int(delta.total_seconds())
    return f"{seconds // 3600}h{seconds % 3600 // 60:02d}m{seconds % 60:02d}s"


def read_json(path, what):
    try:
        value = json.loads(Path(path).read_text())
    except (OSError, ValueError) as error:
        raise InputError(f"{what} {path}: {error}") from error
    if not isinstance(value, dict) or value.get("schema") != 1:
        raise InputError(f"{what} {path}: expected an object with schema 1")
    return value


def known_pid(value, what):
    if value == UNKNOWN:
        return None
    if isinstance(value, bool) or not isinstance(value, int) or value <= 0:
        raise InputError(f'{what}: expected a PID or "{UNKNOWN}", got {value!r}')
    return value


def read_snapshot(path):
    value = read_json(path, "snapshot")
    wrappers = []
    seen = set()
    rows = value.get("wrappers")
    if not isinstance(rows, list):
        raise InputError(f"snapshot {path}: wrappers must be a list")
    for index, row in enumerate(rows):
        what = f"snapshot {path} wrapper {index + 1}"
        if not isinstance(row, dict):
            raise InputError(f"{what}: expected an object")
        tab, form, version = row.get("tab"), row.get("form"), row.get("version")
        if not isinstance(tab, str) or not tab:
            raise InputError(f"{what}: tab must be a tab name or \"{UNKNOWN}\"")
        if form not in FORMS:
            raise InputError(f"{what}: form must be one of {', '.join(FORMS)}")
        if not isinstance(version, str) or not version:
            raise InputError(f"{what}: version must be a version or \"{UNKNOWN}\"")
        pid = known_pid(row.get("pid"), what)
        if pid is not None and pid in seen:
            raise InputError(f"{what}: PID {pid} appears twice")
        seen.add(pid)
        wrappers.append({"tab": tab, "pid": pid, "form": form, "version": version})
    host = value.get("host", UNKNOWN)
    if not isinstance(host, str) or not host:
        raise InputError(f"snapshot {path}: host must be a name or \"{UNKNOWN}\"")
    return {
        "host": host,
        "captured_at": parse_time(value.get("captured_at"), f"snapshot {path} captured_at"),
        "wrappers": wrappers,
    }


def read_dispositions(path):
    if path is None:
        return []
    rows = read_json(path, "dispositions").get("dispositions")
    if not isinstance(rows, list):
        raise InputError(f"dispositions {path}: dispositions must be a list")
    records = []
    for index, row in enumerate(rows):
        what = f"dispositions {path} entry {index + 1}"
        if not isinstance(row, dict) or not isinstance(row.get("kind"), str):
            raise InputError(f"{what}: kind must be exemption or retirement")
        if row["kind"] not in KINDS:
            raise InputError(f"{what}: kind must be exemption or retirement")
        for key in ("tab", "owner", "reason"):
            if not isinstance(row.get(key), str) or not row[key].strip():
                raise InputError(f"{what}: {key} is required")
        pid = known_pid(row.get("pid"), what)
        if pid is None:
            raise InputError(f"{what}: pid is required")
        records.append(
            {
                "tab": row["tab"],
                "pid": pid,
                "state": KINDS[row["kind"]],
                "at": parse_time(row.get("at"), f"{what} at"),
                "detail": f"{row['owner'].strip()}: {row['reason'].strip()}",
            }
        )
    return records


def row_values(words, key):
    return [word[len(key) + 1 :] for word in words if word.lower().startswith(key + "=")]


def row_field(words, key, shape):
    """The match of key=<value> when the row has the key once and the value is whole."""
    values = row_values(words, key)
    return shape.fullmatch(values[0]) if len(values) == 1 else None


def row_time(text):
    """The time of a log row, or None when it has none or it is not a real time."""
    try:
        return parse_time(text, "row") if text else None
    except InputError:
        return None


def read_armed(row, log):
    """The binding of an ARMED row: tab, starting PID (old=), its version, time."""
    words = row.group(2).split()
    tab = row_field(words, "tab", TAB_VALUE)
    old = row_field(words, "old", PID_VALUE)
    version = row_field(words, "ver", VERSION_VALUE)
    # A wrapper that exited before the row has a blank ver=. Its PID still names it.
    # A word without "=" after it can be the version, so that ver= is not blank.
    empty = re.search(r"\sver=(?:\s+\S+=|$)", row.group(2))
    blank = "" if empty and row_values(words, "ver") == [""] else None
    return {
        "tab": tab.group(0) if tab else None,
        "old": int(old.group(0)) if tab and old else None,
        "version": version.group(1) if version else blank,
        "at": parse_time(row.group(1), log) if row.group(1) else None,
    }


def read_manual(row, log_tab, source):
    """The receipt of a manual RECEIPT row."""
    words = re.sub(r"\sver=claudectl\s+", " ver=", row.group(2)).split()
    tab = row_field(words, "tab", TAB_VALUE)
    pid = row_field(words, "new_pid", PID_VALUE)
    version = row_field(words, "ver", VERSION_VALUE)
    return {
        "row": "RECEIPT",
        "source": source,
        # Without one whole tab= field, "" makes the set too large for one tab.
        "tabs": {log_tab, *row_values(words, "tab")} | (set() if tab else {""}),
        "armed": None,
        "at": row_time(row.group(1)),
        "pid": int(pid.group(0)) if pid else None,
        "version": version.group(1) if version else None,
    }


def read_receipts(directory):
    """Each receipt of each roll log: a NEW wrapper row or a manual RECEIPT row.

    A NEW wrapper row has the ARMED row that it follows. A RECEIPT row has none.
    A STOP row ends the ARMED row before it, so a retry needs a new ARMED row.
    """
    root = Path(directory)
    if not root.is_dir():
        raise InputError(f"receipts {directory}: not a directory")
    receipts = []
    for path in sorted(root.glob("*.log")):
        name = LOG_NAME.match(path.name)
        if not name:
            continue
        armed = None
        try:
            lines = path.read_text(errors="replace").splitlines()
        except OSError as error:
            raise InputError(f"receipts {path}: {error}") from error
        for number, line in enumerate(lines, 1):
            line = line.strip()
            row = NEW_WRAPPER.fullmatch(line)
            # The text after a semicolon is a comment.
            manual = RECEIPT.fullmatch(line.split(";")[0].rstrip())
            if row:
                words = row.group(2).split()
                pid = row_field(words, "pid", PID_VALUE)
                version = row_field(words, "ver", VERSION_VALUE)
                named = row_values(words, "tab")
                # A repeated tab= field is never one tab: "" makes the set too large.
                tabs = {name.group("tab")} | set(named) | ({""} if len(named) > 1 else set())
                binds = armed and armed["old"] and armed["version"] is not None
                receipts.append(
                    {
                        "row": "NEW wrapper",
                        "source": f"{path.name}:{number}",
                        "tabs": tabs | ({armed["tab"]} if armed else set()),
                        "armed": armed if binds else None,
                        "at": row_time(row.group(1)),
                        "pid": int(pid.group(0)) if pid else None,
                        "version": version.group(1) if version else None,
                    }
                )
                # One ARMED row is for one attempt. A retry needs its own row.
                armed = None
            elif manual:
                receipts.append(read_manual(manual, name.group("tab"), f"{path.name}:{number}"))
            elif ARMED.fullmatch(line):
                try:
                    armed = read_armed(ARMED.fullmatch(line), path.name)
                except InputError:
                    armed = None
            elif CONTROL.match(line):
                armed = None
    return receipts


def receipt_fault(receipt, wrapper, opened, target, taken_pids):
    """Why this receipt does not prove the wrapper's roll, or None when it does."""
    if receipt["at"] < opened:
        return "conflict", "receipt is older than the release start or the starting snapshot"
    armed, row = receipt["armed"], receipt["row"]
    if armed is None and row != "RECEIPT":
        return "conflict", "no ARMED row binds one tab, one starting PID and its version"
    if len(receipt["tabs"]) > 1:
        return "conflict", "log name and rows name different tabs"
    fault = armed_fault(armed, receipt, wrapper) if armed else None
    if fault:
        return "conflict", fault
    if receipt["pid"] is None:
        return "conflict", f"{row} row gives no replacement PID"
    if receipt["pid"] in taken_pids:
        detail = f"new PID {receipt['pid']} is a starting PID or is in another tab's receipt"
        return "conflict", detail
    if receipt["version"] != target:
        return "missing", f"{row} row loaded {receipt['version'] or UNKNOWN}"
    return None


def armed_fault(armed, receipt, wrapper):
    """Why the ARMED row does not bind this receipt to the wrapper, or None."""
    if armed["old"] != wrapper["pid"]:
        return f"ARMED row binds PID {armed['old']}"
    if armed["at"] is not None and receipt["at"] < armed["at"]:
        return "ARMED row is later than the NEW wrapper row"
    if armed["version"] == "" and not VERSION.fullmatch(wrapper["version"]):
        return "neither the ARMED row nor the starting snapshot names an exact version"
    if armed["version"] and wrapper["version"] not in (armed["version"], UNKNOWN):
        return f"ARMED row names version {armed['version']}"
    return None


def manual_fault(receipt, wrapper, receipts, window, target, current):
    """Why a RECEIPT row alone does not close the tab, or None.

    No ARMED row binds it to the starting PID, so a later census must agree.
    """
    opened, cutoff = window
    claims = {
        (other["pid"], other["version"])
        for other in receipts
        if other["row"] == "RECEIPT" and wrapper["tab"] in other["tabs"]
        and other["at"] is not None and opened <= other["at"] <= cutoff
    }
    if len(claims) > 1:
        return "conflict", "RECEIPT rows give different new PIDs or versions"
    if receipt["version"] != target:
        return None
    if current is None or current["captured_at"] < receipt["at"]:
        return "missing", "RECEIPT row needs a --current census from after it"
    taken = show_time(current["captured_at"])
    fault = census_fault(wrapper, receipt["at"], receipt["pid"], current, target)
    if fault:
        return "conflict", f"{fault} in the census of {taken}"
    rows = [
        row
        for row in current["wrappers"]
        if row["tab"] == wrapper["tab"] and row["form"] != UNCLASSIFIED
    ]
    for row in rows:
        if row["version"] not in (target, UNKNOWN):
            return "conflict", f"tab runs {row['version']} in the census of {taken}"
    # Only the new PID of the receipt can have an unknown form.
    if not any(
        row["version"] == target and (row["form"] != UNKNOWN or row["pid"] == receipt["pid"])
        for row in rows
    ):
        return "missing", f"tab is not known to run {target} in the census of {taken}"
    return None


def dispose(wrapper, snapshot, receipts, dispositions, target, window, shared_pids, current):
    """One starting wrapper at the cutoff: (state, time, detail)."""
    opened, cutoff = window
    taken_pids = shared_pids | {row["pid"] for row in snapshot["wrappers"]}
    if wrapper["form"] == UNCLASSIFIED:
        return UNCLASSIFIED, None, "not a wrapper; not counted"
    if wrapper["tab"] == UNKNOWN or wrapper["pid"] is None:
        return UNKNOWN, None, "tab or PID unknown; no record can match"
    peers = [
        row
        for row in snapshot["wrappers"]
        if row["tab"] == wrapper["tab"] and row["form"] != UNCLASSIFIED
    ]
    if len(peers) > 1:
        detail = f"tab has {len(peers)} starting wrappers; no record can name one"
        return "conflict", None, detail
    closing, faults = [], []
    if wrapper["version"] == target:
        at_start = (snapshot["captured_at"], 1, "on-target-at-start", "starting snapshot", None)
        closing.append(at_start)
    for receipt in receipts:
        if wrapper["tab"] not in receipt["tabs"]:
            continue
        if receipt["at"] is None:
            detail = f"{receipt['row']} row has no UTC time ({receipt['source']})"
            faults.append(("missing", detail))
        elif receipt["at"] <= cutoff:
            fault = receipt_fault(receipt, wrapper, opened, target, taken_pids)
            if receipt["row"] == "RECEIPT" and (fault is None or fault[0] == "missing"):
                fault = (
                    manual_fault(receipt, wrapper, receipts, window, target, current) or fault
                )
            if fault:
                faults.append((fault[0], f"{fault[1]} ({receipt['source']})"))
            else:
                detail = f"new PID {receipt['pid']} loaded {target} ({receipt['source']})"
                closing.append((receipt["at"], 2, "rolled", detail, receipt["pid"]))
    for record in dispositions:
        if record["tab"] != wrapper["tab"] or record["at"] > cutoff:
            continue
        if record["pid"] != wrapper["pid"]:
            faults.append(("conflict", f"{record['state']} record names PID {record['pid']}"))
        elif record["state"] == "retired" and record["at"] < snapshot["captured_at"]:
            faults.append(("conflict", "retirement is older than the starting snapshot"))
        else:
            # At the same time, an owner exemption comes before each other record.
            order = 0 if record["state"] == "exempt" else 3
            closing.append((record["at"], order, record["state"], record["detail"], None))
    # The earliest record that a later census does not contradict closes the tab.
    for moment, _, state, detail, new_pid in sorted(closing, key=lambda record: record[:2]):
        fault = None
        if state in ("rolled", "retired"):
            fault = census_fault(wrapper, moment, new_pid, current, target)
        if not fault:
            return state, moment, detail
        taken = show_time(current["captured_at"])
        faults.append(("conflict", f"{fault} in the census of {taken}; {detail}"))
    for state in ("conflict", "missing"):
        details = [detail for kind, detail in faults if kind == state]
        if details:
            return state, None, "; ".join(details)
    return "missing", None, f"no {target} receipt, exemption or retirement"


def census_fault(wrapper, moment, new_pid, current, target):
    """How a census taken after a receipt or retirement contradicts it, or None."""
    if current is None or current["captured_at"] < moment:
        return None
    for row in current["wrappers"]:
        if row["tab"] in (wrapper["tab"], UNKNOWN) and row["pid"] == wrapper["pid"]:
            return "starting PID still runs"
        if new_pid is None or row["pid"] != new_pid:
            continue
        if row["tab"] not in (wrapper["tab"], UNKNOWN):
            return f"new PID {new_pid} runs in tab {row['tab']}"
        if row["version"] not in (target, UNKNOWN):
            return f"new PID {new_pid} runs {row['version']}"
        if row["form"] == UNCLASSIFIED:
            return f"new PID {new_pid} is not a wrapper"
    return None


def check(args):
    target = args.target
    since = parse_time(args.since, "--since")
    cutoff = parse_time(args.cutoff, "--cutoff")
    start = read_snapshot(args.start)
    current = read_snapshot(args.current) if args.current else None
    receipts = read_receipts(args.receipts)
    dispositions = read_dispositions(args.dispositions)
    if not VERSION.fullmatch(target):
        raise InputError(f"--target: expected a version such as 0.1.60, got {target!r}")
    if cutoff < since or cutoff < start["captured_at"]:
        raise InputError("--cutoff is before --since or before the starting snapshot")
    if current is not None and cutoff < current["captured_at"]:
        raise InputError("--current was captured after --cutoff")
    if current is not None and current["captured_at"] < start["captured_at"]:
        raise InputError("--current was captured before the starting snapshot")
    if current is not None and UNKNOWN not in (start["host"], current["host"]):
        if start["host"] != current["host"]:
            raise InputError(
                f"--current is from host {current['host']},"
                f" the starting snapshot from host {start['host']}"
            )

    # A shared directory keeps the logs of prior releases. An old receipt for the
    # target version stays, so that its reuse is a conflict.
    receipts = [
        receipt
        for receipt in receipts
        if receipt["at"] is None
        or receipt["at"] >= since
        or receipt["version"] in (None, target)
    ]
    opened = max(since, start["captured_at"])
    owners = {}
    for receipt in receipts:
        in_window = receipt["at"] is not None and opened <= receipt["at"] <= cutoff
        armed = receipt["armed"]
        bound = (armed is not None or receipt["row"] == "RECEIPT") and len(receipt["tabs"]) == 1
        if not (bound and in_window and receipt["pid"] is not None):
            continue
        # A receipt for a starting tab owns its PID only when it fits that tab.
        named = [
            row
            for row in start["wrappers"]
            if row["tab"] in receipt["tabs"] and row["form"] != UNCLASSIFIED
        ]
        fits = [receipt_fault(receipt, row, opened, target, set()) is None for row in named]
        in_order = armed is None or (
            armed["version"]
            and (armed["at"] is None or armed["at"] <= receipt["at"])
            and receipt["pid"] != armed["old"]
        )
        if any(fits) if named else (in_order and receipt["version"] == target):
            owners.setdefault(receipt["pid"], set()).update(receipt["tabs"])
    shared_pids = {pid for pid, tabs in owners.items() if len(tabs) > 1}

    rows = []
    for wrapper in start["wrappers"]:
        state, moment, detail = dispose(
            wrapper, start, receipts, dispositions, target, (opened, cutoff), shared_pids, current
        )
        rows.append((wrapper, state, moment, detail))

    def order(row):
        wrapper, state, moment, _ = row
        group = 0 if state in ON_TARGET else 1 if state in OPEN else 2
        if state == UNCLASSIFIED:
            group = 3
        return group, moment or cutoff, wrapper["tab"], wrapper["pid"] or 0

    rows.sort(key=order)
    open_count = sum(state in OPEN for _, state, _, _ in rows)
    print("\n".join(report(rows, start, current, target, since, cutoff)))
    return 1 if open_count else 0


def report(rows, start, current, target, since, cutoff):
    """The lines of the check output for the ordered rows."""
    counted = [row for row in rows if row[1] != UNCLASSIFIED]
    # The summary counts tabs. Wrappers that share a tab are one conflict.
    tabs = {}
    for index, (wrapper, state, _, _) in enumerate(counted):
        tabs.setdefault(index if wrapper["tab"] == UNKNOWN else wrapper["tab"], state)
    states = list(tabs.values())
    on_target = [row for row in counted if row[1] in ON_TARGET]
    open_count = sum(state in OPEN for state in states)
    eligible = len(states) - states.count("exempt") - states.count("retired")

    out = [
        f"release census: target {target}, start {show_time(since)}, cutoff {show_time(cutoff)}",
        f"starting snapshot: {show_time(start['captured_at'])}, {len(counted)} wrappers",
    ]
    table = [("tab", "pid", "form", "version", "disposition", "at", "detail")]
    for wrapper, state, moment, detail in rows:
        table.append(
            (
                wrapper["tab"],
                str(wrapper["pid"] or UNKNOWN),
                wrapper["form"],
                wrapper["version"],
                state,
                show_time(moment) if moment else "-",
                detail,
            )
        )
    widths = [max(len(line[column]) for line in table) for column in range(6)]
    for line in table:
        cells = [cell.ljust(width) for cell, width in zip(line, widths)]
        out.append("  ".join(cells + [line[6]]).rstrip())
    out += [
        f"eligible starting tabs on {target}: {len(on_target)} of {eligible}",
        f"exemptions: {states.count('exempt')}",
        f"retirements: {states.count('retired')}",
        f"open: {open_count}",
    ]
    if len(rows) != len(counted):
        out.append(f"unclassified processes: {len(rows) - len(counted)}")
    if current is not None:
        starting = {wrapper["tab"] for wrapper, _, _, _ in counted}
        later, unmapped = {}, 0
        for row in current["wrappers"]:
            if row["form"] == UNCLASSIFIED:
                continue
            if row["tab"] == UNKNOWN:
                unmapped += 1
            elif row["tab"] not in starting:
                later.setdefault(row["tab"], []).append(row["version"] == target)
        hits = sum(all(on_target) for on_target in later.values())
        out.append(
            f"later arrivals: {len(later)} ({hits} on {target})"
            f" at {show_time(current['captured_at'])}"
            + (": " + " ".join(sorted(later)) if later else "")
        )
        if unmapped:
            out.append(f"wrappers with an unknown tab in that census: {unmapped}")
    receipts_at = [moment for _, state, moment, _ in on_target if state == "rolled"]
    if open_count == 0 and receipts_at:
        out.append(f"elapsed: {show_elapsed(max(receipts_at) - since)}")
    else:
        out.append("elapsed: " + ("open" if open_count else "no receipt"))
    out.append("result: " + ("OPEN" if open_count else "COMPLETE"))
    return out


def read_command(argv):
    """Run one read-only host command. None when it cannot run or fails."""
    try:
        done = subprocess.run(
            argv, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
            universal_newlines=True, timeout=30, check=False,
        )
    except (OSError, subprocess.SubprocessError):
        return None
    return done.stdout if done.returncode == 0 else None


def wrapper_form(pid):
    words = (read_command(["ps", "-p", str(pid), "-o", "command="]) or "").split()
    if not words or os.path.basename(words[0]) != "claudectl":
        # No command, or a program path with a space: the arguments are not certain.
        return UNKNOWN
    if words[1:2] == ["run"]:
        return "run"
    if words[1:3] == ["server", "run"]:
        return "server run"
    if any("/" in word and os.path.basename(word) == "claudectl" for word in words[1:]):
        # The program path can have a space before this word.
        return UNKNOWN
    return UNCLASSIFIED


def loaded_version(pid, proc_root):
    """The version of the image that the process runs, not the one on disk.

    The census never runs the image of a process. On macOS the Homebrew Cellar
    path of the image gives the version. On Linux the census asks the claudectl
    on PATH, and only when the process runs that same file. An image that an
    upgrade replaced is "unknown".
    """
    image = Path(proc_root) / str(pid) / "exe"
    if os.path.lexists(str(image)):
        installed = shutil.which("claudectl")
        loaded = file_identity(str(image))
        if installed is None or loaded is None or file_identity(installed) != loaded:
            return UNKNOWN
        said = (read_command([installed, "--version"]) or "").strip()
        answer = VERSION_ANSWER.fullmatch(said)
        # An upgrade during the question makes the answer uncertain.
        still = file_identity(installed) == loaded == file_identity(str(image))
        return answer.group(1) if answer and still else UNKNOWN
    lsof = shutil.which("lsof") or "/usr/sbin/lsof"
    listing = read_command([lsof, "-a", "-p", str(pid), "-d", "txt", "-Fn"]) or ""
    versions = {
        match.group(1)
        for match in (CELLAR.search(line) for line in listing.splitlines())
        if match
    }
    return versions.pop() if len(versions) == 1 else UNKNOWN


def file_identity(path):
    try:
        status = os.stat(path)
    except OSError:
        return None
    return status.st_dev, status.st_ino


def tab_roots():
    """Root PID of each live terminal, or None when hc cannot read them all.

    One unread terminal can be a second tab above any wrapper, so a partial
    list cannot show that a wrapper has exactly one tab.
    """
    try:
        listing = json.loads(read_command(["hc", "ls", "--json"]) or "")
        addresses = [terminal["address"] for terminal in listing["terminals"]]
    except (ValueError, KeyError, TypeError):
        return None
    roots = {}
    for address in addresses:
        try:
            pid = json.loads(read_command(["hc", "get", address, "--json"]) or "")["pid"]
        except (ValueError, KeyError, TypeError):
            return None
        if isinstance(pid, bool) or not isinstance(pid, int) or pid <= 0:
            return None
        roots.setdefault(pid, set()).add(address)
    return roots


def owning_tab(pid, parents, roots):
    """The one tab whose root process is the wrapper or above it."""
    tabs, seen = set(), set()
    while pid in parents or pid in roots:
        if pid in seen:
            return UNKNOWN
        seen.add(pid)
        tabs |= roots.get(pid, set())
        pid = parents.get(pid)
    return tabs.pop() if len(tabs) == 1 else UNKNOWN


def snapshot(args):
    try:
        found = subprocess.run(
            # The macOS pgrep leaves out its own ancestors unless it gets -a.
            ["pgrep"] + (["-a"] if sys.platform == "darwin" else []) + ["-x", "claudectl"],
            stdout=subprocess.PIPE,
            universal_newlines=True, timeout=30, check=False,
        )
    except (OSError, subprocess.SubprocessError) as error:
        raise InputError(f"pgrep: {error}") from error
    if found.returncode not in (0, 1):
        raise InputError(f"pgrep exited {found.returncode}")
    # The time of the PID list: the moment pgrep returned it. A wrapper that
    # started while pgrep ran can be in the list, so an earlier time could put
    # a later arrival in the starting snapshot. A roll after it belongs to a
    # later census.
    captured = show_time(datetime.now(timezone.utc))
    parents = {}
    for line in (read_command(["ps", "-axo", "pid=,ppid="]) or "").splitlines():
        pair = line.split()
        if len(pair) == 2 and pair[0].isdigit() and pair[1].isdigit():
            parents[int(pair[0])] = int(pair[1])
    roots = tab_roots()
    if roots is None:
        print("release-census: hc cannot read each terminal; each tab is unknown", file=sys.stderr)
    if not parents:
        print("release-census: ps gave no process table; each tab is unknown", file=sys.stderr)
    wrappers = [
        {
            "tab": owning_tab(pid, parents, roots or {}) if parents else UNKNOWN,
            "pid": pid,
            "form": wrapper_form(pid),
            "version": loaded_version(pid, args.proc_root),
        }
        for pid in sorted(int(word) for word in found.stdout.split() if word.isdigit())
    ]
    wrappers.sort(key=lambda row: (row["tab"], row["pid"]))
    lines = ",\n".join("    " + json.dumps(row) for row in wrappers)
    print(
        "{\n"
        '  "schema": 1,\n'
        f'  "host": {json.dumps(args.host)},\n'
        f'  "captured_at": "{captured}",\n'
        '  "wrappers": [' + ("\n" + lines + "\n  " if lines else "") + "]\n"
        "}"
    )
    return 0


def main(argv=None):
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    commands = parser.add_subparsers(dest="command", required=True)
    checker = commands.add_parser("check", help="compare a starting snapshot with the records")
    checker.add_argument("--start", required=True, help="starting snapshot (JSON)")
    checker.add_argument("--receipts", required=True, help="directory of roll logs (*.log)")
    checker.add_argument("--dispositions", help="exemptions and retirements (JSON)")
    checker.add_argument("--target", required=True, help="target version, such as 0.1.60")
    checker.add_argument("--since", required=True, help="release start, UTC")
    checker.add_argument("--cutoff", required=True, help="ignore records after this UTC time")
    checker.add_argument("--current", help="later snapshot, to count later arrivals")
    checker.set_defaults(run=check)
    capture = commands.add_parser("snapshot", help="print a dated census of this host")
    capture.add_argument("--host", default=UNKNOWN, help="name of this host for the record")
    capture.add_argument("--proc-root", default="/proc", help=argparse.SUPPRESS)
    capture.set_defaults(run=snapshot)
    args = parser.parse_args(argv)
    try:
        return args.run(args)
    except InputError as error:
        print(f"release-census: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
