import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import "./index.css";
import { App } from "./App";

const root = document.getElementById("root");
if (root) {
  // Dev-only preview fixture (`?fixture=preview`); production builds drop it via import.meta.env.DEV.
  if (
    import.meta.env.DEV &&
    new URLSearchParams(window.location.search).get("fixture") === "preview"
  ) {
    void import("./dev/PreviewFixture").then(({ PreviewFixture }) => {
      createRoot(root).render(
        <StrictMode>
          <PreviewFixture />
        </StrictMode>,
      );
    });
  } else {
    createRoot(root).render(
      <StrictMode>
        <App />
      </StrictMode>,
    );
  }
}
