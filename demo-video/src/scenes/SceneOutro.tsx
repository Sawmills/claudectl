import React from "react";
import { interpolate, spring, useCurrentFrame, useVideoConfig } from "remotion";
import { Badge, COLORS, SceneShell, TerminalWindow, typeText } from "../theme";

export const SceneOutro: React.FC = () => {
  const frame = useCurrentFrame();
  const { fps } = useVideoConfig();

  const cardSpring = spring({
    frame,
    fps,
    config: { damping: 16, stiffness: 120 },
  });

  const line1 = typeText("brew install Sawmills/tap/claudectl", frame, 10, 2.0);
  const line2 = typeText(
    "claudectl server connect https://accounts.example.com --name laptop",
    frame,
    32,
    2.4,
  );
  const line3 = typeText("claudectl use && claudectl run", frame, 60, 1.8);

  return (
    <SceneShell accent={COLORS.coralBright}>
      <div
        style={{
          height: "100%",
          padding: "0 140px",
          display: "flex",
          flexDirection: "column",
          alignItems: "center",
          justifyContent: "center",
          gap: 32,
          textAlign: "center",
        }}
      >
        <div
          style={{
            opacity: cardSpring,
            transform: `translateY(${interpolate(cardSpring, [0, 1], [20, 0])}px)`,
          }}
        >
          <div
            style={{
              fontSize: 72,
              fontWeight: 800,
              letterSpacing: "-0.04em",
              background: `linear-gradient(120deg, ${COLORS.text} 20%, ${COLORS.coralBright} 64%, ${COLORS.amber} 100%)`,
              WebkitBackgroundClip: "text",
              WebkitTextFillColor: "transparent",
            }}
          >
            Keep Claude Code flowing
          </div>
          <div style={{ marginTop: 12, fontSize: 26, color: COLORS.textMuted }}>
            Install via Homebrew or Cargo. Runs on macOS and Linux.
          </div>
        </div>

        <TerminalWindow
          title="Get started in 30 seconds"
          style={{ width: "100%", maxWidth: 1180, textAlign: "left" }}
        >
          <div
            style={{
              display: "flex",
              flexDirection: "column",
              gap: 16,
              fontSize: 23,
            }}
          >
            <div>
              <span style={{ color: COLORS.coralBright }}>❯ </span>
              <span style={{ color: COLORS.text }}>{line1}</span>
            </div>
            {frame > 30 ? (
              <div>
                <span style={{ color: COLORS.amber }}>❯ </span>
                <span style={{ color: COLORS.text }}>{line2}</span>
              </div>
            ) : null}
            {frame > 58 ? (
              <div>
                <span style={{ color: COLORS.emerald }}>❯ </span>
                <span style={{ color: COLORS.text }}>{line3}</span>
              </div>
            ) : null}
          </div>
        </TerminalWindow>

        <div
          style={{
            display: "flex",
            gap: 16,
            opacity: interpolate(frame, [66, 86], [0, 1], {
              extrapolateLeft: "clamp",
              extrapolateRight: "clamp",
            }),
          }}
        >
          <Badge
            label="github.com/Sawmills/claudectl"
            color={COLORS.coralBright}
            bg={COLORS.coralSoft}
          />
          <Badge
            label="Apache-2.0 · Sawmills"
            color={COLORS.amber}
            bg={COLORS.amberSoft}
          />
          <Badge
            label="Companions: codexctl · agyctl"
            color={COLORS.emerald}
            bg={COLORS.emeraldSoft}
          />
        </div>
      </div>
    </SceneShell>
  );
};
