# Swamp

Settings of the repository's Swamp checkout: `.swamp.yaml` names the release and `extensions/models/upstream_extensions.json` pins the `@swamp/cfgmgmt` extension. It holds no workflow.

Swamp neither operates the fleet nor proves operations. The Hub and `orbit-agent` do the work (see [Add a node](../docs/guides/add-a-node.mdx)), and [proofs/](../proofs/README.md) proves it.

## A central Swamp as a client of the Hub

A Swamp outside this repository may run maintenance workflows, such as dependency upgrades. To Orbit it is one more HTTP client with access to the Hub:

| Step | Request to the Hub |
| --- | --- |
| Find a queued run | `GET /api/v1/projects/{project}/schedules/{schedule}/runs` |
| Claim it and get its Instance | `POST /api/v1/instances` with `restricted: true` and `schedule_run_id` |
| Work in the Instance | `POST /api/v1/instances/{instance}/exec` |
| Publish the commit it made, which ends the run | `POST /api/v1/schedule-runs/{run}/publish` |
| Or hand a change that fails the Project's checks to a repair task | `POST /api/v1/schedule-runs/{run}/repair` |
| Or say how it ended without one | `POST /api/v1/schedule-runs/{run}/complete` |

- The Hub decides when a run is due, who owns it, and when its Instance goes. It is the only scheduler of these runs.
- The Hub never calls Swamp, and knows of a workflow only its name and its `inputs`. What to upgrade, and what counts as success, is decided in the workflow.
- No Swamp program and no Swamp credential goes into an Instance, and Swamp reaches no Instance over SSH.

[Workflows outside Orbit](../docs/concepts/schedules.mdx#workflows-outside-orbit) describes the runs. No workflow, server or grant for a central Swamp is set up here, and no Project schedule starts one until that is authorized.
