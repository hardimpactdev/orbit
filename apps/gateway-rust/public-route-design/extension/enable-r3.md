# Documents Extension Enable R3

Draft for Beast 4225. The synchronous public `POST /api/v1/extensions/documents/enable` stays outside the 132 durable calls. R3 follows decision `ac97924992e5440d9782a0a9632001f065b02626` and review blob `502d897feccdb3711d1d4104b1be585edd2fc176` at `spikes/laravel-rust-queue/extension-enable-r2-parent-review.md`. R2 is preserved at `3248e85dc546b300d8029fb3700cc40bd8f27769` with chart blob `432329bfa47249b3dbc3ed7d6ddb8e552f24438a` and brief blob `0ef90d5297d9abda8e9167dd37272c9ab98ca1d6`. [R3 chart](enable-r3.mmd) · [R2 chart](enable.mmd) · [R2 brief](enable.md) · [CLI contract](../../../../docs/cli/extension/enable.mdx)

## Public admission and the Documents slice

PHP assigns the request ID, resolves the active WireGuard peer from `REMOTE_ADDR`, and applies `RequireNodeAccess` with `ServingNode::Gateway`. The controller validates the route slug against the running registry and the action resolves the provider. Keep the existing peer, access, and validation statuses and error envelopes. The action checks that each declared dependency is registered and enabled, then calls the provider's enable hook before the setting write. A disabled dependency still produces `extension.dependency_disabled` with HTTP 409. [Route](../../../../apps/gateway/routes/api/extension.php) · [Controller](../../../../apps/gateway/app/Http/Controllers/Api/ExtensionsController.php) · [Action](../../../../apps/gateway/app/Actions/Extensions/EnableExtensionAction.php)

Select only the ordinary typed Documents POST against the pinned provider in the running release and the qualified local SQLite setup below. `DocumentsServiceProvider` is registered under `documents` and inherits `dependencies()` returning `[]` and an empty `enable()`. Registration and boot belong to release setup. There are zero dependency or prior-enabled reads before the store write for this provider, and its repeat still goes through admission and the hook. The selector off state and every other provider keep the stock PHP path. Enabled dependents are a Disable constraint. [Registry](../../../../apps/gateway/app/Domain/Extensions/ExtensionRegistry.php) · [Provider manifest](../../../../apps/gateway/bootstrap/providers.php) · [Defaults](../../../../apps/gateway/app/Providers/ExtensionServiceProvider.php) · [Documents provider](../../../../apps/gateway/extensions/documents/src/DocumentsServiceProvider.php)

## Stock statements and saved row

The unique settings identity binds `['gateway', 0, 'extension.documents.enabled']`. `ExtensionStore::set` calls `SettingRepository::put` with the PHP string `'1'` and plain protection. It uses `Setting::query()->updateOrCreate`. `firstOrCreate` compiles the identity query below. `createOrFirst` then uses the INSERT only on absence. `updateOrCreate` fills and saves an existing row, and `Model::save` enters `performUpdate` only for dirty attributes. The ordinary request is outside a surrounding settings transaction. Laravel's savepoint wrapper runs its closure directly at transaction level zero. [Store](../../../../apps/gateway/app/Domain/Extensions/ExtensionStore.php) · [Repository](../../../../apps/gateway/app/Domain/Settings/SettingRepository.php) · [Model](../../../../apps/gateway/app/Models/Setting.php) · [Schema](../../../../apps/gateway/database/migrations/2026_12_03_000000_allow_cold_recipe_image_rebuilds.php)

```sql
select * from "settings" where ("scope_type" = ? and "scope_id" = ? and "key" = ?) limit 1
insert into "settings" ("scope_type", "scope_id", "key", "value", "is_secret", "updated_at", "created_at") values (?, ?, ?, ?, ?, ?, ?)
update "settings" set "value" = ?, "updated_at" = ? where "id" = ?
```

The INSERT binds the three identity fields, text `'1'`, `false` as SQLite integer `0`, and the same fresh UTC second for both timestamps. SQLite allocates the ID. PDO `lastInsertId` obtains it without another statement. `Setting` has an empty model refresh list. The UPDATE above is the ordinary existing plain off row with a new serialized second. It binds text `'1'`, the new `updated_at` and the existing primary key. Eloquent compares the cast boolean flag and the exact logical value, so a plain off text such as `'0'`, `'01'`, or `'1.0'`, or a null value, changes to text `'1'`. On a changed save `freshTimestamp()` uses `Date::now()` and normal Gateway UTC `Y-m-d H:i:s` serialization. If the new timestamp equals the stored timestamp at that precision, Laravel emits `update "settings" set "value" = ? where "id" = ?` for the plain off row. `created_at` and the primary key stay as stored. [Gateway time zone](../../../../apps/gateway/config/app.php) · [Connection](../../../../apps/gateway/config/database.php)

On an existing protected row stock `put` selects the same identity and writes plain `'1'` with `is_secret=0`. The existing value is opaque storage in this path. It bypasses `SettingRepository::get` and `Crypt::decryptString`, and a protected null is overwritten too. The dirty UPDATE sets `value`, `is_secret`, and `updated_at` when all three change. It omits `value` when the stored text already equals `'1'` and omits `updated_at` when the serialized timestamp is equal. An already-enabled plain row issues zero UPDATE statements and retains both timestamps. A concurrent insert conflict in stock Laravel can cause a write-PDO reselect. The ordinary pair uses isolated fixtures with a single writer per leg. [Repository](../../../../apps/gateway/app/Domain/Settings/SettingRepository.php) · [Stock Disable](../../../../apps/gateway/app/Actions/Extensions/DisableExtensionAction.php)

## Qualify the file used by both connections

Use the implemented read-only List precedent at `69617b90b7971a96de9d53e621a4868809f31460`. Require a matched release, compatible settings schema and one existing canonical regular SQLite main file on the same host. Hold that file fixed across both processes' lifetimes. Qualify both sides against the file's device and inode at setup. A file replacement or retained-handle loss requires disabling selection, draining and reopening both sides against a new verified pin. [List identity design](list-r3.md) · [List PHP adapter](../../../../apps/gateway/app/Infrastructure/Extensions/RustExtensionList.php) · [List Rust binding](../../src/extension_read.rs)

After the empty Documents hook, derive the file from the **effective write PDO used by `Setting`**, with the ordinary single SQLite connection and no read split. Require the admitted PDO and SQLite driver, and run `PRAGMA database_list` directly on that PDO. Require the `main` entry to name the same canonical regular file as the effective connection configuration and the release pin. Check the `main` path and correlate its device and inode to an open descriptor of the PHP process, as in List, under the fixed-file lifecycle. The PDO probe ties the main filename to the actual connection. The descriptor check ties the fixed file to its opened identity. Count the one PDO metadata statement and the file/descriptor checks as identity work. The probe is visible at the PDO boundary, outside any Laravel settings query count. [Effective SQLite configuration](../../../../apps/gateway/config/database.php) · [Implemented List store check](../../../../apps/gateway/app/Infrastructure/Extensions/RustExtensionList.php)

The Rust writer opens the **named `gateway` connection** against the existing file with writing enabled and creation disabled. At startup, acquire and keep one writable connection. On its actual handle require `sqlite3_db_filename(main)` equal to the canonical path, `sqlite3_db_readonly(main) == 0`, and successful Unix VFS `SQLITE_FCNTL_HAS_MOVED` with a zero moved flag. Correlate an open descriptor with the configured device and inode and confirm the same pin after qualification. Store the identity beside that handle and run the transaction on it, with no pool recheckout. The startup open, descriptor checks and VFS qualification are setup. Use the qualified Gateway WAL configuration and 5,000 ms busy timeout. [List handle qualification](../../src/extension_read.rs)

## One private writer exchange

Use `firewall_ingress::serve` with original-peer forwarding, a `0700` directory and `0600` Unix socket. Mount a typed handler only on the private writer listener and require trusted `PhpIngress`. Send one `POST /api/v1/private/extensions/documents/enable` with the PHP-derived file identity and server-derived peer and request ID. The command fixes the scope, key, text value and protection flag. Validate the private input and compare its device and inode to the retained writable handle pin in memory before `BEGIN IMMEDIATE` or any settings SQL. A PHP identity failure uses zero exchanges and zero settings statements. A writer identity rejection uses one exchange and zero transaction or settings statements. [Private ingress](../../src/firewall_ingress.rs) · [List design and matching release precedent](list-r3.md)

In `BEGIN IMMEDIATE`, issue one parameter-bound `SELECT id, value, is_secret, created_at, updated_at FROM main.settings WHERE scope_type = ? AND scope_id = ? AND key = ? LIMIT 1` on the same handle. Support absent rows and ordinary existing rows with text or SQL null values, integer protection flags `0` or `1`, and stock serialized UTC seconds or null timestamps. The protected value is used only for the dirty comparison inside the writer and stays out of responses and telemetry. A row outside those storage shapes produces a typed selected error before a settings write. Insert on absence, update only the stock dirty fields by primary key on change, or leave the already-enabled plain row untouched. Take the normal host UTC timestamp at the insert or changed-save branch, with the same second precision as the PHP model. An update or no-op leaves the SQLite sequence unchanged.

Return a typed acknowledgment with the matching request ID and outcome `inserted`, `updated` or `already_enabled` only after a successful `COMMIT`. A known statement failure rolls back an active transaction. A lost, invalid, timed-out or otherwise ambiguous exchange fails through the ordinary selected PHP error envelope and records failed Activity. No claim of success follows from a later read of the setting. The next ordinary invocation uses the same row rules and preserves timestamps when it finds the already-enabled plain row. A handle left in an unknown state is retired under the qualification lifecycle.

| Ordinary successful state at entry | Stock settings SELECTs | Stock settings writes | Selected settings SELECTs | Selected settings writes |
| --- | ---: | --- | ---: | --- |
| Absent row | 1 | 1 INSERT | 1 | 1 INSERT |
| Existing plain off row | 1 | 1 UPDATE | 1 | 1 UPDATE |
| Existing supported protected row | 1 | 1 UPDATE | 1 | 1 UPDATE |
| Already plain text `'1'` | 1 | 0 | 1 | 0 |

For each successful selected invocation also count one private request/reply, one PHP PDO metadata probe plus file checks, one Rust identity comparison, and two transaction controls, `BEGIN IMMEDIATE` and `COMMIT`. Stock has zero added probes, exchanges and explicit settings transaction controls for these ordinary shapes. Count lock failures and rollback only when reached. PHP authority, Activity and any realtime lookup are separate from the table. These are source-derived and proposed counts.

R3 renders 21 numbered panels. The ordinary selected insert and repeat each visit 14 distinct panels through the public response, up from six in R2. Steps 6–9 expose the file qualification, one exchange, pre-SQL comparison and selected read. Steps 10–15 show the possible row outcomes and how the acknowledgment depends on commit. Configured notice delivery adds one panel.

## Response, Activity and the ordinary comparison

After a matched acknowledgment PHP returns HTTP 200 with `data` equal to `{"name":"documents","enabled":true}` and `meta.request_id` matching `X-Orbit-Request-Id`. The ordinary POST Activity records its running insert and terminal success or failure update with the stock caller and target resolution. The `extension:enable` slug is not a target Node lookup in that resolver. Documents emits zero extension-specific notices, durable Operations, signed orders, worker starts or runtime Swamp calls. The ordinary Activity created and changed notice preparation, realtime lookup and configured after-response Reverb delivery stay with PHP. Other providers keep their existing hook effects and notices. [Controller](../../../../apps/gateway/app/Http/Controllers/Api/ExtensionsController.php) · [Activity](../../../../apps/gateway/app/Http/Middleware/RecordCommandActivity.php) · [Target resolver](../../../../apps/gateway/app/Infrastructure/Activity/CommandActivityTargetResolver.php) · [Notices](../../../../apps/gateway/app/Domain/Activity/ActivityBroadcaster.php)

Keep one matched disposable WireGuard comparison with an ordinary `orbit extension:enable documents --json` from an authorized peer per backend, starting with the setting absent, as after stock Disable. Include one ordinary successful repeat on each same fixture at a later fixed UTC second. Record the initial sequence position and the effective opened database identity outside the write timing. Match the first insert's ID, text storage type, exact string, clear protection flag and both timestamps at the first fixture second. Match the repeat's retained row, timestamps and sequence at the second fixture second. Control the normal PHP and Rust clocks for the fixture at the insert and changed-save point. Compare status, body and request-ID header at HTTP separately from CLI stdout and exit. On success the CLI clears its process-local discovery result, makes zero discovery requests through that reset, writes JSON containing only `name` and `enabled`, and exits zero. [Enable CLI](../../../../apps/cli/app/Commands/Extension/EnableExtensionCommand.php) · [Discovery reset](../../../../apps/cli/app/Services/Extensions/GatewayExtensionState.php)

After each write and repeat, capture the row snapshot for the comparison outside timing. Perform the existing independent List readback once per leg after the repeat, through the ordinary `GET /api/v1/extensions` using the stock List path in both fixtures. Confirm `data.documents=true` and account for the List reads separately. Retain the five-provider catalog, unchanged unrelated rows, Activity and notices, and zero product dispatch. The existing comparison includes the absent insert and ordinary repeat. The off-row, protected-row, identity rejection and ambiguous-exchange branches remain source and design requirements. [List readback contract](list-r3.md) · [List SDK request](../../../../packages/php-sdk/src/Requests/Extensions/ListExtensionsRequest.php)

## Exact source pins

The stock paths below match both `1cb521c36259c51b1402d4e42b0bc3e070b19b23` and `12e31ef8ce39ace868fe9f44cd52f7fceba54c3a`. The List implementation pins resolve at `69617b90b7971a96de9d53e621a4868809f31460`. That release wires the List selector into controller blob `e8c7f128d8caee031b1ca27fb911303583f9c49c`, with the same Enable action call and projection. The shared private ingress also resolves at `14c3cb29ca0b9101d8733bc1a7384fc4470b145e`.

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
| `26b2ab3fa17e4b8eb8847e7d823588d375d568ec` | `apps/gateway/app/Http/Middleware/EnsureRequestId.php` |
| `a50b7631a54074fc6e5dbf17bbc3acf7ece0de42` | `apps/gateway/app/Http/Middleware/RequireActiveWireGuardPeer.php` |
| `373804d2c929db6ab5d784bf02a4fc04a3d10d30` | `apps/gateway/app/Http/Middleware/RequireNodeAccess.php` |
| `a62ea5ce1f08493062127134ac98b05975004170` | `apps/gateway/app/Http/Authorization/ServingNodeResolver.php` |
| `080f33a1c44ac6a786a41fece5987b3f4ca163b2` | `apps/gateway/app/Domain/Nodes/NodeAccessAuthorizer.php` |
| `82983984f965e270b68c8c6c309e397739b26ffd` | `apps/gateway/app/Domain/Activity/ActivityBroadcastObserver.php` |
| `a65f0ccf5d705bd942c462b9465b5f48ee4f8eae` | `apps/gateway/app/Domain/Activity/ActivityBroadcaster.php` |
| `bd2561ec48e1ba3d1a9f3804a1aaf0bbf51ad01d` | `apps/gateway/app/Infrastructure/Activity/CommandActivityTargetResolver.php` |
| `13f35e74e8bd206363d9c4ef074156e643eb03a3` | `apps/gateway/app/Domain/Extensions/Extension.php` |
| `e23de53424be9224ccdf332dbb44b6dd00ab41db` | `apps/gateway/app/Actions/Extensions/DisableExtensionAction.php` |
| `46ce258d3926b13793d6300a9a6a256c1c5277f6` | `apps/gateway/app/Models/Setting.php` |
| `12dfee962f8a9fb39b622729a86a47295618c3be` | `apps/gateway/app/Domain/Settings/SettingScope.php` |
| `c6c805000425d15c569184876b0fe53ac53ffe4d` | `apps/gateway/app/Domain/Settings/SettingScopeType.php` |
| `cf29f580daa48a7ebb721a860200fd5da702e79d` | `apps/gateway/app/Domain/Settings/SettingValueProtection.php` |
| `d5c5c368689132b9dc2e5c1bfd6baeebedf12bde` | `apps/gateway/bootstrap/app.php` |
| `fd830cf9de5e103b22fdd831f30a6053df925440` | `apps/gateway/config/app.php` |
| `e8e831eeaee1da5d8aec9291fcb1b953abb687f5` | `apps/gateway/config/database.php` |
| `4eebddd7fb980430dbad87f1e5d56dc450292372` | `apps/gateway/database/migrations/2026_12_03_000000_allow_cold_recipe_image_rebuilds.php` |
| `96b371bdba731d8f4192dd43984a08cbdebadd17` | `apps/gateway/composer.lock` |
| `f9f14d48637bae5cabe9f69adc1531472337ed57` | `apps/cli/app/Commands/Extension/EnableExtensionCommand.php` |
| `dbdc23e3c400d10bb99906677d1c3d3576926ac7` | `apps/cli/app/Services/Extensions/GatewayExtensionState.php` |
| `004fcdd5fedd40aae8038b735ed33a0adcfa9e0b` | `packages/php-sdk/src/Requests/Extensions/EnableExtensionRequest.php` |
| `e2c7dfecc6fcbb6cd966726007d8c1cf4fcdb995` | `packages/php-sdk/src/Requests/Extensions/SetExtensionRequest.php` |
| `bbf667de3785d11ca56ec14cc2fc8d9d908c22b6` | `packages/php-sdk/src/Requests/Extensions/ListExtensionsRequest.php` |
| `59448bb47b649409c5ef1aac68f11820c6652338` | `packages/php-sdk/src/Responses/Extensions/ExtensionResponse.php` |
| `f4200ba503652598e39789ab7f8ba95807380ea2` | `apps/gateway/app/Infrastructure/Extensions/RustExtensionList.php` |
| `e61411855bf572246e00d34d349c9dbb58e6201d` | `spikes/laravel-rust-queue/src/extension_read.rs` |
| `24edac83e0e555383cd3c5072b6a901afebfe78b` | `spikes/laravel-rust-queue/src/main.rs` |
| `daaf42ac97d971d172cbfdba54fe2ca162e5d985` | `spikes/laravel-rust-queue/src/firewall_ingress.rs` |

### Installed Laravel framework

Both PHP sources lock Laravel `v13.44.1` at `8a8c4a84852869e13190d89f9da873cd9a70f14c`. The installed framework reports the same package reference. These files supply the statement grammar, PDO read and write handles, dirty check, and timestamp behavior.

| SHA-256 | Path relative to Illuminate/Database |
| --- | --- |
| `fd227cbfe507575d339e3ddd93f2fe51c6dd9d1b7e0ca73e9a19caffe2287faa` | `Eloquent/Builder.php` |
| `6cc643f12225f160a2005735cb33a33ac248d6834cd396ae99cfd4d1e2b2d4b2` | `Eloquent/Model.php` |
| `25ec1bf4a0be4595f82064e534fd42fdaa62013ef6ce5a79d5a136304f44aa7a` | `Eloquent/Concerns/HasTimestamps.php` |
| `eb90bf3cde32e5ccea0755f469b02e8a1ccf871f229a92a1cc58038f02b0c971` | `Eloquent/Concerns/HasAttributes.php` |
| `8e3418e3944fdb86165d85a97ec5e611a7c1473add47705124ae4132d96411a3` | `Query/Builder.php` |
| `f5b0f64f8cfdd047692115a457ab81c4629787fe6c9eb3f61eefb615ca89e245` | `Query/Grammars/Grammar.php` |
| `0f06401f537f132b6b0fbb3ddfc661c88da8a72e6f48bd468c96d849b2ae60e0` | `Query/Processors/Processor.php` |
| `d8a8e9148d0bd53fc0cd321d378687196120869970ba8c635678109c1456e98c` | `Grammar.php` |
| `ea3e6fc85c67d289caa25bfde3bb324d6809f30f38f51098178c3d28de5a945a` | `Connection.php` |
| `afb5f1bd9ffb399da5194d3d870514344bfe28bbfc5d4bac633c8a51e14bddee` | `SQLiteConnection.php` |
