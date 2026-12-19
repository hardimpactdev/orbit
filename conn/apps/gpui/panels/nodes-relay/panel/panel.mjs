import { NodesSession, isId } from "./session.mjs";

const el = (id) => document.getElementById(id);
let bridge = null;
let owner;
const relay = new NodesSession({ changed: render });

function render() {
  const status = relay.status();
  el("browser").disabled = !!relay.session;
  el("attach").disabled = !bridge || !!relay.session || !isId(el("browser").value.trim());
  el("detach").disabled = !relay.session;
  el("status").textContent = !bridge
    ? "Desktop bridge unavailable. Open Nodes Relay in Conn."
    : (status.receipt?.code ??
      status.reason ??
      {
        connecting: "Connecting to the Nodes relay…",
        offered: "Waiting for the instance browser to confirm.",
        ready: status.receipt
          ? `Ready · last read returned ${status.receipt.count} rows`
          : "Ready for a Nodes read.",
      }[status.state]);
  el("receipt").textContent = status.receipt?.digest
    ? "Read receipt: " + status.receipt.digest
    : "";
  el("desktop").textContent = status.desktop ? "Desktop ID: " + status.desktop : "";
}

function setBridge(config) {
  // The bridge is always Conn's ephemeral loopback origin. Conn serves the bundled panel from it,
  // or hands it only to the one registered origin it mounted this panel at.
  const url = typeof config?.url === "string" ? config.url : "";
  const next =
    /^http:\/\/127\.0\.0\.1:[0-9]{1,5}$/.test(url) &&
    typeof config.token === "string" &&
    /^[a-f0-9]{64}$/.test(config.token)
      ? { url, token: config.token }
      : null;
  if (relay.session && bridge?.token !== next?.token)
    relay.detach("Desktop bridge changed. Start a new pairing.");
  bridge = next;
  render();
}

function setContext(context) {
  const next = [context?.ownerKey, context?.threadId, context?.projectId].join("/");
  if (owner !== undefined && owner !== next) relay.detach("Thread changed. Start a new pairing.");
  owner = next;
}

function setTheme(theme) {
  document.documentElement.style.colorScheme = theme.appearance === "dark" ? "dark" : "light";
  for (const [k, v] of Object.entries(theme.vars ?? {})) {
    const name = k.replace(/^--/, "");
    if (["background", "foreground", "border"].includes(name))
      document.documentElement.style.setProperty("--" + name, v);
  }
}

function handleToolCall(name, args = {}) {
  const keys = Object.keys(args).join(",");
  if (name === "nodes_attach" && keys === "browser") return relay.attach(args.browser, bridge);
  if (name === "nodes_status" && keys === "") return { bridgeReady: !!bridge, ...relay.status() };
  if (name === "nodes_detach" && keys === "") return relay.detach();
  throw new Error("Unknown Nodes Relay command or input");
}

window.__connPanel = { setBridge, setContext, setTheme, handleToolCall };
const params = new URLSearchParams(location.search);
// Conn puts credentials in the URL only for a loopback page; a remote page gets them in memory.
if (params.has("token") && location.protocol === "http:") {
  setBridge({ url: params.get("bridge"), token: params.get("token") });
  history.replaceState(null, "", location.pathname);
}
for (const item of window.__connPanelPending ?? []) {
  if (item.type === "bridge") setBridge(item.payload);
  if (item.type === "theme") setTheme(item.payload);
  if (item.type === "context") setContext(item.payload);
}
window.__connPanelPending = [];
el("browser").oninput = render;
el("attach").onclick = () => {
  try {
    relay.attach(el("browser").value.trim(), bridge);
  } catch (error) {
    el("status").textContent = error.message;
  }
};
el("detach").onclick = () => relay.detach();
window.addEventListener("pagehide", () => relay.detach("Panel closed"));
render();
