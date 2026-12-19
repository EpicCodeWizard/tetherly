import { StrictMode, Suspense, lazy } from "react";
import { createRoot } from "react-dom/client";
import { getCurrentWindow } from "@tauri-apps/api/window";

import "./ui/base.css";

// one page, one view per window label (src-tauri/src/uiwin.rs); views load on demand
const VIEWS = {
  main: lazy(() => import("./windows/Main")),
  phone: lazy(() => import("./windows/Phone")),
  photos: lazy(() => import("./windows/Photos")),
  "camera-settings": lazy(() => import("./windows/CameraSettings")),
  "mic-settings": lazy(() => import("./windows/MicSettings")),
} as const;

const label = getCurrentWindow().label as keyof typeof VIEWS;
const View = VIEWS[label] ?? VIEWS.main;
document.documentElement.dataset.window = label;

const root = document.getElementById("root");
if (!root) throw new Error("index.html has no #root");

createRoot(root).render(
  <StrictMode>
    <Suspense fallback={null}>
      <View />
    </Suspense>
  </StrictMode>,
);
