# Release census

`scripts/release_census.py` shows which starting tabs reached a claudectl
release and when. It only reads. It does not roll, stop or start a wrapper.

Terms:

- **Starting tab**: a terminal tab that had a claudectl wrapper when the release
  started. A wrapper is a `claudectl run` or `claudectl server run` process.
- **Receipt**: a dated roll-log record that binds a tab and its starting PID to
  a new PID that loaded the target version.
- **Later arrival**: a tab with a known name that is in a later census but not
  in the starting snapshot. Later arrivals have their own count and never close
  a roll. Wrappers with an unknown tab in that census have a separate count.

## 1. Capture the starting snapshot

Run this on the host when the release starts, before the first roll:

```sh
scripts/release_census.py snapshot --host mac-mini > start.json
```

Each row has the tab, the PID, the wrapper form and the loaded version. The
version is the one that the process loaded, not the one of a newer binary on
disk. On macOS it comes from the Homebrew Cellar path of the process image.
The tab is the one `hc` terminal whose root process is the wrapper or its
ancestor. The time of the snapshot, `captured_at`, is the time when `pgrep`
returned the PID list. The reads for the tab, the form and the version come
after this time. A wrapper that started while `pgrep` ran can be in the list,
and its row is not dated before that start. A receipt older than
`captured_at` is a conflict, so capture the snapshot before the first roll.

The census never runs the image of a process. On Linux it asks the
`claudectl` on `PATH` for its version, and only when the process runs that
same file. For each other process, such as one whose image an upgrade
replaced, the version is `unknown`. Such a tab is open until a receipt, an
exemption or a retirement for its PID closes it.

A field that cannot be read is `unknown`. A wrapper below two tabs, or below
none, has the tab `unknown`. If `hc` cannot read one terminal, each tab is
`unknown`. A wrapper whose program path has a space has the form `unknown`. Other claudectl commands have the form
`unclassified`; they stay visible but are not counted.

## 2. Check the roll

```sh
scripts/release_census.py check \
  --start start.json \
  --receipts <directory of roll logs> \
  --dispositions dispositions.json \
  --target 0.1.60 \
  --since 2026-12-12T07:00:41Z \
  --cutoff 2026-12-12T10:14:20Z
```

- `--since` is the release start, such as the tag push. `--cutoff` is the time
  of the report. Records after the cutoff are ignored. All times are UTC.
- `--dispositions` and `--current <snapshot>` are optional. `--current` is a later
  snapshot of the same host, captured after the starting snapshot and at or
  before the cutoff.
  It gives the later arrivals.
- The same input files and cutoff always give the same output.

The check prints one row for each starting tab:

| Disposition          | Meaning                                                         |
| -------------------- | --------------------------------------------------------------- |
| `rolled`             | The tab has its own receipt for the target version.             |
| `on-target-at-start` | The starting wrapper had already loaded the target version.     |
| `exempt`             | An owner exemption names this tab and PID.                      |
| `retired`            | A recorded retirement names this tab and PID.                   |
| `missing`            | No dated record closes the tab.                                 |
| `conflict`           | A record names the tab with a different identity.               |
| `unknown`            | The snapshot has no certain tab or PID, so no record can match. |

`missing`, `conflict` and `unknown` leave the roll `OPEN` (exit status 1). The
roll is `COMPLETE` (exit status 0) only when no starting tab is open. Exit
status 2 means that an input is unusable. Exempt and retired tabs are not
eligible tabs. The elapsed time runs from `--since` to the last receipt.

A `conflict` has one of these causes:

- The starting snapshot has two wrappers in the tab. The summary counts that
  tab one time.
- No `ARMED` row binds one tab, one starting PID and its version.
- The log name, the `ARMED` row or the `NEW wrapper` row name different tabs.
- The `ARMED` row binds a PID or a version that is not the starting one, or
  its `ver=` is blank and the starting version is not exact.
- The `ARMED` row is later than the `NEW wrapper` row.
- The receipt is older than the release start or the starting snapshot.
- The `NEW wrapper` or `RECEIPT` row gives no new PID, a starting PID, or a
  PID that another tab has in a receipt or in a census after the receipt.
- A census after the receipt shows the new PID on another version, or as a
  command that is not a wrapper.
- A `RECEIPT` row does not name the tab of its log, or two `RECEIPT` rows for
  the tab give different new PIDs or versions.
- A census after a `RECEIPT` row shows the tab on another version.
- An exemption or retirement names a different PID.
- A retirement is older than the starting snapshot. An exemption can be older,
  because an owner can exempt a tab before the release.
- A census taken after the receipt or the retirement still shows the starting
  PID in the tab.

## Record formats

Roll logs are the Guide roll logs: `*.log` files named
`roll<release>-<tab>-<YYYYMMDD>.log`. The check ignores a file with another
name. The directory can also hold the logs of prior releases: the check ignores
a receipt from before `--since` for another version. An old receipt for the
target version is a conflict. It reads four kinds of row and ignores the others:

```text
2026-12-12T07:41:19Z STOP deadline, no roll
2026-12-12T10:13:35Z ARMED pid=18094 tab=t1014 old=73012 ver=0.1.59 zsh=54585 sid=<redacted>
2026-12-12T10:14:20Z NEW wrapper pid=23550 ver=0.1.60
2026-12-13T10:16:46Z RECEIPT tab=t1mm new_pid=54792 ver=claudectl 0.1.61; recovered by hand
```

- `ARMED` binds the tab (`tab=`) to its starting PID (`old=`) and the version
  of that wrapper (`ver=`). `pid=` on this row is the roll helper and is not
  read. A blank `ver=` means that the wrapper exited before the row; the
  starting snapshot then gives the version.
- `STOP` ends the `ARMED` row before it. A retry needs a new `ARMED` row.
- `NEW wrapper` is the receipt. It must start with a UTC time that ends in `Z`
  and give the new PID (`pid=`) and the exact loaded version (`ver=`). It
  uses the last `ARMED` row before it, and uses it up: a second attempt needs
  its own `ARMED` row.
- `RECEIPT` is a manual receipt for a tab that was recovered without the roll
  helper. No `ARMED` row binds it to the starting PID, so it closes the tab only
  when a `--current` census from the time of the row or later shows the tab on
  the target version. Without that census the tab is `missing`. It must start with a UTC time and give the
  tab (`tab=`), the new PID (`new_pid=`) and the loaded version (`ver=`, with
  or without `claudectl` before the number). Text after a semicolon is a
  comment.

Each field that the check reads must occur one time only in its row, with a
whole value: a tab name, a positive PID, an exact version. A time can have up
to six fraction digits. A row that does not meet this is not a receipt, or
binds nothing, and the tab stays open.

Exemptions and retirements:

```json
{
  "schema": 1,
  "dispositions": [
    {
      "tab": "t39s",
      "pid": 11934,
      "kind": "exemption",
      "at": "2026-12-12T07:00:41Z",
      "owner": "Guide hc:t1mm",
      "reason": "NO-ROLL exemption on 0.1.58"
    }
  ]
}
```

`kind` is `exemption` or `retirement`. Each field is required.

## December 12 replay

`tests/fixtures/release-census/20261212-v0.1.60` holds the v0.1.60 roll on the
Mac mini. Nine tabs started and eight were eligible.

| Cutoff (UTC) | Eligible tabs on 0.1.60 | Result                     |
| ------------ | ----------------------- | -------------------------- |
| 08:56:39     | 6 of 8                  | OPEN                       |
| 10:02:05     | 7 of 8                  | OPEN                       |
| 10:13:35     | 7 of 8                  | OPEN (t1014 on 0.1.59)     |
| 10:14:20     | 8 of 8, one exemption   | COMPLETE, elapsed 3h13m39s |

The census of 2026-12-13 at 01:14 UTC adds three later arrivals. With that
census and cutoff, and without the t1014 log, the roll stays OPEN.
`tests/release_census_test.py` runs this replay.
