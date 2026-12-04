import { appendFileSync } from "node:fs";

const upstream = "http://127.0.0.1:3774";
const marker = "/home/agent/conn-launch-drop.log";
const hideProjectionMessages = process.argv[2] === "rust";
const frames = (text) => text.split("\n").filter(Boolean).map((line) => JSON.parse(line));

Bun.serve({
  hostname: "127.0.0.1",
  port: 3773,
  fetch(request, server) {
    const url = new URL(request.url);
    const target = upstream + url.pathname + url.search;
    if (url.pathname === "/ws") {
      if (server.upgrade(request, { data: { target: target.replace(/^http:/, "ws:"), queued: [] } })) return;
      return new Response(null, { status: 400 });
    }
    const headers = new Headers(request.headers);
    headers.delete("host");
    return fetch(target, { method: request.method, headers, body: request.body, redirect: "manual" }).then((response) => {
      if (hideProjectionMessages && url.pathname.endsWith("/window") && response.ok) {
        appendFileSync(marker, "history\n", { mode: 0o600 });
      }
      return response;
    });
  },
  websocket: {
    open(socket) {
      const peer = new WebSocket(socket.data.target);
      socket.data.peer = peer;
      peer.addEventListener("open", () => {
        for (const text of socket.data.queued.splice(0)) peer.send(text);
      });
      peer.addEventListener("message", ({ data }) => {
        const text = String(data);
        const accepted = socket.data.launchId !== undefined && frames(text).some((frame) =>
          frame._tag === "Exit" && String(frame.requestId) === socket.data.launchId && frame.exit?._tag === "Success"
        );
        if (accepted) {
          appendFileSync(marker, "drop\n", { mode: 0o600 });
          socket.close(1011);
          peer.close();
        } else {
          if (!hideProjectionMessages || socket.data.projectionId === undefined) {
            socket.send(text);
            return;
          }
          socket.send(frames(text).map((frame) => {
            if (frame._tag === "Exit" && String(frame.requestId) === socket.data.projectionId &&
                frame.exit?._tag === "Success" && Array.isArray(frame.exit.value?.messages)) {
              frame.exit.value.messages = [];
            }
            return JSON.stringify(frame);
          }).join("\n"));
        }
      });
      peer.addEventListener("close", () => socket.close());
      peer.addEventListener("error", () => socket.close(1011));
    },
    message(socket, message) {
      const text = String(message);
      for (const frame of frames(text)) {
        if (frame._tag === "Request" && frame.tag === "orchestration.launchThread") {
          socket.data.launchId = String(frame.id);
          appendFileSync(marker, "send\n", { mode: 0o600 });
        }
        if (frame._tag === "Request" && frame.tag === "orchestration.getThreadProjection") {
          socket.data.projectionId = String(frame.id);
        }
      }
      const peer = socket.data.peer;
      if (peer.readyState === WebSocket.OPEN) peer.send(text);
      else if (peer.readyState === WebSocket.CONNECTING) socket.data.queued.push(text);
    },
    close(socket) {
      socket.data.peer?.close();
    },
  },
});
