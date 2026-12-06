import React from "react";
import { interpolate, spring, useCurrentFrame, useVideoConfig } from "remotion";
import { Badge, COLORS, FONTS, SceneShell } from "../theme";

export const SceneIntro: React.FC = () => {
  const frame = useCurrentFrame();
  const { fps } = useVideoConfig();

  const logoSpring = spring({
    frame,
    fps,
    config: { damping: 16, stiffness: 120 },
  });
  const subOpacity = interpolate(frame, [16, 36], [0, 1], {
    extrapolateLeft: "clamp",
    extrapolateRight: "clamp",
  });
  const subY = interpolate(frame, [16, 36], [24, 0], {
    extrapolateLeft: "clamp",
    extrapolateRight: "clamp",
  });

  const pills = [
    {
      label: "Earliest Weekly Reset Priority",
      color: COLORS.coralBright,
      bg: COLORS.coralSoft,
    },
    {
      label: "Plain claude PATH Shim",
      color: COLORS.amber,
      bg: COLORS.amberSoft,
    },
    {
      label: "Bounded Failover & Holds",
      color: COLORS.emerald,
      bg: COLORS.emeraldSoft,
    },
    {
      label: "PostgreSQL HA & Limit Resets",
      color: COLORS.cyan,
      bg: COLORS.cyanSoft,
    },
  ];

  return (
    <SceneShell accent={COLORS.coralBright}>
      <div
        style={{
          height: "100%",
          display: "flex",
          flexDirection: "column",
          alignItems: "center",
          justifyContent: "center",
          padding: "0 120px",
          textAlign: "center",
        }}
      >
        <div
          style={{
            opacity: interpolate(frame, [0, 16], [0, 1], {
              extrapolateRight: "clamp",
            }),
            marginBottom: 24,
            fontFamily: FONTS.mono,
            fontSize: 20,
            color: COLORS.coralBright,
            letterSpacing: "0.14em",
            textTransform: "uppercase",
          }}
        >
          Open Source · Rust 2024 · Apache-2.0
        </div>

        <div
          style={{
            transform: `scale(${interpolate(logoSpring, [0, 1], [0.88, 1])}) translateY(${interpolate(logoSpring, [0, 1], [28, 0])}px)`,
            opacity: logoSpring,
            fontSize: 138,
            fontWeight: 800,
            letterSpacing: "-0.045em",
            lineHeight: 1.0,
            background: `linear-gradient(120deg, ${COLORS.text} 16%, ${COLORS.coralBright} 60%, ${COLORS.amber} 100%)`,
            WebkitBackgroundClip: "text",
            WebkitTextFillColor: "transparent",
          }}
        >
          claudectl
        </div>

        <div
          style={{
            marginTop: 28,
            maxWidth: 1140,
            fontSize: 38,
            fontWeight: 500,
            lineHeight: 1.35,
            color: COLORS.textMuted,
            opacity: subOpacity,
            transform: `translateY(${subY}px)`,
          }}
        >
          Multi-account manager, weekly capacity selector, and resilient session
          launcher for{" "}
          <span style={{ color: COLORS.text, fontWeight: 600 }}>
            Anthropic Claude Code
          </span>
          .
        </div>

        <div
          style={{
            marginTop: 50,
            display: "flex",
            flexWrap: "wrap",
            justifyContent: "center",
            gap: 16,
            maxWidth: 1240,
          }}
        >
          {pills.map((pill, idx) => {
            const p = spring({
              frame: frame - 32 - idx * 7,
              fps,
              config: { damping: 16, stiffness: 140 },
            });
            return (
              <div
                key={pill.label}
                style={{
                  opacity: p,
                  transform: `translateY(${interpolate(p, [0, 1], [18, 0])}px)`,
                }}
              >
                <Badge label={pill.label} color={pill.color} bg={pill.bg} />
              </div>
            );
          })}
        </div>

        <div
          style={{
            marginTop: 58,
            opacity: interpolate(frame, [66, 86], [0, 1], {
              extrapolateLeft: "clamp",
              extrapolateRight: "clamp",
            }),
            fontFamily: FONTS.mono,
            fontSize: 21,
            color: COLORS.textDim,
          }}
        >
          Refresh credentials stay on the server · Zero accidental extra usage ·
          macOS &amp; Linux
        </div>
      </div>
    </SceneShell>
  );
};
