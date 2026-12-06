import React from "react";
import { interpolate, spring, useCurrentFrame, useVideoConfig } from "remotion";
import { COLORS, FONTS, SceneShell, TerminalWindow, typeText } from "../theme";

export const SceneResetsGuards: React.FC = () => {
  const frame = useCurrentFrame();
  const { fps } = useVideoConfig();

  const cmd = typeText("claudectl reset ci-pool", frame, 8, 1.7);
  const resetProgress = interpolate(frame, [52, 82], [100, 0], {
    extrapolateLeft: "clamp",
    extrapolateRight: "clamp",
  });

  const shields = [
    {
      title: "Extra-Usage Exclusion",
      detail:
        "Automatic use and run exclude accounts with <=5% weekly headroom or extra usage enabled (or unknown).",
      accent: COLORS.coralBright,
    },
    {
      title: "Active Refresh Ownership",
      detail:
        "Never auto-refreshes a local active login; Claude Code keeps sole refresh ownership.",
      accent: COLORS.emerald,
    },
    {
      title: "macOS Keychain Preflight",
      detail:
        "Checks Keychain unlock before opening OAuth and hands prompts directly to security(1).",
      accent: COLORS.amber,
    },
  ];

  return (
    <SceneShell
      stepLabel="03 / Limit-Reset Offers & Billing Guards"
      accent={COLORS.emerald}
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
        <div>
          <div
            style={{
              fontSize: 50,
              fontWeight: 750,
              letterSpacing: "-0.03em",
              lineHeight: 1.12,
            }}
          >
            Redeem limit resets explicitly. Block accidental extra usage.
          </div>
          <div style={{ marginTop: 10, fontSize: 24, color: COLORS.textMuted }}>
            Preview offers with{" "}
            <span style={{ fontFamily: FONTS.mono, color: COLORS.amber }}>
              --dry-run
            </span>
            , then redeem through the audited, idempotent Apply path.
          </div>
        </div>

        <div style={{ display: "flex", gap: 32, flex: 1 }}>
          <TerminalWindow title="zsh — claudectl reset" style={{ flex: 1.12 }}>
            <div style={{ fontSize: 21, marginBottom: 18 }}>
              <span style={{ color: COLORS.emerald }}>❯ </span>
              <span style={{ color: COLORS.text }}>{cmd}</span>
            </div>

            <div
              style={{
                opacity: interpolate(frame, [28, 38], [0, 1], {
                  extrapolateLeft: "clamp",
                  extrapolateRight: "clamp",
                }),
                display: "flex",
                flexDirection: "column",
                gap: 16,
              }}
            >
              <div
                style={{
                  padding: "16px 18px",
                  borderRadius: 12,
                  backgroundColor: COLORS.surface,
                  border: `1px solid ${COLORS.border}`,
                  fontSize: 17,
                  lineHeight: 1.6,
                }}
              >
                <div style={{ color: COLORS.textMuted }}>
                  Account:{" "}
                  <strong style={{ color: COLORS.text }}>ci-pool</strong> (fresh
                  exhausted 7-day window)
                </div>
                <div style={{ color: COLORS.amber }}>
                  Offer selected: soonest-expiring weekly grant (idempotent ID
                  sealed)
                </div>
              </div>

              <div
                style={{
                  padding: "18px 20px",
                  borderRadius: 12,
                  backgroundColor: COLORS.surface,
                  border: `1px solid ${resetProgress < 20 ? COLORS.emerald : COLORS.rose}55`,
                }}
              >
                <div
                  style={{
                    display: "flex",
                    justifyContent: "space-between",
                    fontSize: 18,
                    marginBottom: 10,
                  }}
                >
                  <span style={{ color: COLORS.textMuted }}>
                    ci-pool · 7-Day Weekly Window
                  </span>
                  <span
                    style={{
                      fontWeight: 700,
                      color: resetProgress < 20 ? COLORS.emerald : COLORS.rose,
                    }}
                  >
                    {Math.round(resetProgress)}%
                  </span>
                </div>
                <div
                  style={{
                    height: 16,
                    borderRadius: 999,
                    backgroundColor: "#32241D",
                    overflow: "hidden",
                  }}
                >
                  <div
                    style={{
                      width: `${resetProgress}%`,
                      height: "100%",
                      borderRadius: 999,
                      backgroundColor:
                        resetProgress < 20 ? COLORS.emerald : COLORS.rose,
                    }}
                  />
                </div>
              </div>

              <div
                style={{
                  opacity: interpolate(frame, [84, 98], [0, 1], {
                    extrapolateLeft: "clamp",
                    extrapolateRight: "clamp",
                  }),
                  padding: "14px 18px",
                  borderRadius: 12,
                  backgroundColor: COLORS.emeraldSoft,
                  border: `1px solid ${COLORS.emerald}55`,
                  color: COLORS.emerald,
                  fontSize: 18,
                  fontWeight: 600,
                }}
              >
                ✔ Limit reset applied · Audited on account server (1 offer left)
              </div>

              <div
                style={{
                  opacity: interpolate(frame, [96, 110], [0, 1], {
                    extrapolateLeft: "clamp",
                    extrapolateRight: "clamp",
                  }),
                  padding: "14px 18px",
                  borderRadius: 12,
                  backgroundColor: COLORS.surface,
                  border: `1px solid ${COLORS.border}`,
                  fontSize: 16,
                  color: COLORS.textMuted,
                  display: "flex",
                  justifyContent: "space-between",
                }}
              >
                <span>
                  <span style={{ color: COLORS.amber }}>❯ </span>
                  claudectl reset ci-pool --dry-run
                </span>
                <span style={{ color: COLORS.coralBright }}>
                  preview before redeeming
                </span>
              </div>
            </div>
          </TerminalWindow>

          <div
            style={{
              flex: 0.9,
              display: "flex",
              flexDirection: "column",
              justifyContent: "space-between",
              gap: 18,
            }}
          >
            {shields.map((card, idx) => {
              const s = spring({
                frame: frame - 26 - idx * 14,
                fps,
                config: { damping: 18, stiffness: 130 },
              });
              return (
                <div
                  key={card.title}
                  style={{
                    flex: 1,
                    opacity: s,
                    transform: `translateY(${interpolate(s, [0, 1], [18, 0])}px)`,
                    backgroundColor: COLORS.bgElevated,
                    border: `1px solid ${card.accent}44`,
                    borderRadius: 16,
                    padding: "22px 24px",
                    display: "flex",
                    flexDirection: "column",
                    justifyContent: "center",
                    gap: 8,
                  }}
                >
                  <div
                    style={{
                      fontFamily: FONTS.mono,
                      fontSize: 20,
                      fontWeight: 700,
                      color: card.accent,
                    }}
                  >
                    {card.title}
                  </div>
                  <div
                    style={{
                      fontSize: 18,
                      lineHeight: 1.45,
                      color: COLORS.textMuted,
                    }}
                  >
                    {card.detail}
                  </div>
                </div>
              );
            })}
          </div>
        </div>
      </div>
    </SceneShell>
  );
};
