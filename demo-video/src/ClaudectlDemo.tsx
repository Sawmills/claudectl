import React from "react";
import { linearTiming, TransitionSeries } from "@remotion/transitions";
import { fade } from "@remotion/transitions/fade";
import { SceneIntro } from "./scenes/SceneIntro";
import { SceneUsageStatus } from "./scenes/SceneUsageStatus";
import { SceneShimFailover } from "./scenes/SceneShimFailover";
import { SceneResetsGuards } from "./scenes/SceneResetsGuards";
import { SceneServerDashboard } from "./scenes/SceneServerDashboard";
import { SceneOutro } from "./scenes/SceneOutro";

export const DEMO_FPS = 30;
const TRANSITION_FRAMES = 12;

const SCENE_DURATIONS = {
  intro: 115,
  status: 145,
  shim: 155,
  resets: 140,
  server: 145,
  outro: 110,
} as const;

export const DEMO_DURATION_FRAMES =
  SCENE_DURATIONS.intro +
  SCENE_DURATIONS.status +
  SCENE_DURATIONS.shim +
  SCENE_DURATIONS.resets +
  SCENE_DURATIONS.server +
  SCENE_DURATIONS.outro -
  5 * TRANSITION_FRAMES;

export const ClaudectlDemo: React.FC = () => {
  const timing = linearTiming({ durationInFrames: TRANSITION_FRAMES });

  return (
    <TransitionSeries>
      <TransitionSeries.Sequence durationInFrames={SCENE_DURATIONS.intro}>
        <SceneIntro />
      </TransitionSeries.Sequence>
      <TransitionSeries.Transition presentation={fade()} timing={timing} />

      <TransitionSeries.Sequence durationInFrames={SCENE_DURATIONS.status}>
        <SceneUsageStatus />
      </TransitionSeries.Sequence>
      <TransitionSeries.Transition presentation={fade()} timing={timing} />

      <TransitionSeries.Sequence durationInFrames={SCENE_DURATIONS.shim}>
        <SceneShimFailover />
      </TransitionSeries.Sequence>
      <TransitionSeries.Transition presentation={fade()} timing={timing} />

      <TransitionSeries.Sequence durationInFrames={SCENE_DURATIONS.resets}>
        <SceneResetsGuards />
      </TransitionSeries.Sequence>
      <TransitionSeries.Transition presentation={fade()} timing={timing} />

      <TransitionSeries.Sequence durationInFrames={SCENE_DURATIONS.server}>
        <SceneServerDashboard />
      </TransitionSeries.Sequence>
      <TransitionSeries.Transition presentation={fade()} timing={timing} />

      <TransitionSeries.Sequence durationInFrames={SCENE_DURATIONS.outro}>
        <SceneOutro />
      </TransitionSeries.Sequence>
    </TransitionSeries>
  );
};
