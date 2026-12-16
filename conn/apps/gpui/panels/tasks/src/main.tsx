import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { App } from "./App";
import "./index.css";

const rootEl = document.getElementById("root");
if (rootEl) {
  // Dev-only fixture with every status indicator (`?fixture=status`); production builds drop it.
  if (import.meta.env.DEV && new URLSearchParams(window.location.search).get("fixture") === "status") {
    void import("./dev/StatusFixture").then(({ StatusFixture }) => {
      createRoot(rootEl).render(
        <StrictMode>
          <StatusFixture />
        </StrictMode>,
      );
    });
  } else {
    createRoot(rootEl).render(
      <StrictMode>
        <App />
      </StrictMode>,
    );
  }
}
