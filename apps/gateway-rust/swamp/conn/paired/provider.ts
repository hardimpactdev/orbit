const admin = "fixture-admin-token";
const link = "fixture-link-credential";
const seen: Record<string, number> = {};
const json = (body: unknown, status = 200) => Response.json(body, { status });
const server = Deno.serve({
    hostname: "127.0.0.1",
    port: 0,
    onListen: ({ port }) => console.log(port),
}, async (request) => {
    const url = new URL(request.url);
    const path = url.pathname;
    seen[path] = (seen[path] ?? 0) + 1;
    if (path === "/oauth/token") {
        const form = await request.formData();
        if (request.headers.has("authorization") ||
            form.get("subject_token") !== link ||
            form.get("grant_type") !== "urn:ietf:params:oauth:grant-type:token-exchange" ||
            form.get("subject_token_type") !== "urn:t3:params:oauth:token-type:environment-bootstrap" ||
            form.get("requested_token_type") !== "urn:ietf:params:oauth:token-type:access_token") {
            return json({}, 400);
        }
        return json({
            access_token: "fixture-held-session",
            token_type: seen[path] === 1 ? "Bearer" : "DPoP",
            expires_in: 3600,
            scope: "orchestration:read",
        });
    }
    if (request.headers.get("authorization") !== "Bearer " + admin) return json({}, 401);
    if (path === "/ws" && url.searchParams.get("orchestrationProtocol") === "2") {
        const { response, socket } = Deno.upgradeWebSocket(request);
        socket.onopen = () => socket.send(JSON.stringify({ _tag: "Ping" }));
        socket.onmessage = ({ data }) => {
            const frame = JSON.parse(data);
            if (frame._tag === "Pong") return;
            if (frame._tag !== "Request" || frame.id !== "1" || frame.tag !== "subscribeAuthAccess") {
                socket.close();
                return;
            }
            socket.send(JSON.stringify({
                _tag: "Chunk",
                requestId: "1",
                values: [{
                    type: "snapshot",
                    version: 1,
                    payload: {
                        clientSessions: [
                            { sessionId: "admin", current: true, subject: "mcp-client", client: { label: "Gateway" } },
                            { sessionId: "old", current: false, subject: "mcp-client", client: { label: "Gateway" } },
                            { sessionId: "device", current: false, subject: "one-time-token", client: { label: "Phone" } },
                            { sessionId: "held", current: false, subject: "orbit-held-session", client: { label: "Held" } },
                        ],
                    },
                }],
            }));
        };
        return response;
    }
    if (path === "/counts") return json(seen);
    if (request.method !== "POST") return json({}, 405);
    const body = await request.json();
    if (path === "/api/auth/pairing-token") {
        if (body.label === "Redirect") return Response.redirect(url.origin + "/unexpected", 307);
        if (body.label === "Ambiguous") return request.signal.aborted
            ? json({}, 500)
            : new Response(new ReadableStream({ start(controller) { controller.error(new Error()); } }));
        if (body.sessionTtl !== "until-revoked" || body.scopes.join() !== "orchestration:read" ||
            body.orbitHeld !== (body.label === "Held" ? true : undefined)) {
            return json({}, 400);
        }
        return json({
            id: "fixture-pairing",
            credential: link,
            label: body.label === "Malformed" ? "Wrong label" : body.label,
            expiresAt: "2030-01-01T00:00:00Z",
        });
    }
    if (path === "/api/auth/clients/revoke" && ["device", "old", "held"].includes(body.sessionId)) {
        return json({ revoked: body.sessionId !== "old" });
    }
    if (path === "/api/auth/pairing-links/revoke" && body.id === "fixture-pairing") {
        return json({ revoked: true });
    }
    return json({}, 400);
});
await server.finished;
