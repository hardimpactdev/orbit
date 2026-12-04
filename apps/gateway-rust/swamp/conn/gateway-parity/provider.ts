const admin = "fixture-admin-token";
const credential = "fixture-link-credential";
const labels: string[] = [];
const counts = { issue: 0, redeem: 0, session: 0, link: 0, inventory: 0 };
const json = (body: unknown, status = 200) => Response.json(body, { status });
const server = Deno.serve({
    hostname: "127.0.0.1",
    port: 0,
    onListen: ({ port }) => console.log(port),
}, async (request) => {
    const url = new URL(request.url);
    if (url.pathname === "/oauth/token") {
        const form = await request.formData();
        if (request.headers.has("authorization") || form.get("subject_token") !== credential) return json({}, 400);
        counts.redeem++;
        return json({ access_token: "fixture-held-session", token_type: "Bearer", expires_in: 3600, scope: "orchestration:read" });
    }
    if (request.headers.get("authorization") !== "Bearer " + admin) return json({}, 401);
    if (url.pathname === "/counts") return json(counts);
    if (url.pathname === "/ws" && url.searchParams.get("orchestrationProtocol") === "2") {
        const { response, socket } = Deno.upgradeWebSocket(request);
        socket.onopen = () => socket.send(JSON.stringify({ _tag: "Ping" }));
        socket.onmessage = ({ data }) => {
            const frame = JSON.parse(data);
            if (frame._tag === "Pong") return;
            if (frame._tag !== "Request" || frame.id !== "1" || frame.tag !== "subscribeAuthAccess") {
                socket.close();
                return;
            }
            counts.inventory++;
            socket.send(JSON.stringify({
                _tag: "Chunk",
                requestId: "1",
                values: [{ type: "snapshot", version: 1, payload: { clientSessions: [
                    { sessionId: "admin", current: true, client: { label: "Orbit Gateway" } },
                    { sessionId: "old", client: { label: "Orbit Gateway" } },
                    { sessionId: "device", subject: "one-time-token", client: { label: labels[0] } },
                ] } }],
            }));
        };
        return response;
    }
    if (request.method !== "POST") return json({}, 405);
    const body = await request.json();
    // Both proof drivers issue the device pairing before acquiring the held session.
    if (url.pathname === "/api/auth/pairing-token" && body.sessionTtl === "until-revoked" &&
        body.scopes.includes("orchestration:read") &&
        body.orbitHeld === (counts.issue === 0 ? undefined : true)) {
        labels.push(body.label);
        const id = "fixture-link-" + ++counts.issue;
        return json({ id, credential, label: body.label, expiresAt: new Date(Date.now() + 300_000).toISOString() });
    }
    if (url.pathname === "/api/auth/clients/revoke" && ["device", "old"].includes(body.sessionId)) {
        counts.session++;
        return json({ revoked: true });
    }
    if (url.pathname === "/api/auth/pairing-links/revoke" && body.id === "fixture-link-1") {
        counts.link++;
        return json({ revoked: true });
    }
    return json({}, 400);
});
await server.finished;
