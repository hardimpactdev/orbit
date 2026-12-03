# Firewall on a Node without the firewall executor action

On Beast instance 4225, a real Linux executor reported 19 host actions. Its report omitted `ufw.ensure_rule`. Stock PHP and the combined Rust candidate both accepted public firewall allow and remove requests on that Node. Both used the same `operation-firewall-direct` workflow, the same SSH commands, and the same public Operation polling endpoint. [Case observations, exact arguments, workflow steps, hashes, and rejected fixture trials](legacy-evidence.json)

| Gateway source | Native rehearsal | Native allow and remove |
| --- | --- | --- |
| Stock PHP `589776b56b` | `0fc157a5-4b4b-4935-a6c2-c633a6dada0b` | `286fc908-1561-486e-b61d-8cc6bb0d28e4`, `538788d3-6c66-430b-a0ab-d3391e1cba15` |
| Combined candidate `be997979c9` | `3e8ab6c9-55b5-4746-b830-3eb31584305f` | `4796d147-488a-4bca-a1d2-99bd3039bfba`, `c67953a1-854a-461b-98cb-9376ce6700cd` |

The candidate received six POST requests on its private Rust ingress. For each action the proof paused the PHP bus consumer, sent the request through ordinary HTTPS and repeated it with the same idempotency key. SQLite contained one queued Operation, its pinned Swamp ownership and one durable dispatch row. The PHP start queue was empty. After the consumer resumed, the existing `StartAdmittedSwampRun` worker submitted the operation. A third POST after completion still returned the original ID. Both durable dispatch and notice tables drained.

The Swamp worker authenticated with a fixture token, matched the workflow's `role=swamp` placement, and used official `@swamp/ssh` with a pinned host key and an ephemeral identity. For each run, the first UFW read, plan, two changes, second read, check and native assertion passed. Six unused change slots were skipped. The allow added IPv4 and IPv6 rows for port 8443 and a live IPv4 request returned 200. Remove deleted both rows and the same request timed out. The database gained one active rule on allow and lost it on remove. Neither operation created an engine step, NATS order or executor receipt.

The harness connected the stock `SwampRunSubscriber` to each bound Operation ID. It followed the real native run and dispatched the normal `ProjectEndedNativeRun` job to the private database queue. A separate public HTTPS read observed the terminal state. The proof used a single disposable Linux target and temporary Swamp access tokens with admin rights inside its own repository. The SSH identity, target data, private queues, network namespaces and processes were removed. The host's IPv4, IPv6 and UFW configuration fingerprints matched before and after each rehearsal. Capability changes during an admission, production grants, high availability and deployment remain outside this result.

## Repeat on 4225

Use the harness at `af5dbc5168` or the tested combined commit. Stage stock and candidate separately with their source commits and binaries. Stock uses the previously pinned combined binary only as a fixture bus observer and idle listener. Its routing trace stays empty. The candidate binary SHA-256 is `01676ba5af0e25c0040711b827dfc0707ad00b2499658b4c007a3fcafcfdbbda`.

```bash
w=spikes/laravel-rust-queue/swamp/legacy-routing
"$w/stage" stock 589776b56b /path/to/combined-d6ddee897d-binary
"$w/stage" candidate be997979c9 /path/to/candidate-release-binary
incus exec nested-gateway -- runuser -u orbit -- bash -ec '
cd /home/orbit/legacy-proof/repo
export SWAMP_API_KEY_FILE=/home/orbit/.config/swamp/api-key SWAMP_NO_TELEMETRY=1 SWAMP_NO_UPDATE_CHECK=1
swamp workflow validate legacy-routing --json
swamp workflow run legacy-routing --input release=stock --input name=wr-legacy-stock --json
swamp workflow run legacy-routing --input release=candidate --input name=wr-legacy-rust --json
'
```
