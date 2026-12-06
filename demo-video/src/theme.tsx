import React from "react";
import { AbsoluteFill, interpolate, useCurrentFrame } from "remotion";

export const COLORS = {
  bg: "#0D0907",
  bgElevated: "#17110E",
  surface: "#211814",
  border: "#34251E",
  borderBright: "#4A352A",
  text: "#FAF6F2",
  textMuted: "#B7A69B",
  textDim: "#7D6B60",
  coral: "#E07A57",
  coralBright: "#F29979",
  coralSoft: "rgba(224, 122, 87, 0.16)",
  amber: "#F59E0B",
  amberSoft: "rgba(245, 158, 11, 0.15)",
  emerald: "#34D399",
  emeraldSoft: "rgba(52, 211, 153, 0.14)",
  cyan: "#38BDF8",
  cyanSoft: "rgba(56, 189, 248, 0.14)",
  rose: "#FB7185",
  roseSoft: "rgba(251, 113, 133, 0.15)",
} as const;

export const FONTS = {
  sans: '-apple-system, BlinkMacSystemFont, "SF Pro Display", "Inter", "Segoe UI", sans-serif',
  mono: '"SF Mono", "JetBrains Mono", Menlo, Monaco, Consolas, monospace',
} as const;

export function typeText(
  text: string,
  frame: number,
  startFrame: number,
  charsPerFrame = 1.6,
): string {
  const count = Math.floor(Math.max(0, frame - startFrame) * charsPerFrame);
  return text.slice(0, Math.min(text.length, count));
}

export const SceneShell: React.FC<{
  stepLabel?: string;
  accent?: string;
  children: React.ReactNode;
}> = ({ stepLabel, accent = COLORS.coralBright, children }) => {
  const frame = useCurrentFrame();
  const glowShift = interpolate(frame, [0, 150], [0, 40], {
    extrapolateRight: "clamp",
  });

  return (
    <AbsoluteFill
      style={{
        backgroundColor: COLORS.bg,
        fontFamily: FONTS.sans,
        color: COLORS.text,
        overflow: "hidden",
      }}
    >
      <div
        style={{
          position: "absolute",
          inset: 0,
          backgroundImage:
            "radial-gradient(rgba(215, 185, 165, 0.12) 1px, transparent 1px)",
          backgroundSize: "32px 32px",
          opacity: 0.5,
        }}
      />
      <div
        style={{
          position: "absolute",
          top: -220 + glowShift * 0.5,
          left: -180 + glowShift,
          width: 800,
          height: 800,
          borderRadius: "50%",
          background: `radial-gradient(circle, ${accent}26 0%, transparent 70%)`,
          filter: "blur(30px)",
        }}
      />
      <div
        style={{
          position: "absolute",
          bottom: -260,
          right: -160,
          width: 740,
          height: 740,
          borderRadius: "50%",
          background: `radial-gradient(circle, ${COLORS.amber}1C 0%, transparent 70%)`,
          filter: "blur(36px)",
        }}
      />

      {stepLabel ? (
        <div
          style={{
            position: "absolute",
            top: 40,
            left: 72,
            right: 72,
            display: "flex",
            alignItems: "center",
            justifyContent: "space-between",
            zIndex: 10,
          }}
        >
          <div style={{ display: "flex", alignItems: "center", gap: 14 }}>
            <div
              style={{
                width: 12,
                height: 12,
                borderRadius: "50%",
                backgroundColor: accent,
                boxShadow: `0 0 14px ${accent}`,
              }}
            />
            <span
              style={{
                fontFamily: FONTS.mono,
                fontSize: 22,
                fontWeight: 700,
                letterSpacing: "-0.02em",
                color: COLORS.text,
              }}
            >
              claudectl
            </span>
          </div>
          <div
            style={{
              fontFamily: FONTS.mono,
              fontSize: 18,
              color: COLORS.textMuted,
              padding: "8px 18px",
              borderRadius: 999,
              backgroundColor: "rgba(23, 17, 14, 0.9)",
              border: `1px solid ${COLORS.borderBright}`,
            }}
          >
            {stepLabel}
          </div>
        </div>
      ) : null}

      <div
        style={{
          position: "relative",
          width: "100%",
          height: "100%",
          zIndex: 5,
        }}
      >
        {children}
      </div>
    </AbsoluteFill>
  );
};

export const TerminalWindow: React.FC<{
  title: string;
  style?: React.CSSProperties;
  children: React.ReactNode;
}> = ({ title, style, children }) => (
  <div
    style={{
      backgroundColor: COLORS.bgElevated,
      border: `1px solid ${COLORS.borderBright}`,
      borderRadius: 18,
      boxShadow: "0 28px 70px rgba(0, 0, 0, 0.55)",
      overflow: "hidden",
      ...style,
    }}
  >
    <div
      style={{
        height: 44,
        backgroundColor: "#231915",
        borderBottom: `1px solid ${COLORS.border}`,
        display: "flex",
        alignItems: "center",
        padding: "0 18px",
        gap: 9,
      }}
    >
      <div
        style={{
          width: 12,
          height: 12,
          borderRadius: "50%",
          backgroundColor: "#FF5F56",
        }}
      />
      <div
        style={{
          width: 12,
          height: 12,
          borderRadius: "50%",
          backgroundColor: "#FFBD2E",
        }}
      />
      <div
        style={{
          width: 12,
          height: 12,
          borderRadius: "50%",
          backgroundColor: "#27C93F",
        }}
      />
      <div
        style={{
          marginLeft: 14,
          fontFamily: FONTS.mono,
          fontSize: 16,
          color: COLORS.textMuted,
        }}
      >
        {title}
      </div>
    </div>
    <div style={{ padding: "24px 28px", fontFamily: FONTS.mono }}>
      {children}
    </div>
  </div>
);

export const Badge: React.FC<{
  label: string;
  color: string;
  bg: string;
  style?: React.CSSProperties;
}> = ({ label, color, bg, style }) => (
  <span
    style={{
      display: "inline-flex",
      alignItems: "center",
      padding: "8px 18px",
      borderRadius: 999,
      fontSize: 20,
      fontWeight: 600,
      fontFamily: FONTS.mono,
      color,
      backgroundColor: bg,
      border: `1px solid ${color}44`,
      ...style,
    }}
  >
    {label}
  </span>
);
