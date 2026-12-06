import React from "react";
import { interpolate, spring, useCurrentFrame, useVideoConfig } from "remotion";
import {
  Badge,
  COLORS,
  FONTS,
  SceneShell,
  TerminalWindow,
  typeText,
} from "../theme";

export const SceneShimFailover: React.FC = () => {
  const frame = useCurrentFrame();
  const { fps } = useVideoConfig();

  const cmd = typeText("claudectl use && claude", frame, 8, 1.8);

  const events = [
    {
      at: 28,
      text: "✔ Default server account set to work (PATH shim active)",
      color: COLORS.emerald,
    },
    {
      at: 48,
      text: "⚡ Launching qualified Claude build with access-only token",
      color: COLORS.coralBright,
    },
    {
      at: 68,
      text: "⚠ Usage limit reached on work · waiting for quiet window",
      color: COLORS.amber,
    },
    {
      at: 90,
      text: "↻ Resuming --resume SESSION_ID on personal (model preserved)",
      color: COLORS.cyan,
    },
    {
      at: 112,
      text: "✔ Session active on personal · ~/.claude skills & memory intact",
      color: COLORS.emerald,
    },
  ];

  return (
    <SceneShell
      stepLabel="02 / Plain claude Shim & Bounded Recovery"
      accent={COLORS.amber}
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
            Run plain claude with automatic selection and quiet failover
          </div>
          <div style={{ marginTop: 10, fontSize: 24, color: COLORS.textMuted }}>
            Waits for running turns, cron cooldowns, and production holds—then
            resumes with the exact last{" "}
            <span style={{ fontFamily: FONTS.mono, color: COLORS.text }}>
              /model
            </span>{" "}
            ID.
          </div>
        </div>

        <div style={{ display: "flex", gap: 32, flex: 1 }}>
          <TerminalWindow
            title="zsh — plain claude via PATH shim"
            style={{ flex: 1.18 }}
          >
            <div style={{ fontSize: 21, marginBottom: 20 }}>
              <span style={{ color: COLORS.coralBright }}>❯ </span>
              <span style={{ color: COLORS.text }}>{cmd}</span>
            </div>

            <div style={{ display: "flex", flexDirection: "column", gap: 15 }}>
              {events.map((ev) => {
                const s = spring({
                  frame: frame - ev.at,
                  fps,
                  config: { damping: 18, stiffness: 130 },
                });
                return (
                  <div
                    key={ev.text}
                    style={{
                      opacity: s,
                      transform: `translateX(${interpolate(s, [0, 1], [-18, 0])}px)`,
                      fontSize: 18,
                      lineHeight: 1.45,
                      color: ev.color,
                      padding: "11px 14px",
                      borderRadius: 10,
                      backgroundColor: COLORS.surface,
                      border: `1px solid ${ev.color}33`,
                    }}
                  >
                    {ev.text}
                  </div>
                );
              })}
            </div>
          </TerminalWindow>

          <div
            style={{
              flex: 0.86,
              display: "flex",
              flexDirection: "column",
              justifyContent: "space-between",
              gap: 20,
            }}
          >
            <div
              style={{
                flex: 1,
                backgroundColor: COLORS.bgElevated,
                border: `1px solid ${COLORS.coral}55`,
                borderRadius: 18,
                padding: 26,
                display: "flex",
                flexDirection: "column",
                justifyContent: "center",
                gap: 12,
              }}
            >
              <Badge
                label="Host Config Preserved"
                color={COLORS.coralBright}
                bg={COLORS.coralSoft}
                style={{
                  fontSize: 15,
                  padding: "5px 12px",
                  alignSelf: "flex-start",
                }}
              />
              <div style={{ fontSize: 23, fontWeight: 700 }}>
                Your ~/.claude stays byte-identical
              </div>
              <div
                style={{
                  fontSize: 17,
                  lineHeight: 1.5,
                  color: COLORS.textMuted,
                }}
              >
                Conversations, skills, hooks, memory, and folder trust stay
                local. Only{" "}
                <span style={{ fontFamily: FONTS.mono, color: COLORS.text }}>
                  CLAUDE_CODE_OAUTH_TOKEN
                </span>{" "}
                is scoped to the session; refresh credentials never touch disk.
              </div>
            </div>

            <div
              style={{
                flex: 1,
                backgroundColor: COLORS.bgElevated,
                border: `1px solid ${COLORS.amber}55`,
                borderRadius: 18,
                padding: 26,
                display: "flex",
                flexDirection: "column",
                justifyContent: "center",
                gap: 12,
              }}
            >
              <Badge
                label="Production Holds"
                color={COLORS.amber}
                bg={COLORS.amberSoft}
                style={{
                  fontSize: 15,
                  padding: "5px 12px",
                  alignSelf: "flex-start",
                }}
              />
              <div style={{ fontSize: 23, fontWeight: 700 }}>
                Freeze restarts during critical work
              </div>
              <div
                style={{
                  fontFamily: FONTS.mono,
                  fontSize: 16,
                  padding: "10px 14px",
                  borderRadius: 10,
                  backgroundColor: COLORS.surface,
                  color: COLORS.amber,
                }}
              >
                ❯ claudectl hold start --reason &quot;deploy&quot; &amp;&amp;
                deploy &amp;&amp; claudectl hold end
              </div>
              <div style={{ fontSize: 16, color: COLORS.textMuted }}>
                Blocks token renewal, auth recovery, and failover until ended.
              </div>
            </div>
          </div>
        </div>
      </div>
    </SceneShell>
  );
};
