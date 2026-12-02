# Doctor inspection R2

[Annotated chart](inspect.mmd) · Draft for Instance 4225. The reviewed `docs/cli/doctor/doctor.mmd` owns the operator behavior. This pair records a proposed Rust report slice for `POST /api/v1/doctor`. The unfiltered call reads every accessible Node and all families. A supplied `node_id` must be a positive JSON integer with directed access. Family selection uses a nonempty distinct list of named families. The endpoint returns the report in HTTP 200 even when the report contains findings. Orbit's CLI decides its exit status from the summary.

## Candidate and runtime replacement

First scope is one explicitly admitted managed Linux Node, with exactly `families: ["role"]`. Retain the PHP request and Collection/Node authority checks, the provider-derived role service catalog, and the stock Gateway agent liveness view. Bind a typed read to the admitted Node, supplying its observation management state, liveness and per-role service catalog. Rust replaces the local role comparison within `FactDoctor::report` and its result shaping. Read the ordered role records and the existing unit fact keyed by that Node. Apply the same active-role, systemd unit and evidence-usability decisions, including per-role lifecycle findings, missing evidence, and liveness labels. The PHP boundary projects the same response. Use authoritative provider and liveness inputs as captured by the same request. Existing default, multi-Node and non-role paths remain PHP until their family inputs and evaluators are available. The separate scheduled and Observation collectors keep their PHP evaluator and writer in this slice.

PHP's liveness helper reads subscriber status, then the Node entry and possibly last-seen time from the dedicated file cache under `ORBIT_HOME`. The catalog is usually static role-to-unit selection. On the serving Gateway it may inspect the existing release inventory through `GatewayReleaseHost` and the filesystem observer. These are local inputs to the one private request. Agent presence and unit ingestion remain independent producers.

The unfiltered PHP request may still make an external request on the configured machine bus for each managed Node. The Node family calls `EngineBus::nodeClock`, which reads the last executor report through a JetStream direct KV GET. The bus client may connect or check an idle connection. Missing or failed reads contribute no clock verdict. This branch is outside the role-only slice. The selected role request creates zero bus reads, Swamp calls, signed orders, fresh machine probes and Problem records. Ordinary PHP Activity still records the POST.

The selected path has seven numbered chart steps, one public exchange and one added Gateway-local request/response. The stated counts follow the source and design. Candidate measurements remain withheld.

## Proposed ordinary comparison

Use one `orbit doctor --node=ID --family=role --json` per leg through the normal WireGuard Gateway and the same accessible, already-observed Node state. Seed matching service and missing-unit evidence on equivalent fixtures. Compare status, CLI exit, report counts, finding identity/text, liveness, authorized Node scope and order. Independently confirm the underlying facts and Problem records are untouched and no run or machine read occurs. The comparison is proposed.

## Exact source pins

Stock checkout `1cb521c36259c51b1402d4e42b0bc3e070b19b23`.

| Blob | Path |
| --- | --- |
| `e5654473abe534e4fc2dfd8b4ca26c8c6f816b73` | `apps/gateway/routes/api/doctor.php` |
| `f038c207e2d13e502c5bf95e9079c335fdb9fbf7` | `apps/gateway/app/Http/Controllers/Api/DoctorRunsController.php` |
| `4839be1f70990a49161eaf5434c2099715e08ee8` | `apps/gateway/app/Http/Requests/Doctor/RunDoctorRequest.php` |
| `ba0b4e71291db15a393abf00e1f928d15fc30e26` | `apps/gateway/app/Actions/Doctor/RunDoctorAction.php` |
| `fc653e97dceab9e0c17633a48059376caa4daf67` | `apps/gateway/app/Domain/Doctor/FactDoctor.php` |
| `4e849f2899813252f437c66d8e0c0811688f652c` | `apps/gateway/app/Domain/Doctor/DoctorFamilyInspection.php` |
| `bf67ef5c716da889f62f5af0b81fbbeea461fb6a` | `apps/gateway/app/Domain/NodeFacts/NodeAgentLiveness.php` |
| `a707fb2aa6dcd7584af7167d65fe3ffb7a0348b9` | `apps/gateway/app/Infrastructure/Nodes/NodeRoleServiceCatalog.php` |
| `345295e6898e40e18369cfff328661bf38467d26` | `apps/cli/app/Commands/Doctor/DoctorCommand.php` |
| `0c312d176e385fd77a0c4665955d34b508d2e667` | `docs/cli/doctor/doctor.mmd` |
| `7c331e2ab4958ee99e568ed39e0387f6a7e83551` | `docs/cli/doctor/doctor.mdx` |
| `70cc26c679e0ef063e0936535f7cb945b1db02c8` | `docs/reference/node-agent.md` |
| `7531b1a76b6f79876850ab65388ffc024ffb9a8b` | `apps/gateway/app/Infrastructure/AgentView/CacheAgentStateView.php` |
| `245515f0ffb20d73d27e6b381e34c2ba0eb08265` | `apps/gateway/app/Providers/Domains/AgentViewServiceProvider.php` |
| `309da8ac832dd49ecffbe20a2b0342b8697dda61` | `apps/gateway/app/Domain/Nodes/ManagedNodeEligibility.php` |
| `6cd468337bb499db17be4400a73567a383f418ac` | `apps/gateway/app/Domain/GatewayReleases/GatewayReleaseHost.php` |
| `d38b5688f38f5336e7422318fdf04d5ff71232c1` | `apps/gateway/app/Infrastructure/GatewayReleases/FilesystemGatewayReleaseObserver.php` |
| `2c077c2fd18040db86874384ef4cbd19ea2471df` | `apps/gateway/app/Infrastructure/Engine/EngineBus.php` |
| `1a08007d0cc138fe37765ea690b4d4cf57370555` | `apps/gateway/app/Providers/Domains/EngineServiceProvider.php` |
| `a964990a1bb2484b259c55bb081fd94a8c64020a` | `apps/gateway/app/Http/Middleware/RecordCommandActivity.php` |
