# Extension List R2

[Annotated chart](list.mmd) · Draft for Instance 4225. `GET /api/v1/extensions` reads each registered extension's Gateway switch. This pair describes one synchronous public contract outside the driver's current inventory of 132 durable calls.

## Stock read

The API authenticates the active WireGuard peer and enforces `ServingNode::Gateway`. `ExtensionStore::all` gets `ExtensionRegistry::names()` in PHP provider registration order and calls `enabled` for each name. Each `enabled` calls `registry->find` and performs one `SettingRepository::get` for `extension.<slug>.enabled` in scope `gateway` with ID `0`. The shape is one public call and **N source-level settings gets** for **N registered slugs**. `SettingRepository::get` executes a scoped Eloquent `first()` for each call and has no settings-result cache. The CLI's separate process-local discovery memo and offline presentation are client behavior.

The settings identity is unique by scope type, scope ID and key. The schema stores a nullable text value and a protection flag. `Setting::casts` converts the scope type, scope ID and flag, leaving `value` without an Eloquent cast. `SettingRepository::get` returns null for missing rows or null values before inspecting protection. It returns plain text directly and uses Laravel `Crypt::decryptString` for non-null protected values. Its writer defaults to plain and encrypts only non-null values explicitly marked secret. `ExtensionStore::set` stores plain text `'1'` on enable and deletes the row on disable. For every registered slug, the logical string `'1'` alone enables it. Null, missing, `'0'` and other plain strings produce false.

## Candidate and runtime replacement

PHP keeps authenticated admission, derives the ordered slugs from its running providers, and makes one private Rust read for the admitted catalog. Rust does one bulk read for the exact keys in scope `gateway` and ID `0` from the same authoritative SQLite database. Include the nullable value and protection flag in that snapshot. Match the stock plain-text comparison and use catalog order to construct the ordered boolean map. Use an order-preserving private encoding and have PHP reconstruct the ordered associative array for the public JSON response. Preserve `data` as the slug-keyed boolean object for the stock catalog and `meta.request_id` from the admitted request. Neither raw values nor ciphertext are returned from Rust.

The first candidate scope is the ordinary stock-provider list with plain switches, absent rows or null values. A non-null protected switch is outside that scope. The one bulk read detects it and returns a typed decline before emitting a map. PHP then serves the request with its existing reader and decryption and error semantics. Private transport, storage and projection errors follow the ordinary API error path. This keeps Laravel's decryption key at its current boundary and avoids interpreting ciphertext as a disabled switch.

The proposed selected path uses **one bulk settings read**, with **one added Gateway-local request/response**. The public path is still one request/response. The route has zero signed orders, Operations or product worker dispatches. Including the two private arrows, the chart's successful path expands from three numbered steps in R1 to six in R2. These are source and design counts. Timing, SQL traces and candidate measurements are withheld until an ordinary comparison runs.

## Proposed ordinary comparison

Use one `GET /api/v1/extensions` through the same normal WireGuard Gateway in each leg. Supply equivalent stock-provider settings with plain `'1'`, plain `'0'`, a null value and an absent key. Confirm status, public field shape, exact map order and booleans, and the request-ID envelope. Independently compare settings rows before and after and record the actual scoped read counts, private exchanges and zero signed orders or product dispatches. The comparison is planned.

## Exact source pins

R1 commit `98472c851ea0c8d272b914fea32cb0a95ec3128e`, chart blob `421ad1ec8bd948a8612b21888b954369f3aa4577` and brief blob `e00e91dcf7ed690c3268fda6fb2e529d04ccc15d`. Stock checkout `1cb521c36259c51b1402d4e42b0bc3e070b19b23`.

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
| `a50b7631a54074fc6e5dbf17bbc3acf7ece0de42` | `apps/gateway/app/Http/Middleware/RequireActiveWireGuardPeer.php` |
| `373804d2c929db6ab5d784bf02a4fc04a3d10d30` | `apps/gateway/app/Http/Middleware/RequireNodeAccess.php` |
| `12dfee962f8a9fb39b622729a86a47295618c3be` | `apps/gateway/app/Domain/Settings/SettingScope.php` |
| `c6c805000425d15c569184876b0fe53ac53ffe4d` | `apps/gateway/app/Domain/Settings/SettingScopeType.php` |
| `cf29f580daa48a7ebb721a860200fd5da702e79d` | `apps/gateway/app/Domain/Settings/SettingValueProtection.php` |
| `46ce258d3926b13793d6300a9a6a256c1c5277f6` | `apps/gateway/app/Models/Setting.php` |
| `4eebddd7fb980430dbad87f1e5d56dc450292372` | `apps/gateway/database/migrations/2026_12_03_000000_allow_cold_recipe_image_rebuilds.php` |
| `3d9a8bd15c6a19e4498fa600f2e16673d41c84b8` | `packages/php-sdk/src/Responses/Extensions/ExtensionsResponse.php` |
