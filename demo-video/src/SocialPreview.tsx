import React from "react";
import { AbsoluteFill } from "remotion";
import { Badge, COLORS, FONTS } from "./theme";

export const SocialPreview: React.FC = () => {
  return (
    <AbsoluteFill
      style={{
        backgroundColor: COLORS.bg,
        fontFamily: FONTS.sans,
        color: COLORS.text,
        padding: "54px 64px",
        display: "flex",
        flexDirection: "row",
        alignItems: "center",
        justifyContent: "space-between",
        gap: 44,
        overflow: "hidden",
      }}
    >
      <div
        style={{
          position: "absolute",
          inset: 0,
          backgroundImage:
            "radial-gradient(rgba(215, 185, 165, 0.14) 1px, transparent 1px)",
          backgroundSize: "26px 26px",
          opacity: 0.55,
        }}
      />
      <div
        style={{
          position: "absolute",
          top: -180,
          left: -120,
          width: 560,
          height: 560,
          borderRadius: "50%",
          background: `radial-gradient(circle, ${COLORS.coral}30 0%, transparent 70%)`,
          filter: "blur(24px)",
        }}
      />
      <div
        style={{
          position: "absolute",
          bottom: -200,
          right: -120,
          width: 560,
          height: 560,
          borderRadius: "50%",
          background: `radial-gradient(circle, ${COLORS.amber}24 0%, transparent 70%)`,
          filter: "blur(26px)",
        }}
      />

      <div
        style={{
          position: "relative",
          zIndex: 2,
          flex: 1.08,
          display: "flex",
          flexDirection: "column",
          gap: 18,
        }}
      >
        <div style={{ display: "flex", alignItems: "center", gap: 12 }}>
          <Badge
            label="Sawmills / Open Source"
            color={COLORS.coralBright}
            bg={COLORS.coralSoft}
            style={{ fontSize: 15, padding: "6px 14px" }}
          />
          <Badge
            label="Rust 2024 · Apache-2.0"
            color={COLORS.amber}
            bg={COLORS.amberSoft}
            style={{ fontSize: 15, padding: "6px 14px" }}
          />
        </div>

        <div
          style={{
            fontSize: 78,
            fontWeight: 800,
            letterSpacing: "-0.045em",
            lineHeight: 1.0,
            background: `linear-gradient(120deg, ${COLORS.text} 15%, ${COLORS.coralBright} 62%, ${COLORS.amber} 100%)`,
            WebkitBackgroundClip: "text",
            WebkitTextFillColor: "transparent",
          }}
        >
          claudectl
        </div>

        <div
          style={{
            fontSize: 25,
            lineHeight: 1.38,
            color: COLORS.textMuted,
            maxWidth: 560,
          }}
        >
          Multi-account manager, weekly capacity selector, and resilient session
          launcher for Anthropic Claude Code.
        </div>

        <div
          style={{
            display: "flex",
            flexWrap: "wrap",
            gap: 10,
            marginTop: 6,
          }}
        >
          {[
            "Weekly Reset Priority",
            "Plain claude Shim",
            "Bounded Failover & Holds",
            "PostgreSQL HA & Resets",
          ].map((item) => (
            <span
              key={item}
              style={{
                fontFamily: FONTS.mono,
                fontSize: 14,
                color: COLORS.text,
                padding: "6px 12px",
                borderRadius: 10,
                backgroundColor: COLORS.surface,
                border: `1px solid ${COLORS.borderBright}`,
              }}
            >
              {item}
            </span>
          ))}
        </div>
      </div>

      <div
        style={{
          position: "relative",
          zIndex: 2,
          flex: 0.96,
          backgroundColor: COLORS.bgElevated,
          border: `1px solid ${COLORS.borderBright}`,
          borderRadius: 18,
          boxShadow: "0 24px 60px rgba(0,0,0,0.6)",
          overflow: "hidden",
        }}
      >
        <div
          style={{
            height: 38,
            backgroundColor: "#231915",
            borderBottom: `1px solid ${COLORS.border}`,
            display: "flex",
            alignItems: "center",
            padding: "0 14px",
            gap: 8,
          }}
        >
          <span
            style={{
              width: 10,
              height: 10,
              borderRadius: "50%",
              backgroundColor: "#FF5F56",
            }}
          />
          <span
            style={{
              width: 10,
              height: 10,
              borderRadius: "50%",
              backgroundColor: "#FFBD2E",
            }}
          />
          <span
            style={{
              width: 10,
              height: 10,
              borderRadius: "50%",
              backgroundColor: "#27C93F",
            }}
          />
          <span
            style={{
              marginLeft: 10,
              fontFamily: FONTS.mono,
              fontSize: 13,
              color: COLORS.textMuted,
            }}
          >
            claudectl status
          </span>
        </div>

        <div
          style={{
            padding: "20px 22px",
            fontFamily: FONTS.mono,
            display: "flex",
            flexDirection: "column",
            gap: 14,
          }}
        >
          <div style={{ fontSize: 16 }}>
            <span style={{ color: COLORS.coralBright }}>❯ </span>
            <span style={{ color: COLORS.text }}>claudectl status</span>
          </div>

          {[
            {
              alias: "work",
              plan: "Max",
              wk: 34,
              fiveH: 18,
              reset: "2d 06h",
              color: COLORS.emerald,
            },
            {
              alias: "personal",
              plan: "Pro",
              wk: 14,
              fiveH: 6,
              reset: "4d 18h",
              color: COLORS.coralBright,
            },
            {
              alias: "ci-pool",
              plan: "Max",
              wk: 79,
              fiveH: 84,
              reset: "1d 12h",
              color: COLORS.amber,
            },
          ].map((row) => (
            <div
              key={row.alias}
              style={{
                display: "flex",
                flexDirection: "column",
                gap: 6,
                padding: "10px 12px",
                borderRadius: 10,
                backgroundColor: COLORS.surface,
                border: `1px solid ${COLORS.border}`,
              }}
            >
              <div
                style={{
                  display: "flex",
                  justifyContent: "space-between",
                  fontSize: 14,
                }}
              >
                <span>
                  <strong style={{ color: COLORS.text }}>{row.alias}</strong>{" "}
                  <span style={{ color: COLORS.textDim }}>{row.plan}</span>
                </span>
                <span style={{ color: row.color }}>
                  5h {row.fiveH}% · 7d {row.wk}%
                </span>
              </div>
              <div
                style={{
                  height: 8,
                  borderRadius: 99,
                  backgroundColor: "#32241D",
                  overflow: "hidden",
                }}
              >
                <div
                  style={{
                    width: `${row.wk}%`,
                    height: "100%",
                    borderRadius: 99,
                    backgroundColor: row.color,
                  }}
                />
              </div>
              <div
                style={{
                  display: "flex",
                  justifyContent: "space-between",
                  fontSize: 12,
                  color: COLORS.textDim,
                }}
              >
                <span>resets in {row.reset}</span>
                <span>extra usage: off</span>
              </div>
            </div>
          ))}

          <div
            style={{
              fontSize: 13,
              color: COLORS.coralBright,
              padding: "8px 12px",
              borderRadius: 8,
              backgroundColor: COLORS.coralSoft,
              border: `1px solid ${COLORS.coral}44`,
            }}
          >
            ✔ brew install Sawmills/tap/claudectl
          </div>
        </div>
      </div>
    </AbsoluteFill>
  );
};
