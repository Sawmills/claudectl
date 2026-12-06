import React from "react";
import { interpolate, spring, useCurrentFrame, useVideoConfig } from "remotion";
import { COLORS, FONTS, SceneShell, TerminalWindow, typeText } from "../theme";

interface UsageRow {
  alias: string;
  plan: string;
  fiveH: number;
  sevenD: number;
  resetsIn: string;
  offers: string;
  pace: string;
  color: string;
  chosen?: boolean;
}

const ROWS: UsageRow[] = [
  {
    alias: "work",
    plan: "Max",
    fiveH: 18,
    sevenD: 34,
    resetsIn: "in 2d 06h",
    offers: "1",
    pace: "-6 behind",
    color: COLORS.emerald,
    chosen: true,
  },
  {
    alias: "personal",
    plan: "Pro",
    fiveH: 6,
    sevenD: 14,
    resetsIn: "in 4d 18h",
    offers: "0",
    pace: "-11 behind",
    color: COLORS.coralBright,
  },
  {
    alias: "ci-pool",
    plan: "Max",
    fiveH: 84,
    sevenD: 79,
    resetsIn: "in 1d 12h",
    offers: "2",
    pace: "+18 ahead",
    color: COLORS.amber,
  },
];

export const SceneUsageStatus: React.FC = () => {
  const frame = useCurrentFrame();
  const { fps } = useVideoConfig();

  const headerOpacity = interpolate(frame, [0, 18], [0, 1], {
    extrapolateRight: "clamp",
  });
  const cmd = typeText("claudectl status", frame, 8, 1.5);
  const showTable = frame > 26;

  return (
    <SceneShell
      stepLabel="01 / Usage Windows & Weekly Pace"
      accent={COLORS.coralBright}
    >
      <div
        style={{
          padding: "112px 72px 56px",
          height: "100%",
          boxSizing: "border-box",
          display: "flex",
          flexDirection: "column",
          gap: 26,
        }}
      >
        <div style={{ opacity: headerOpacity }}>
          <div
            style={{
              fontSize: 50,
              fontWeight: 750,
              letterSpacing: "-0.03em",
              lineHeight: 1.12,
            }}
          >
            Track 5-hour, weekly, and model limits across every account
          </div>
          <div style={{ marginTop: 10, fontSize: 24, color: COLORS.textMuted }}>
            Combine local profiles and server accounts in one table—with{" "}
            <span style={{ fontFamily: FONTS.mono, color: COLORS.coralBright }}>
              --cached
            </span>
            ,{" "}
            <span style={{ fontFamily: FONTS.mono, color: COLORS.amber }}>
              --details
            </span>
            , and versioned{" "}
            <span style={{ fontFamily: FONTS.mono, color: COLORS.emerald }}>
              --json
            </span>
            .
          </div>
        </div>

        <TerminalWindow title="zsh — claudectl status" style={{ flex: 1 }}>
          <div style={{ fontSize: 23, marginBottom: 20 }}>
            <span style={{ color: COLORS.coralBright }}>❯ </span>
            <span style={{ color: COLORS.text }}>{cmd}</span>
            {frame < 28 ? (
              <span
                style={{
                  display: "inline-block",
                  width: 11,
                  height: 24,
                  backgroundColor: COLORS.coralBright,
                  marginLeft: 4,
                  verticalAlign: "middle",
                  opacity: Math.floor(frame / 6) % 2 === 0 ? 1 : 0,
                }}
              />
            ) : null}
          </div>

          {showTable ? (
            <div style={{ display: "flex", flexDirection: "column", gap: 14 }}>
              <div
                style={{
                  display: "grid",
                  gridTemplateColumns:
                    "165px 95px 125px 255px 155px 105px 160px",
                  fontSize: 16,
                  color: COLORS.textDim,
                  padding: "0 18px 8px",
                  borderBottom: `1px solid ${COLORS.border}`,
                  textTransform: "uppercase",
                  letterSpacing: "0.08em",
                }}
              >
                <div>Account</div>
                <div>Plan</div>
                <div>5h Used</div>
                <div>7d Weekly</div>
                <div>Resets In</div>
                <div>Offers</div>
                <div>Pace</div>
              </div>

              {ROWS.map((row, idx) => {
                const rowSpring = spring({
                  frame: frame - 30 - idx * 10,
                  fps,
                  config: { damping: 18, stiffness: 130 },
                });
                const barWidth = interpolate(
                  frame,
                  [36 + idx * 10, 68 + idx * 10],
                  [0, row.sevenD],
                  { extrapolateLeft: "clamp", extrapolateRight: "clamp" },
                );
                return (
                  <div
                    key={row.alias}
                    style={{
                      opacity: rowSpring,
                      transform: `translateY(${interpolate(rowSpring, [0, 1], [16, 0])}px)`,
                      display: "grid",
                      gridTemplateColumns:
                        "165px 95px 125px 255px 155px 105px 160px",
                      alignItems: "center",
                      padding: "16px 18px",
                      borderRadius: 12,
                      backgroundColor: COLORS.surface,
                      border: `1px solid ${row.chosen ? COLORS.emerald + "66" : COLORS.border}`,
                      fontSize: 19,
                    }}
                  >
                    <div style={{ fontWeight: 700, color: COLORS.text }}>
                      {row.chosen ? "* " : "  "}
                      {row.alias}
                    </div>
                    <div style={{ color: COLORS.textMuted }}>{row.plan}</div>
                    <div
                      style={{
                        color: row.fiveH >= 80 ? COLORS.amber : COLORS.text,
                        fontWeight: row.fiveH >= 80 ? 700 : 400,
                      }}
                    >
                      {row.fiveH}%
                    </div>
                    <div
                      style={{
                        display: "flex",
                        alignItems: "center",
                        gap: 12,
                      }}
                    >
                      <div
                        style={{
                          width: 150,
                          height: 12,
                          borderRadius: 999,
                          backgroundColor: "#32241D",
                          overflow: "hidden",
                        }}
                      >
                        <div
                          style={{
                            width: `${barWidth}%`,
                            height: "100%",
                            borderRadius: 999,
                            backgroundColor: row.color,
                          }}
                        />
                      </div>
                      <span style={{ color: row.color, fontWeight: 700 }}>
                        {Math.round(barWidth)}%
                      </span>
                    </div>
                    <div style={{ color: COLORS.textMuted }}>
                      {row.resetsIn}
                    </div>
                    <div
                      style={{
                        color:
                          row.offers !== "0" ? COLORS.amber : COLORS.textDim,
                        fontWeight: row.offers !== "0" ? 700 : 400,
                      }}
                    >
                      {row.offers}
                    </div>
                    <div style={{ color: row.color }}>{row.pace}</div>
                  </div>
                );
              })}

              <div
                style={{
                  marginTop: 6,
                  opacity: interpolate(frame, [76, 92], [0, 1], {
                    extrapolateLeft: "clamp",
                    extrapolateRight: "clamp",
                  }),
                  display: "flex",
                  alignItems: "center",
                  justifyContent: "space-between",
                  padding: "14px 20px",
                  borderRadius: 12,
                  backgroundColor: "rgba(224, 122, 87, 0.12)",
                  border: `1px solid ${COLORS.coral}44`,
                  fontSize: 18,
                }}
              >
                <div>
                  <span style={{ color: COLORS.emerald, fontWeight: 700 }}>
                    Next: claudectl run work
                  </span>{" "}
                  <span style={{ color: COLORS.textMuted }}>
                    · earliest weekly reset with &lt;80% 5h use &amp; extra
                    usage off
                  </span>
                </div>
                <div style={{ color: COLORS.amber }}>3/3 on server</div>
              </div>

              <div
                style={{
                  opacity: interpolate(frame, [92, 108], [0, 1], {
                    extrapolateLeft: "clamp",
                    extrapolateRight: "clamp",
                  }),
                  display: "flex",
                  gap: 16,
                  fontSize: 16,
                  color: COLORS.textMuted,
                  paddingTop: 6,
                }}
              >
                <div
                  style={{
                    flex: 1,
                    padding: "12px 16px",
                    borderRadius: 10,
                    backgroundColor: COLORS.surface,
                    border: `1px solid ${COLORS.border}`,
                  }}
                >
                  <span style={{ color: COLORS.coralBright }}>❯ </span>
                  claudectl status --cached · zero network requests
                </div>
                <div
                  style={{
                    padding: "12px 16px",
                    borderRadius: 10,
                    backgroundColor: COLORS.surface,
                    border: `1px solid ${COLORS.border}`,
                  }}
                >
                  <span style={{ color: COLORS.emerald }}>❯ </span>
                  claudectl status --json
                </div>
              </div>
            </div>
          ) : null}
        </TerminalWindow>
      </div>
    </SceneShell>
  );
};
