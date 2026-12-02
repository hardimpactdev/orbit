# Extension Disable R2

[Annotated chart](disable.mmd) · Draft for Instance 4225. `POST /api/v1/extensions/{extension}/disable` validates the registered slug, refuses an enabled dependent with `extension.required` 409 and deletes the Gateway switch before calling the provider's disable hook. Hook failure leaves the switch off. Existing resources and already-owned work follow their extension-specific lifecycle.

## Candidate and runtime replacement

First scope is `documents` with the pinned provider catalog showing its inherited empty disable hook and no declared dependents. Keep ordinary PHP Gateway admission and slug validation. Use the same catalog selection as [Extension Enable](enable.md). Replace the local settings deletion in `DisableExtensionAction` with a Rust SQLite transaction using the existing Gateway setting scope and key. Report success only after commit, including the case where the row was already absent. Preserve the stock error envelope on storage failure. On a lost response after a selected write, the authoritative setting expresses the result. The request must never send a second mutation. Provider hooks and dependent graphs outside this admitted slice keep the PHP path until their ordering is available. The switch owns serving state. Resource cleanup and any extension-specific destroy Operation retain their existing owners.

Stock Tasks disable stages its notice after the settings deletion. That hook only stages the notice. It does not tear down the model guard or any Task workspace. `TasksServiceProvider` flushes `TaskBroadcasts` during termination. The shared `RecordEventBroadcaster` uses configured Reverb after the response, with possible delivery to both current and retiring servers during a move. This is the stock hook path. The Documents hook has no notice, guard lookup or remote call.

The selected Documents path has six numbered steps and one ordinary request. The candidate adds one Gateway-local request/response for one delete transaction and returns the PHP envelope after acknowledgement. Shared PHP Activity records the POST. The switch creates zero Operations, signed orders, Reverb notices or worker runs in this slice. These are source and design counts. Candidate measurements remain withheld.

## Proposed ordinary comparison

Use one `orbit extension:disable documents --json` per leg through the normal WireGuard Gateway on equivalent disposable settings with Documents initially on. Match status, CLI JSON and the exact switch deletion. Check the corresponding Extension List state through its existing read contract and query the settings independently for unintended writes. Confirm zero hook effects, Operation records or product runs. The comparison is proposed.

## Exact source pins

Stock checkout `1cb521c36259c51b1402d4e42b0bc3e070b19b23`.

| Blob | Path |
| --- | --- |
| `f598dfae257e5a132a72862a4e4746f409ba5031` | `apps/gateway/routes/api/extension.php` |
| `b42e0d0b8cfa6fd0ec1a76d4b0d626d649cf7a15` | `apps/gateway/app/Http/Controllers/Api/ExtensionsController.php` |
| `e23de53424be9224ccdf332dbb44b6dd00ab41db` | `apps/gateway/app/Actions/Extensions/DisableExtensionAction.php` |
| `4f8a8bc039c65ee5d0ffda274d50e1ca07449694` | `apps/gateway/app/Domain/Extensions/ExtensionDependencies.php` |
| `086fde922776f812b9aead50bba36df43e2326b9` | `apps/gateway/app/Domain/Extensions/ExtensionStore.php` |
| `ca769badab251211136992c455f697d08745d062` | `apps/gateway/app/Domain/Settings/SettingRepository.php` |
| `4de1a7401f6ca6814d5835394edfc8088fec4f80` | `apps/gateway/app/Providers/ExtensionServiceProvider.php` |
| `14a0ce98a9a455cdcb93aaf98a6521a0c5b04913` | `apps/gateway/app/Providers/TasksServiceProvider.php` |
| `a03a6371f9cf8266e05b65925bed9cec19176b33` | `apps/gateway/extensions/documents/src/DocumentsServiceProvider.php` |
| `6676588695254c52956bead3e6511920172a5e8d` | `apps/gateway/bootstrap/providers.php` |
| `68a774a2aa3333cc33bba7eb26142e5bf0335f54` | `docs/cli/extension/disable.mdx` |
| `bb16ece03659c50d725c4355eb881d2ecccc75f0` | `docs/reference/extensions.md` |
| `80b71c58cc6672539a280ac04e66c6a4c60ae6be` | `apps/gateway/app/Domain/Tasks/TaskBroadcasts.php` |
| `71101e429e7edcc9edb3a8a9b8b4c49d2563be12` | `apps/gateway/app/Domain/Broadcasting/RecordEventBroadcaster.php` |
| `7423be594b851f0af52e552dfaebc988ce12eb36` | `apps/gateway/app/Domain/Broadcasting/RealtimeConnection.php` |
| `a964990a1bb2484b259c55bb081fd94a8c64020a` | `apps/gateway/app/Http/Middleware/RecordCommandActivity.php` |
