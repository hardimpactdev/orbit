# Extension List R3

[Annotated chart](list-r3.mmd) · Draft for parent review on Beast 4225. `GET /api/v1/extensions` is a synchronous public read, outside the driver's inventory of 132 durable calls. R3 adds the reader selection and database identity guard to the chart. The prior [R2 chart](list.mmd) and [brief](list.md) retain their exact pins.

## Public admission and private listener

The ordinary PHP route authenticates the active WireGuard peer from the server's `REMOTE_ADDR` through `RequireActiveWireGuardPeer`. `RequireNodeAccess` resolves the controller's `ServingNode::Gateway` scope and enforces the stock access rule before selection. `EnsureRequestId` establishes `orbit.request_id` and the public `X-Orbit-Request-Id` response header. PHP forwards its admitted peer address and normalized request ID from those server-held values. It gets the ordered catalog from `ExtensionRegistry::names()` on the running PHP release. The stock order is `tasks`, `ai-router`, `documents`, `vault`, `conn`.

Follow the Activity private-reader pattern on the matched Metrics source. The Extension read has an independent PHP selector and a Rust serve mode that mounts the Extension read endpoint only in that mode's private route table. It uses `firewall_ingress::serve` with original-peer forwarding enabled, an owner-only `0700` directory and the `0600` Unix socket. The listener derives trusted `PhpIngress` and `ConnectInfo` from the PHP adapter. The Rust read requires that trusted context. PHP constructs one private `GET /api/v1/extensions` on that socket. It encodes the ordered catalog as a JSON list in one query field and the device and inode as separate decimal fields. It sets `X-Orbit-Ingress-Peer` and `X-Orbit-Request-Id` itself. Public body, query and forwarding headers supply none of those internal fields. The PHP selector off state uses the existing list controller.

## Bind the reader before settings SQL

Choose the effective PHP Gateway SQLite connection used by `SettingRepository` and derive the configured file from its driver and database name. The Rust read explicitly selects the named `gateway` connection, as `activity_http::gateway_db` does. The framework's default connection at this pin is `native`. The two sides qualify as a matched release, with a compatible SQLite schema and private envelope. Configure both against one existing, stable, regular SQLite main file. The matched startup binds the Rust listener to a retained read-only connection from the named Gateway connection and pins the device and inode for its opened main file. PHP binds its effective connection configuration and file identity at the same startup boundary. The release must keep the database file and path stable for both processes' lifetimes. At setup, tie the identity to the SQLite main-file open on each side and verify the actual open descriptor's device and inode against the effective configuration. For the comparison, observe these opens and descriptors outside timing. A pathname stat alone cannot establish what an already-open connection reads. The selected Rust handler uses the retained connection without a fresh pool checkout.

Use the engine's exact device-and-inode comparison as the identity precedent. Its `supportsLocalPlan` and `local_plans` compare filesystem metadata over a preflight GET. Here PHP sends the configured Gateway file's device and inode with the ordered catalog in the one private read. Rust validates the typed envelope, rejects unknown or duplicate fields, compares both identity fields against the pin associated with its retained reader, and only then prepares the settings SELECT. Missing, invalid or mismatched identity yields a typed private `store_identity_mismatch` outcome with zero settings reads and no values. PHP returns a selected HTTP 503 with the ordinary error envelope and request-ID header. The disabled selector and the protected-value outcome below have separate stock PHP paths.

For a file replacement, disable selection, drain traffic and stop both processes before replacing the file. Reopen, verify the matched opened file and requalify the release before re-enabling selection. A lost pinned reader fails the selected read. No request-time rebind, compatibility GET, schema probe or engine call belongs to this slice. Startup opens, listener lock and file-binding verification are setup costs. The per-request Rust identity guard compares the two supplied fields in memory before settings SQL.

## Settings and wire behavior

The first candidate is the complete five-provider stock catalog. PHP derives the order dynamically and Rust checks that the catalog has each supported slug once. Reject unsupported, incomplete, duplicate or malformed catalogs before settings SQL. Use one read-only parameter-bound SELECT for `key`, `value` and `is_secret` from `settings`, constrained to `scope_type = 'gateway'`, `scope_id = 0` and an exact-key IN list for the admitted slugs. Bind scope and keys as values. Unrelated or differently scoped settings are outside the query. A SQL failure or malformed result shape fails the selected read.

Match `SettingRepository::get` and `ExtensionStore::enabled`. A missing row is false. A null value is false before reading its protection marker, including a protected null. A non-null protected value returns a typed decline alone. PHP then calls the whole existing `ExtensionStore::all` reader, including Laravel `Crypt` and its stock success or failure outcomes. For supported plain rows, the exact logical string `'1'` alone enables a slug. Plain `'0'` and any other plain string are false. Unexpected SQLite storage shapes or invalid non-null protection markers fail the selected read. Rust never returns plain setting content or ciphertext.

Return an ordered sequence of slug and boolean pairs on success. PHP checks that the reply matches its admitted catalog and rebuilds the ordered associative array for the public JSON object. Preserve the stock `data` booleans and `meta.request_id` with the same public request-ID header. Wrong reply shape, unavailable transport and other selected errors fail through PHP. The protected-value decline is a specific typed outcome.

| Path | Settings SELECTs | Private exchanges |
| --- | --- | --- |
| Stock success, N registered slugs | N uncached Eloquent gets | 0 |
| Selected compatible rows | 1 exact-key bulk SELECT | 1 |
| Selected protected non-null decline, complete PHP traversal | 1 + N | 1 |
| Selected identity or catalog rejection in Rust | 0 | 1 |

A PHP decryption error may stop the stock traversal early. Count the reads it actually reached in that branch. A transport failure may prevent a reply. The counts cover settings SQL and the private exchange independently of PHP access lookups, Activity, and release setup. The selected successful flow grows from six to seven numbered steps by adding the pre-SQL guard. The public route issues zero signed orders, Operations, engine deliveries or runtime Swamp calls.

## Proposed ordinary comparison

Plan one ordinary native `GET /api/v1/extensions` in each leg through the same WireGuard Gateway, as the same authorized peer. Use the matched PHP source for the stock read and the candidate ingress. Use the same isolated regular SQLite file and a fixed fixture seeded outside action timing. Seed `tasks` with protected null, `ai-router` with plain `'0'`, `documents` with plain `'1'`, leave `vault` absent, and seed `conn` with plain `'01'`. Protected null exercises the logical null shortcut within the five-provider fixture. The ordered result is false, false, true, false, false. Record each response's status, ordered JSON fields and booleans, and correspondence between `meta.request_id` and `X-Orbit-Request-Id`.

Qualify the matched PHP and Rust release pins, socket mode and actual opened-file identities before timing the two GETs. Record the fixture row shape and stable device/inode before and after the pair, outside action timing. Attribute settings SELECTs and the one private exchange to the selected handler separately from admission, Activity, fixture seed and setup. Observe the expected zero signed orders, Operation records, engine deliveries and runtime Swamp calls. The native driver is part of the future comparison. That comparison and its measurements remain pending.

## Exact source pins

R1 commit `98472c851ea0c8d272b914fea32cb0a95ec3128e`, chart blob `421ad1ec8bd948a8612b21888b954369f3aa4577` and brief blob `e00e91dcf7ed690c3268fda6fb2e529d04ccc15d`.

R2 commit `3ea69a8808b4562ce52ac67578253e5a566f580e`, chart blob `3b255bb630ea75b26e2a6f014bf8a0de14d5041d` and brief blob `36bf66fdc289ea07adb17ee503cd225a72913f9d`.

All 18 source blobs below match both the original `1cb521c36259c51b1402d4e42b0bc3e070b19b23` and the matched Metrics PHP source `12e31ef8ce39ace868fe9f44cd52f7fceba54c3a`.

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

### Matched transport and identity dependencies

The PHP table uses `12e31ef8ce39ace868fe9f44cd52f7fceba54c3a`. The Rust table uses `14c3cb29ca0b9101d8733bc1a7384fc4470b145e`. Git tree IDs for the spike and agent source match across those revisions. The Metrics qualification source manifest is `4549de40f0647c89a285c4f113c0195bf2c2d67a:spikes/laravel-rust-queue/metrics-exporter-enable-r3/evidence/candidate-pinned-php-stage.txt`, blob `f7f1f92dbb55c73e253dc901c491affe89eb02a2`. The pins establish the precedents. An Extension candidate release remains to be qualified.

| Source | Blob | Path |
| --- | --- | --- |
| PHP | `d5c5c368689132b9dc2e5c1bfd6baeebedf12bde` | `apps/gateway/bootstrap/app.php` |
| PHP | `31629bd1977c89a4b560e87b8dd583e4ced4f02d` | `apps/gateway/routes/api.php` |
| PHP | `67d1b09150bb5dc50ae3585062aae661c47ef02d` | `apps/gateway/routes/api/activity.php` |
| PHP | `e8e831eeaee1da5d8aec9291fcb1b953abb687f5` | `apps/gateway/config/database.php` |
| PHP | `9bb5fe328054b30ff7324cbbefa3c6e2c5402af2` | `apps/gateway/config/orbit.php` |
| PHP | `26b2ab3fa17e4b8eb8847e7d823588d375d568ec` | `apps/gateway/app/Http/Middleware/EnsureRequestId.php` |
| PHP | `d7616db04bcca1d6ede71334bbb29b60c87fd88f` | `apps/gateway/app/Http/Middleware/RouteRustFamily.php` |
| PHP | `a964990a1bb2484b259c55bb081fd94a8c64020a` | `apps/gateway/app/Http/Middleware/RecordCommandActivity.php` |
| PHP | `1c82c37d3098eb05d6e69e869eb8447abee832f5` | `apps/gateway/app/Http/Responses/ApiErrorResponse.php` |
| PHP | `08886a43ea6dfe63039213443de5e2ac3281d460` | `apps/gateway/app/Http/Authorization/ServingNode.php` |
| PHP | `a62ea5ce1f08493062127134ac98b05975004170` | `apps/gateway/app/Http/Authorization/ServingNodeResolver.php` |
| PHP | `080f33a1c44ac6a786a41fece5987b3f4ca163b2` | `apps/gateway/app/Domain/Nodes/NodeAccessAuthorizer.php` |
| PHP | `527b0760f2b015638e1dfd66e73e5c3e95ca4214` | `apps/gateway/app/Infrastructure/Engine/RustEngineWorker.php` |
| Rust | `901c118a42c1c4f528f91dd2cca99fed08a44e21` | `spikes/laravel-rust-queue/src/main.rs` |
| Rust | `daaf42ac97d971d172cbfdba54fe2ca162e5d985` | `spikes/laravel-rust-queue/src/firewall_ingress.rs` |
| Rust | `30509651c9caf55cad21cc4502039c192d69cba5` | `spikes/laravel-rust-queue/src/activity_http.rs` |
| Rust | `4dd92ce7ede89646c9910500d8e04840fd8089fc` | `spikes/laravel-rust-queue/src/activity_list.rs` |
| Rust | `04c5293205cec9ab439c3d640a6b882f1ee7a671` | `spikes/laravel-rust-queue/src/engine_worker.rs` |
| Rust | `f2b9608dd0a7a6ecc51c768ec5a66e94b335941b` | `spikes/laravel-rust-queue/Cargo.toml` |
| Rust | `f4c7a18e7345c97d640a8208fc10d4ffc72c4db6` | `spikes/laravel-rust-queue/Cargo.lock` |
