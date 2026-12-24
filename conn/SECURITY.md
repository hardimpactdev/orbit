# Conn security

Report suspected vulnerabilities privately to the [Conn maintainer](mailto:nick.retel@gmail.com). Include the affected Conn revision and the client or server involved. Remove credentials, tokens and private thread content from reports.

Conn Server runs under the host user's account. Orbit (the Hub) authorizes every incoming call. Session grants and runtime modes control which actions a client or agent may perform. Treat pages loaded by desktop panels, repository files, and provider output as untrusted input. See the [server scope](apps/server/docs/scope.md) and [Orbit sidecar API](apps/server/docs/orbit-sidecar.md) for the current access model.
