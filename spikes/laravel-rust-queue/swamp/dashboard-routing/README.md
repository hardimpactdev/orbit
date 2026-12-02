# Live firewall updates through the ordinary Gateway

On Beast 4225, an authorized WebSocket subscriber received the same 20 frames for public HTTP allow and remove from stock PHP, the combined Firewall/Activity candidate with PHP ownership, and that candidate with Rust ownership. Public polling independently reported queued sequence 1 and terminal sequence 7 for both Operations. Each admission and both keyed replays returned the same Operation ID. A nonexistent Operation subscription returned HTTP 403.

| Owner | Native Swamp run | Subscriber |
| --- | --- | --- |
| Stock PHP at `78bce7ff12` | `d0e40ae8-1195-4ec0-9519-5e26dda73ef5` | 20 frames |
| Candidate PHP at `46688d5f36` | `7a062233-b645-4c58-8949-91eebc3f5a0e` | 20 frames |
| Candidate Rust at `46688d5f36` | `446a3568-764b-4120-8a0a-d0baf53d8fb3` | 20 frames |

On each write, the fleet channel carried creation, the transition to running and the transition to succeeded. The Operation channel carried running sequences 2 through 6 and terminal sequence 7. The fleet then received the created rule with its Node and status, or the deleted rule's ID, port, protocol and source. Both source and candidate produced one executor order and one applied receipt per write. Traffic on port 8443 changed from timeout to HTTP 200 after allow and back to timeout after remove.

During Rust worker outages, the authenticated PHP engine subscriber left the original starts and the allow receipt available for redelivery. A public poll before receipt recovery still showed `ensure-0` at sequence 5. The same Operation completed after restart. Each fixture ended with zero processes, its data removed, and unchanged host firewall digests. The evidence retains the observed payloads, timestamps, order and receipt identities, rejected trial, checks, hashes and native steps. [Evidence](dashboard-evidence.json)

The test used normal PHP ingress, private SQLite data, the database queue, upstream Laravel Reverb and fixture-issued Gateway credentials. The WebSocket role had a seeded serving report. Role deployment, registry synchronization, backlog under load and client reconnects after Reverb data loss were outside this run. Live delivery has the Gateway's best-effort semantics. The durable Operation remains available through its ordinary HTTP poll.

To reproduce, build the release binary from `46688d5f36` and use the harness at `4915e703d1` on 4225. Stage each revision in its own directory, validate the workflow, then supply a fresh fixture name per run. [Staging](stage-dashboard) · [Native workflow](workflow-dashboard-routing.yaml)
