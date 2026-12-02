# Extension Enable R2

[Annotated chart](enable.mmd) · Draft for Instance 4225. `POST /api/v1/extensions/{extension}/enable` validates the provider slug, checks that every required extension is registered and enabled, invokes the provider hook, then writes the switch. Unknown slugs fail validation and disabled dependencies return `extension.dependency_disabled` 409. The old switch value survives hook failure, including when a repeated enable finds a previously enabled switch. Setup work for an extension with its own setup command stays with that command.

## Candidate and runtime replacement

First scope is the registered `documents` provider from the pinned provider manifest with its inherited empty enable hook, no dependencies and no enabled dependents in that catalog. Select it from the active release's verified provider contract after ordinary PHP Gateway admission and slug validation. Replace the single switch upsert in `EnableExtensionAction` with a Rust SQLite transaction on the existing plain Gateway setting `extension.documents.enabled`. Use the stock settings identity and value `1`. Build the stock response only after the commit is acknowledged. A repeat is safe and writes the same logical value. An ambiguous exchange must settle against the authoritative setting or fail the request under the shared ingress contract. There is no second writer attempt within that request. Tasks and provider hooks with effects or configuration checks require their own runtime contract and remain in PHP in this slice.

Stock Tasks enable checks the stored ai-router switch, guard Node and latest succeeded guard or model-forwarder Operation before staging the notice. This only reads the existing guard state. The notice is staged before the switch write, and the terminating path flushes whatever the hook staged. `TasksServiceProvider` flushes `TaskBroadcasts` during termination. The shared `RecordEventBroadcaster` uses configured Reverb after the response, with possible delivery to both current and retiring servers during a move. This is the stock hook path. The Documents hook has no notice, guard lookup or remote call.

The selected Documents path has six numbered steps and one ordinary request. The candidate adds one Gateway-local request/response for one upsert transaction and returns the PHP envelope after acknowledgement. Shared PHP Activity records the POST. The switch creates zero Operations, signed orders, Reverb notices or worker runs in this slice. These are source and design counts. Candidate measurements remain withheld.

## Proposed ordinary comparison

Use one `orbit extension:enable documents --json` per leg through the normal WireGuard Gateway on equivalent disposable settings with Documents initially off. Match status, CLI JSON, request metadata and the exact setting key/value. Independently read the resulting switch through the Extension List contract and check for zero unexpected writes, hooks, Operations or product runs. The comparison is proposed.

## Exact source pins

Stock checkout `1cb521c36259c51b1402d4e42b0bc3e070b19b23`.

| Blob | Path |
| --- | --- |
| `f598dfae257e5a132a72862a4e4746f409ba5031` | `apps/gateway/routes/api/extension.php` |
| `b42e0d0b8cfa6fd0ec1a76d4b0d626d649cf7a15` | `apps/gateway/app/Http/Controllers/Api/ExtensionsController.php` |
| `97b79923f5fa73c1500a9c19e1ecb8f47c0c8ed7` | `apps/gateway/app/Actions/Extensions/EnableExtensionAction.php` |
| `aeaed2e27606d09b0f7e8118f99f1acf1f7d9534` | `apps/gateway/app/Domain/Extensions/ExtensionRegistry.php` |
| `086fde922776f812b9aead50bba36df43e2326b9` | `apps/gateway/app/Domain/Extensions/ExtensionStore.php` |
| `ca769badab251211136992c455f697d08745d062` | `apps/gateway/app/Domain/Settings/SettingRepository.php` |
| `4de1a7401f6ca6814d5835394edfc8088fec4f80` | `apps/gateway/app/Providers/ExtensionServiceProvider.php` |
| `14a0ce98a9a455cdcb93aaf98a6521a0c5b04913` | `apps/gateway/app/Providers/TasksServiceProvider.php` |
| `a03a6371f9cf8266e05b65925bed9cec19176b33` | `apps/gateway/extensions/documents/src/DocumentsServiceProvider.php` |
| `6676588695254c52956bead3e6511920172a5e8d` | `apps/gateway/bootstrap/providers.php` |
| `196449983ec8d0a50b1dbb8517aad7e9b1aed9c6` | `docs/cli/extension/enable.mdx` |
| `bb16ece03659c50d725c4355eb881d2ecccc75f0` | `docs/reference/extensions.md` |
| `80b71c58cc6672539a280ac04e66c6a4c60ae6be` | `apps/gateway/app/Domain/Tasks/TaskBroadcasts.php` |
| `71101e429e7edcc9edb3a8a9b8b4c49d2563be12` | `apps/gateway/app/Domain/Broadcasting/RecordEventBroadcaster.php` |
| `7423be594b851f0af52e552dfaebc988ce12eb36` | `apps/gateway/app/Domain/Broadcasting/RealtimeConnection.php` |
| `91b20ff1902c154c3a8aac8063aebf78d4da3e64` | `apps/gateway/extensions/ai-router/src/Infrastructure/AiRouterContainerModelRoute.php` |
| `f3fde0f647eb8358199bb8a3ad7d3ecaf7c87eea` | `apps/gateway/extensions/ai-router/src/Domain/AiRouterTaskGuard.php` |
| `a964990a1bb2484b259c55bb081fd94a8c64020a` | `apps/gateway/app/Http/Middleware/RecordCommandActivity.php` |
