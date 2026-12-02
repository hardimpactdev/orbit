# Proof and Executor Phase 2 integration

`conn_tasks::executor::register_private_routes(routing)` registers
`POST /engine/executor-proof/start` and `POST /engine/executor-proof/finish`
on the private Unix listener. Both actions use the existing SQLite coordinator
and the engine writer lock. The candidate PHP coordinator must create its
Operation with `state.executor_proof_owner = "rust"` and pass its Operation ID
and request UUID on both calls. For sleep, capture the disposable lease as
`state.executor_power_fixture`, with its `scope` set to
`fixture-sleep-one-order` and the matching numeric `node_id` and
`instance_id`. Scope selection and lease qualification belong to the caller
before admission. The existing PHP signer, Reverb publisher, result listener
and waiter execute the order. The worker applies the final transition and uses
the existing Operation notice outbox. These routes must only be registered
in the private listener's routing branch.

`conn_tasks::proof::dispatch(command)` handles `proof:verify-report`,
`proof:command-report` and `proof:equal-base` before application boot. Declare
`proof_command_report`, `proof_verify_report` and `proof_equal_base` at the
binary crate root. Each evaluator consumes one JSON object on stdin and returns
one JSON object on stdout on success. A nonzero exit means the caller cannot
apply a Rust verdict. The PHP caller must capture the evaluator at admission,
supply the bound identities and source or report data, validate the echoed
identities, and apply the existing guarded terminal write. The report
evaluators perform no fleet preparation or execution.

Apply `phase-2-build.patch` with the shared registration. It enables
Serde JSON's `unbounded_depth` feature, which the report parser uses with its
own PHP-compatible depth limit. It also removes the archived coordinator's
import of the deleted `executor_core::receipt::Line` and compares the existing
Reverb result fields exactly as PHP does.

The merged PHP tree does not invoke these private routes or commands. The
archived R1 workflows describe the PHP and fixture prerequisites. In the
fresh nested fleet there were no task-owned copies, warm proof copies, or
dedicated executor proof projects. Proof Run still requires an authorized
trusted GitHub source for the ordinary keyed CLI and queue comparison.

The persistent `swamp/proof/report-parity` workflow compares the report
evaluators with the pinned stock PHP reducers on synthetic report inputs. Its
launcher stages the binaries and sources in a private directory on
`nested-gateway` and verifies cleanup. This covers the report reduction
contract only. The standalone and shard workflow, Operation and teardown
comparisons still require qualified paired copies.
