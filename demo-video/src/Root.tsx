import React from "react";
import { Composition, Still } from "remotion";
import { ClaudectlDemo, DEMO_DURATION_FRAMES, DEMO_FPS } from "./ClaudectlDemo";
import { SocialPreview } from "./SocialPreview";

export const RemotionRoot: React.FC = () => {
  return (
    <>
      <Composition
        id="ClaudectlDemo"
        component={ClaudectlDemo}
        durationInFrames={DEMO_DURATION_FRAMES}
        fps={DEMO_FPS}
        width={1920}
        height={1080}
      />
      <Still
        id="SocialPreview"
        component={SocialPreview}
        width={1280}
        height={640}
      />
    </>
  );
};
