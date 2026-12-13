# December 12 replay fixture (v0.1.60, Mac mini)

This fixture holds the fields that FLT-2520 gives for the v0.1.60 roll. It is
not a copy of the Mac records.

- `start.json`: the nine starting tabs at the 07:00:41 UTC tag push. Eight ran
  0.1.59. The exempt tab t39s ran 0.1.58 and its wrapper form is not recorded.
- `receipts/`: one log for each eligible tab. The `ARMED` row binds the tab to
  its starting PID. The `NEW wrapper` row gives the new PID, the loaded version
  and the receipt time. The `ARMED` times are not recorded, so the rows have
  none.
- `dispositions.json`: the Guide exemption for t39s. The card calls it a
  release-time exemption, so the fixture dates it at the tag push.
- `later.json`: the census of 2026-12-13 at 01:14 UTC (minute precision). It
  adds three later arrivals: t10kk, t10mj and t10mm.
