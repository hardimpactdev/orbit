# force-destroy-development-clone

Use [the shared Instance proof launcher](../complete/README.md) with the `destroy` case. It stages the driver in the disposable Swamp runner, holds the outer fleet lock through cleanup and checks that disk usage stays below 75% before staging.

The driver must provision a running development clone with a distinct surviving source, an exclusive private Route, a separately owned serving sibling and a known firewall tuple. Use an isolated Gateway database, caller identity and Incus resources. Follow the [Destroy review](../../../instance-copy-removal/destroy-review.md#phase-1-audit) for the selection and observation contracts.

The shared runner calls the driver's `delete PATH` action. Issue one authenticated public DELETE with `force=true`, then return the HTTP envelope for polling the admitted Operation. After polling confirms `removed=true`, the driver's `observe ADMITTED_ID OBSERVED_ID INSTANCE_ID` action verifies the clone and owned resources are absent, withdrawal took effect, the source and sibling survive, the removal completed and holds released. Return the booleans named in [the workflow](proof.yaml). Cleanup settles in-flight work and checks for zero fixture resources even after a partial prepare.

The fixture driver still needs to be supplied.
