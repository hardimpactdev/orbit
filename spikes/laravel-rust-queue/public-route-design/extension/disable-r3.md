# Documents Extension Disable R3

Draft for Beast 4225. The synchronous public `POST /api/v1/extensions/documents/disable` stays outside the 132 durable calls. R3 follows decision `39646185be1f6f6f1a8f940e18b93b58f75564dd` and review blob `cf84d1a5cfd4080c1ac3dca7279b8d205377c32e` at `spikes/laravel-rust-queue/extension-disable-r2-parent-review.md`. R2 is preserved at `e7bb166730fee1ae6106e097ffd3e627597ec8af`, chart blob `4acd4c136f1ea3c5868ef1a3bdc31e7df88fba54` and brief blob `2a66a8dc4abc75f733e61553fc55e629694121ec`. [R3 chart](disable-r3.mmd) · [R2 chart](disable.mmd) · [R2 brief](disable.md) · [CLI contract](../../../../docs/cli/extension/disable.mdx)

## Public admission and stock deletion

PHP assigns the request ID, resolves the active WireGuard peer from `REMOTE_ADDR` and applies `RequireNodeAccess` with `ServingNode::Gateway`. The controller validates the slug against the running registry and the action resolves the provider. Keep stock access and validation responses. The action calls `ExtensionDependencies::assertNotRequired` before deleting. That check scans the registered providers, tests exact membership in each declared dependency list, and calls `ExtensionStore::enabled` only on a match. It stops at the first enabled dependent with HTTP 409, `extension.required` and `required_by`. [Route](../../../../apps/gateway/routes/api/extension.php) · [Controller](../../../../apps/gateway/app/Http/Controllers/Api/ExtensionsController.php) · [Dependency check](../../../../apps/gateway/app/Domain/Extensions/ExtensionDependencies.php)

The pinned catalog registers Tasks, ai-router, Documents, Vault and Conn. Tasks declares ai-router and the others inherit empty dependency lists. Documents therefore reaches zero dependent settings SELECTs. The action uses zero reads of the switch being removed. Documents inherits the empty `disable()` from `ExtensionServiceProvider`. Select only the ordinary Documents POST with this pinned provider and catalog on the qualified SQLite setup below. The selector off state and the other providers keep their normal PHP path. Stock runs the disable hook after the delete, so a hook error leaves the switch off. Tasks stages its own notice in its stock hook, after deletion. [Provider manifest](../../../../apps/gateway/bootstrap/providers.php) · [Defaults](../../../../apps/gateway/app/Providers/ExtensionServiceProvider.php) · [Tasks hook](../../../../apps/gateway/app/Providers/TasksServiceProvider.php) · [Disable action](../../../../apps/gateway/app/Actions/Extensions/DisableExtensionAction.php)

`ExtensionStore::set(false)` resolves the registered slug and calls `SettingRepository::delete`. It uses `toBase()->delete()` and binds `['gateway', 0, 'extension.documents.enabled']`. The stock SQLite grammar emits one statement.

```sql
delete from "settings" where "scope_type" = ? and "scope_id" = ? and "key" = ?
```

The three fields use the stock unique index. Laravel executes through the write PDO and reads `rowCount()` from that statement. The repository converts the count to a boolean and the store discards it. A present row and an already absent key both proceed to the PHP hook. This identity-only delete needs no value or protection check, model hydration, decryption, timestamp update or sequence change. An ordinary repeat still sends one DELETE. [Store](../../../../apps/gateway/app/Domain/Extensions/ExtensionStore.php) · [Repository](../../../../apps/gateway/app/Domain/Settings/SettingRepository.php) · [Settings schema](../../../../apps/gateway/database/migrations/2026_12_03_000000_allow_cold_recipe_image_rebuilds.php)

## Shared writable binding and one completed DELETE

Use the common writable binding **design** in Enable R3 commit `762939e60c59c2f3e7b82127e2708c3a5d9734a3`, chart blob `e2077e7234ed0a4a1d7489f156e695c2418cceb3` and brief blob `f7e79c57f375ae493435373f55bd5dfa87e72564`. Enable R3 awaits its individual decision. The implemented precedent at `69617b90b7971a96de9d53e621a4868809f31460` supplies the Unix ingress and the retained **read-only** Extension List handle. The proposed common writer can qualify and retain one writable binding while keeping admission and acknowledgments specific to each command. [Enable R3](enable-r3.md) · [Implemented List PHP adapter](../../../../apps/gateway/app/Infrastructure/Extensions/RustExtensionList.php) · [Implemented List reader](../../src/extension_read.rs) · [Unix ingress](../../src/firewall_ingress.rs)

After the dependency check, use the effective SQLite **write PDO used by `Setting`** on the ordinary single connection, with no read split. Run one `PRAGMA database_list` directly on that PDO and take its `main` entry. Require the existing canonical regular file to match the effective configuration and release device/inode pin. Correlate that file with a PHP open descriptor under the fixed-file lifecycle. The PDO probe ties the main filename to the actual connection. The descriptor check ties the fixed file to its opened identity. Count the PDO metadata statement and filesystem checks apart from settings SQL. [Shared PHP qualification](enable-r3.md#qualify-the-file-used-by-both-connections) · [Gateway SQLite configuration](../../../../apps/gateway/config/database.php)

At setup, open the existing file with the Rust named `gateway` connection with writing allowed and creation disabled. On the actual handle check the `main` filename, `sqlite3_db_readonly(main) == 0`, and successful Unix VFS `SQLITE_FCNTL_HAS_MOVED` with a zero moved flag. Correlate the open descriptor and recheck the device/inode pin, then retain that exact handle under serialized access. Use the qualified WAL configuration and 5,000 ms busy timeout from Enable R3. Keep the file fixed for both processes, with selection disabled and both sides drained and reopened on a replacement or retained-handle loss. Startup open and handle qualification are setup. [Shared Rust qualification](enable-r3.md#qualify-the-file-used-by-both-connections) · [List handle precedent](../../src/extension_read.rs)

Use the owner-only `firewall_ingress::serve` transport with original-peer forwarding, a `0700` directory, a `0600` socket and trusted `PhpIngress`. Mount the typed `POST /api/v1/private/extensions/documents/disable` only on the private writer listener. PHP sends its derived file device and inode, authenticated peer and request ID in one exchange. The command fixes the setting identity. Compare the trusted pin against the retained handle's pin in memory before settings SQL. PHP-side qualification failure reaches zero exchanges and settings statements. A writer identity mismatch returns a typed error over one exchange, with zero settings statements. [Ingress](../../src/firewall_ingress.rs) · [List design](list-r3.md)

Hold exclusive use of the retained handle across the statement and its completion. Require an idle autocommit connection with zero active transactions or unfinished statements, including any from shared Enable work. Run one non-returning statement on that qualified main file.

```sql
DELETE FROM main.settings WHERE scope_type = ? AND scope_id = ? AND key = ?
```

Await SQLx `execute` through the end of its result stream. The SQLite worker maps `SQLITE_DONE` to a completed result and reads the affected count from SQLite. Successful completion on this idle autocommit handle settles the implicit transaction. This path has zero switch pre-reads, settings SELECTs, separate count statements, explicit transaction commands and second mutations. Include statement and implicit-commit failures in the selected error path. [SQLite implicit transactions](https://www.sqlite.org/lang_transaction.html#implicit_versus_explicit_transactions)

## Acknowledgment, hook and public response

Return a typed `deleted` acknowledgment for one affected row or `already_absent` for zero, with the matching request ID and only after successful implicit commit. PHP runs the disable hook after receiving and validating either outcome. A failed, lost, invalid or ambiguous response fails through PHP's ordinary selected error envelope, with failed Activity and zero hook invocations for that request. A later observation of absence establishes the current value alone. The next ordinary invocation starts at normal admission and can successfully delete zero rows and then run the hook. [Disable action](../../../../apps/gateway/app/Actions/Extensions/DisableExtensionAction.php) · [Controller](../../../../apps/gateway/app/Http/Controllers/Api/ExtensionsController.php)

PHP returns HTTP 200 after deletion and hook success, with `data` equal to `{"name":"documents","enabled":false}` and `meta.request_id` matching `X-Orbit-Request-Id`. Preserve the normal POST Activity running insert and terminal success or failure update. Keep the ordinary caller and target resolution. This slug reaches no target Node lookup in the Activity resolver. Account separately for local Activity notice preparation, realtime discovery and configured after-response Reverb delivery. Documents stages zero extension-specific notices and dispatches zero durable Operations, signed orders, queued work or runtime Swamp calls. [Activity](../../../../apps/gateway/app/Http/Middleware/RecordCommandActivity.php) · [Target resolver](../../../../apps/gateway/app/Infrastructure/Activity/CommandActivityTargetResolver.php) · [Notices](../../../../apps/gateway/app/Domain/Activity/ActivityBroadcaster.php)

## Counts and the ordinary comparison

| Work per successful ordinary Disable or repeat | Stock PHP | Selected writer |
| --- | ---: | ---: |
| Dependent and target settings SELECTs for Documents | 0 | 0 |
| Settings DELETE statements | 1 | 1 |
| Affected rows, first call / repeat | 1 / 0 | 1 / 0 |
| Explicit settings transaction commands | 0 | 0 |
| PDO metadata probe plus path and descriptor checks | 0 | 1 probe plus file checks |
| In-memory writer identity comparisons | 0 | 1 |
| Private request/reply exchanges | 0 | 1 |

The counts are source-derived and proposed. Authority and POST Activity SQL and notices are outside the settings and transport counts. R3 renders 20 numbered panels. The ordinary selected path visits 13 distinct panels through the public response, up from six in R2. Steps 6–11 expose file qualification, the single exchange and completed delete. Step 14 gates the stock PHP hook on success. Configured notice delivery adds one panel.

Retain the existing ordinary comparison with one authorized `orbit extension:disable documents --json` per backend starting from one plain enabled row on each equivalent disposable WireGuard fixture. Include one ordinary successful repeat on the same fixtures. Observe affected counts at the PDO and SQLx boundaries and verify PHP hook entry follows successful completion. Measure the actual opened database identities outside action timing. Compare status, body and request-ID header at HTTP separately from CLI output and exit. On success the CLI clears its process-local discovery result, issues zero discovery GETs through that reset, writes JSON containing only `name` and `enabled`, and exits zero. [Disable CLI](../../../../apps/cli/app/Commands/Extension/DisableExtensionCommand.php) · [SDK request](../../../../packages/php-sdk/src/Requests/Extensions/DisableExtensionRequest.php) · [Discovery reset](../../../../apps/cli/app/Services/Extensions/GatewayExtensionState.php)

Take the settings and sequence snapshots outside action timing. Check the exact switch absence after the first call and repeat, unchanged unrelated rows and sequence, the ordinary Activity, and zero product dispatch. After the repeat, run the existing independent `GET /api/v1/extensions` once per leg on the stock List path and require `data.documents=false`. Keep that readback and its reads out of Disable accounting. The comparison covers the original present-row deletion and ordinary repeat. [List readback contract](list-r3.md) · [List SDK request](../../../../packages/php-sdk/src/Requests/Extensions/ListExtensionsRequest.php)

## Exact source pins

The stock paths below match both `1cb521c36259c51b1402d4e42b0bc3e070b19b23` and `12e31ef8ce39ace868fe9f44cd52f7fceba54c3a`. The List implementation pins resolve at `69617b90b7971a96de9d53e621a4868809f31460`. Its wired controller blob `e8c7f128d8caee031b1ca27fb911303583f9c49c` has the same Disable method and slug validation. The Unix ingress also resolves at `14c3cb29ca0b9101d8733bc1a7384fc4470b145e`.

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
| `aeaed2e27606d09b0f7e8118f99f1acf1f7d9534` | `apps/gateway/app/Domain/Extensions/ExtensionRegistry.php` |
| `26b2ab3fa17e4b8eb8847e7d823588d375d568ec` | `apps/gateway/app/Http/Middleware/EnsureRequestId.php` |
| `a50b7631a54074fc6e5dbf17bbc3acf7ece0de42` | `apps/gateway/app/Http/Middleware/RequireActiveWireGuardPeer.php` |
| `373804d2c929db6ab5d784bf02a4fc04a3d10d30` | `apps/gateway/app/Http/Middleware/RequireNodeAccess.php` |
| `a62ea5ce1f08493062127134ac98b05975004170` | `apps/gateway/app/Http/Authorization/ServingNodeResolver.php` |
| `080f33a1c44ac6a786a41fece5987b3f4ca163b2` | `apps/gateway/app/Domain/Nodes/NodeAccessAuthorizer.php` |
| `82983984f965e270b68c8c6c309e397739b26ffd` | `apps/gateway/app/Domain/Activity/ActivityBroadcastObserver.php` |
| `a65f0ccf5d705bd942c462b9465b5f48ee4f8eae` | `apps/gateway/app/Domain/Activity/ActivityBroadcaster.php` |
| `bd2561ec48e1ba3d1a9f3804a1aaf0bbf51ad01d` | `apps/gateway/app/Infrastructure/Activity/CommandActivityTargetResolver.php` |
| `13f35e74e8bd206363d9c4ef074156e643eb03a3` | `apps/gateway/app/Domain/Extensions/Extension.php` |
| `46ce258d3926b13793d6300a9a6a256c1c5277f6` | `apps/gateway/app/Models/Setting.php` |
| `12dfee962f8a9fb39b622729a86a47295618c3be` | `apps/gateway/app/Domain/Settings/SettingScope.php` |
| `c6c805000425d15c569184876b0fe53ac53ffe4d` | `apps/gateway/app/Domain/Settings/SettingScopeType.php` |
| `d5c5c368689132b9dc2e5c1bfd6baeebedf12bde` | `apps/gateway/bootstrap/app.php` |
| `e8e831eeaee1da5d8aec9291fcb1b953abb687f5` | `apps/gateway/config/database.php` |
| `4eebddd7fb980430dbad87f1e5d56dc450292372` | `apps/gateway/database/migrations/2026_12_03_000000_allow_cold_recipe_image_rebuilds.php` |
| `96b371bdba731d8f4192dd43984a08cbdebadd17` | `apps/gateway/composer.lock` |
| `dbdc23e3c400d10bb99906677d1c3d3576926ac7` | `apps/cli/app/Services/Extensions/GatewayExtensionState.php` |
| `e2c7dfecc6fcbb6cd966726007d8c1cf4fcdb995` | `packages/php-sdk/src/Requests/Extensions/SetExtensionRequest.php` |
| `bbf667de3785d11ca56ec14cc2fc8d9d908c22b6` | `packages/php-sdk/src/Requests/Extensions/ListExtensionsRequest.php` |
| `59448bb47b649409c5ef1aac68f11820c6652338` | `packages/php-sdk/src/Responses/Extensions/ExtensionResponse.php` |
| `336802bbd28e459a1381f97333080a79cb4f27c5` | `apps/gateway/extensions/ai-router/src/AiRouterServiceProvider.php` |
| `f75535e36f788b8e43f7ff4a442fc8edd7cb778e` | `apps/gateway/extensions/vault/src/VaultServiceProvider.php` |
| `33f0ebe46a1038dcd13eb9f53021b59232c75f93` | `apps/gateway/extensions/conn/src/ConnServiceProvider.php` |
| `94d5ff105a6f6d35848bc28a572a33332741026f` | `apps/cli/app/Commands/Extension/DisableExtensionCommand.php` |
| `04d078e25f119e73fd25fed57b500915cb19a7b1` | `packages/php-sdk/src/Requests/Extensions/DisableExtensionRequest.php` |
| `f4200ba503652598e39789ab7f8ba95807380ea2` | `apps/gateway/app/Infrastructure/Extensions/RustExtensionList.php` |
| `e61411855bf572246e00d34d349c9dbb58e6201d` | `spikes/laravel-rust-queue/src/extension_read.rs` |
| `24edac83e0e555383cd3c5072b6a901afebfe78b` | `spikes/laravel-rust-queue/src/main.rs` |
| `daaf42ac97d971d172cbfdba54fe2ca162e5d985` | `spikes/laravel-rust-queue/src/firewall_ingress.rs` |
| `3bc11f047e7d1036b65aeb624550c2f529b256eb` | `spikes/laravel-rust-queue/Cargo.lock` |

### Installed runtime sources

The stock PHP lock and installed framework resolve Laravel `v13.44.1` at `8a8c4a84852869e13190d89f9da873cd9a70f14c`. The List release lock supplies SQLx `0.9.1` and `libsqlite3-sys 0.40.0`. These hashes pin the inspected PDO, execution and implicit-commit sources.

| SHA-256 | Laravel path relative to Illuminate/Database |
| --- | --- |
| `fd227cbfe507575d339e3ddd93f2fe51c6dd9d1b7e0ca73e9a19caffe2287faa` | `Eloquent/Builder.php` |
| `8e3418e3944fdb86165d85a97ec5e611a7c1473add47705124ae4132d96411a3` | `Query/Builder.php` |
| `f5b0f64f8cfdd047692115a457ab81c4629787fe6c9eb3f61eefb615ca89e245` | `Query/Grammars/Grammar.php` |
| `578b43790fef1197c09e5f400a985c9805a6bc064f7490c7d6d7d406dd54543d` | `Query/Grammars/SQLiteGrammar.php` |
| `ea3e6fc85c67d289caa25bfde3bb324d6809f30f38f51098178c3d28de5a945a` | `Connection.php` |
| `afb5f1bd9ffb399da5194d3d870514344bfe28bbfc5d4bac633c8a51e14bddee` | `SQLiteConnection.php` |

| SHA-256 | Path relative to the Cargo registry source directory |
| --- | --- |
| `bd4427048da65cb279cfa900173a1d40b9d9154c049467f9f511cac63a05a651` | `sqlx-core-0.9.1/src/executor.rs` |
| `481d05b7e92026e0bc8c0cd416d0c6165a82d94df10e0e3ac8e0fa1140386664` | `sqlx-core-0.9.1/src/query.rs` |
| `290451e396a8337eb8d850757537b8830d834790e386ed9f3887c8257a567e08` | `sqlx-sqlite-0.9.1/src/connection/executor.rs` |
| `81e78a251f03a3b3f066ec800ce41af271fe24fdab35b40937610af8952a1d12` | `sqlx-sqlite-0.9.1/src/connection/execute.rs` |
| `ac0aae983e6ecc2a7aa1d804e0ab81378149778d6809fea88e66451c4790822a` | `sqlx-sqlite-0.9.1/src/connection/worker.rs` |
| `00ff0499fcf68914c80d789c4d653c80111c0b32ac8fcd0d842239b93e66065c` | `sqlx-sqlite-0.9.1/src/statement/handle.rs` |
| `9cff47b8f77ea6502d1e965e07574a756807b34c01144865a00236151f26d1c5` | `sqlx-sqlite-0.9.1/src/query_result.rs` |
| `0c657666d819f261cc4007526ad57e1669de9949df7a8ea847aa284a2bf0ee52` | `libsqlite3-sys-0.40.0/sqlite3/sqlite3.c` |
