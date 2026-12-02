# Extension List

[Annotated chart](list.mmd) · Draft for Instance 4225. `GET /api/v1/extensions` reads the provider catalog and its Gateway-scope booleans. PHP's provider registration order determines the map order. The API returns `data` and `meta.request_id`. The CLI adds its own unknown-state presentation when discovery fails.

## Candidate and runtime replacement

First scope is the ordinary Gateway-authorized read for the full stock provider registry. Keep active-peer and directed Gateway admission, API projection and CLI discovery at their current boundary. Pass the registered slugs in provider order from the active release to a private Rust read for the existing Gateway settings. Use the same key format, scope and strict stored-value comparison as `ExtensionStore::enabled`. Derive the catalog from the running framework providers so rolling release order and custom registrations cannot diverge. Return the ordered boolean map and propagate storage failures through the stock API error handling. The request creates zero settings writes, Operation records or runtime work.

The main path has three chart steps. It uses one settings snapshot and one ordinary call. The private read adds one Gateway-local exchange. Enable and Disable share the catalog but have their own guarded writers.

## Proposed ordinary comparison

Use one `GET /api/v1/extensions` through the same normal WireGuard Gateway in each leg against equivalent settings with one stored enabled value and one missing switch. Match status, exact map order and booleans and the request-ID envelope. Independently compare settings rows before and after and confirm zero Operation or product worker dispatch. The comparison is proposed.

## Exact source pins

Stock checkout `1cb521c36259c51b1402d4e42b0bc3e070b19b23`.

| Blob | Path |
| --- | --- |
| `f598dfae257e5a132a72862a4e4746f409ba5031` | `apps/gateway/routes/api/extension.php` |
| `b42e0d0b8cfa6fd0ec1a76d4b0d626d649cf7a15` | `apps/gateway/app/Http/Controllers/Api/ExtensionsController.php` |
| `aeaed2e27606d09b0f7e8118f99f1acf1f7d9534` | `apps/gateway/app/Domain/Extensions/ExtensionRegistry.php` |
| `086fde922776f812b9aead50bba36df43e2326b9` | `apps/gateway/app/Domain/Extensions/ExtensionStore.php` |
| `ca769badab251211136992c455f697d08745d062` | `apps/gateway/app/Domain/Settings/SettingRepository.php` |
| `6676588695254c52956bead3e6511920172a5e8d` | `apps/gateway/bootstrap/providers.php` |
| `dbdc23e3c400d10bb99906677d1c3d3576926ac7` | `apps/cli/app/Services/Extensions/GatewayExtensionState.php` |
| `32c68fa318a5cb2fa4777cbd91821d5ff59a8653` | `apps/cli/app/Commands/Extension/ListExtensionsCommand.php` |
| `ab8ca31741caded5b925842ccf87423017f6c7c8` | `docs/cli/extension/list.mdx` |
| `bb16ece03659c50d725c4355eb881d2ecccc75f0` | `docs/reference/extensions.md` |
