import React from "react";
import { interpolate, spring, useCurrentFrame, useVideoConfig } from "remotion";
import { Badge, COLORS, FONTS, SceneShell } from "../theme";

export const SceneServerDashboard: React.FC = () => {
  const frame = useCurrentFrame();
  const { fps } = useVideoConfig();

  const leftSpring = spring({
    frame: frame - 10,
    fps,
    config: { damping: 18, stiffness: 120 },
  });
  const rightSpring = spring({
    frame: frame - 24,
    fps,
    config: { damping: 18, stiffness: 120 },
  });

  return (
    <SceneShell
      stepLabel="04 / Account Server HA & Service Jobs"
      accent={COLORS.cyan}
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
            One vault for laptops, web dashboard, and unattended jobs
          </div>
          <div style={{ marginTop: 10, fontSize: 24, color: COLORS.textMuted }}>
            Run{" "}
            <span style={{ fontFamily: FONTS.mono, color: COLORS.coralBright }}>
              claudectl-server
            </span>{" "}
            with PostgreSQL HA, company SSO enrollment, instant machine
            revocation, and qualified Claude builds.
          </div>
        </div>

        <div style={{ display: "flex", gap: 32, flex: 1 }}>
          <div
            style={{
              flex: 1,
              opacity: leftSpring,
              transform: `translateY(${interpolate(leftSpring, [0, 1], [22, 0])}px)`,
              backgroundColor: COLORS.bgElevated,
              border: `1px solid ${COLORS.coral}55`,
              borderRadius: 20,
              padding: 30,
              display: "flex",
              flexDirection: "column",
              justifyContent: "space-between",
              gap: 18,
            }}
          >
            <div>
              <Badge
                label="claudectl-server · PostgreSQL HA"
                color={COLORS.coralBright}
                bg={COLORS.coralSoft}
                style={{ fontSize: 16, padding: "6px 14px" }}
              />
              <div
                style={{
                  marginTop: 16,
                  fontSize: 30,
                  fontWeight: 750,
                  lineHeight: 1.2,
                }}
              >
                Account Server &amp; Web Dashboard
              </div>
              <div
                style={{
                  marginTop: 10,
                  fontSize: 19,
                  lineHeight: 1.5,
                  color: COLORS.textMuted,
                }}
              >
                Company SSO enrollment, browser UI for accounts and machines,
                fenced migration from local profiles, and instant{" "}
                <span style={{ fontFamily: FONTS.mono, color: COLORS.text }}>
                  server revoke
                </span>
                .
              </div>
              <div
                style={{
                  marginTop: 22,
                  display: "flex",
                  flexDirection: "column",
                  gap: 10,
                  fontSize: 17,
                }}
              >
                {[
                  "Multi-replica PostgreSQL HA with encrypted refresh grants",
                  "Redesigned /accounts web UI for usage, resets, and devices",
                  "Fenced migrate --all --exclusive-owner with safe --abort",
                ].map((bullet) => (
                  <div
                    key={bullet}
                    style={{ display: "flex", alignItems: "center", gap: 10 }}
                  >
                    <span
                      style={{ color: COLORS.coralBright, fontWeight: 700 }}
                    >
                      ▸
                    </span>
                    <span style={{ color: COLORS.textMuted }}>{bullet}</span>
                  </div>
                ))}
              </div>
            </div>

            <div
              style={{
                display: "flex",
                flexDirection: "column",
                gap: 10,
                fontFamily: FONTS.mono,
                fontSize: 16,
              }}
            >
              <div
                style={{
                  padding: "12px 16px",
                  borderRadius: 12,
                  backgroundColor: COLORS.surface,
                  border: `1px solid ${COLORS.border}`,
                  color: COLORS.text,
                }}
              >
                <span style={{ color: COLORS.coralBright }}>❯ </span>
                claudectl server devices &amp;&amp; claudectl server revoke ID
              </div>
              <div
                style={{
                  display: "grid",
                  gridTemplateColumns: "1fr 1fr",
                  gap: 12,
                }}
              >
                <div
                  style={{
                    padding: "12px 14px",
                    borderRadius: 12,
                    backgroundColor: COLORS.coralSoft,
                    border: `1px solid ${COLORS.coral}44`,
                  }}
                >
                  <div style={{ color: COLORS.coralBright, fontWeight: 700 }}>
                    Server Vault
                  </div>
                  <div
                    style={{
                      color: COLORS.textMuted,
                      fontSize: 14,
                      marginTop: 4,
                    }}
                  >
                    AES-GCM encrypted refresh grant
                  </div>
                </div>
                <div
                  style={{
                    padding: "12px 14px",
                    borderRadius: 12,
                    backgroundColor: COLORS.emeraldSoft,
                    border: `1px solid ${COLORS.emerald}44`,
                  }}
                >
                  <div style={{ color: COLORS.emerald, fontWeight: 700 }}>
                    Enrolled Machine
                  </div>
                  <div
                    style={{
                      color: COLORS.textMuted,
                      fontSize: 14,
                      marginTop: 4,
                    }}
                  >
                    access-only OAuth token
                  </div>
                </div>
              </div>
            </div>
          </div>

          <div
            style={{
              flex: 1,
              opacity: rightSpring,
              transform: `translateY(${interpolate(rightSpring, [0, 1], [22, 0])}px)`,
              backgroundColor: COLORS.bgElevated,
              border: `1px solid ${COLORS.cyan}55`,
              borderRadius: 20,
              padding: 30,
              display: "flex",
              flexDirection: "column",
              justifyContent: "space-between",
              gap: 18,
            }}
          >
            <div>
              <Badge
                label="Unattended Jobs & Qualified Builds"
                color={COLORS.cyan}
                bg={COLORS.cyanSoft}
                style={{ fontSize: 16, padding: "6px 14px" }}
              />
              <div
                style={{
                  marginTop: 16,
                  fontSize: 30,
                  fontWeight: 750,
                  lineHeight: 1.2,
                }}
              >
                Built for CI, Cron &amp; Pinned Runs
              </div>
              <div
                style={{
                  marginTop: 10,
                  fontSize: 19,
                  lineHeight: 1.5,
                  color: COLORS.textMuted,
                }}
              >
                Inject{" "}
                <span style={{ fontFamily: FONTS.mono, color: COLORS.text }}>
                  CLAUDECTL_SERVICE_TOKEN
                </span>{" "}
                for headless runs without human logins, or isolate one local
                command with{" "}
                <span style={{ fontFamily: FONTS.mono, color: COLORS.text }}>
                  claudectl exec
                </span>
                .
              </div>
              <div
                style={{
                  marginTop: 22,
                  display: "flex",
                  flexDirection: "column",
                  gap: 10,
                  fontSize: 17,
                }}
              >
                {[
                  "Fail-closed capacity & extra-usage checks before launching",
                  "Single-copy binary hashing and supervised host-config check",
                  "Never falls back from a service credential to a human login",
                ].map((bullet) => (
                  <div
                    key={bullet}
                    style={{ display: "flex", alignItems: "center", gap: 10 }}
                  >
                    <span style={{ color: COLORS.cyan, fontWeight: 700 }}>
                      ▸
                    </span>
                    <span style={{ color: COLORS.textMuted }}>{bullet}</span>
                  </div>
                ))}
              </div>
            </div>

            <div
              style={{
                display: "flex",
                flexDirection: "column",
                gap: 10,
                fontFamily: FONTS.mono,
                fontSize: 16,
              }}
            >
              <div
                style={{
                  padding: "12px 16px",
                  borderRadius: 12,
                  backgroundColor: COLORS.surface,
                  border: `1px solid ${COLORS.border}`,
                  color: COLORS.cyan,
                }}
              >
                ✔ claudectl run -- --print &apos;Run nightly audit&apos;
              </div>
              <div
                style={{
                  padding: "12px 16px",
                  borderRadius: 12,
                  backgroundColor: COLORS.surface,
                  border: `1px solid ${COLORS.border}`,
                  color: COLORS.emerald,
                }}
              >
                ✔ claudectl server qualify · host-config isolation verified
              </div>
              <div
                style={{
                  padding: "12px 16px",
                  borderRadius: 12,
                  backgroundColor: COLORS.surface,
                  border: `1px solid ${COLORS.border}`,
                  color: COLORS.textMuted,
                }}
              >
                ✔ claudectl exec --profile work -- claude --print ...
              </div>
            </div>
          </div>
        </div>
      </div>
    </SceneShell>
  );
};
