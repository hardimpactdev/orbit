import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { bootstrapConnPanel } from "./bridge";
import { HudPanel } from "./components/HudPanel";
import { registerHudServiceWorker } from "./lib/swRegister";
import { useHudStore } from "./store/hudStore";
import "./index.css";

bootstrapConnPanel();
// Paint cached lists before the network answers.
void useHudStore.getState().hydrateFromCache();
registerHudServiceWorker((update) => useHudStore.getState().setSwState(update));

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <HudPanel />
  </StrictMode>,
);
