# GitHub App Destroy R3

`DELETE /api/v1/github/app` removes local custody of a valid registered App and returns its former public identity. R3 keeps admission and the response in PHP and proposes one guarded SQLite deletion through a private Rust writer. This synchronous public route is outside the 132 durable calls. [Annotated chart](app-destroy-r3.mmd) · [Preserved R2](app-destroy.md)

## PHP confirmation, authority and credential admission

The CLI asks for confirmation before resolving the Gateway connector and sending DELETE. The ordinary comparison uses `orbit github:app:destroy --yes --json`. A declined prompt stops with `input.cancelled`. JSON and noninteractive invocations without `--yes` stop with `input.confirmation_required`. PHP assigns the request ID, starts ordinary DELETE Activity, resolves the active WireGuard peer from `REMOTE_ADDR` through `RequireActiveWireGuardPeer`, then applies `RequireNodeAccess` with `ServingNode::Gateway`. [CLI](../../../../apps/cli/app/Commands/GitHub/DestroyGitHubAppCommand.php) · [SDK request](../../../../packages/php-sdk/src/Requests/GitHub/DestroyGitHubAppRequest.php) · [Route](../../../../apps/gateway/routes/api/github.php) · [Controller](../../../../apps/gateway/app/Http/Controllers/Api/GitHubAppController.php)

Destroy gets and decodes `github.app` before getting `github.app.private_key`. A null metadata decode still reaches the key read. Each get selects the exact key under `scope_type = 'gateway'` and `scope_id = 0`. The stock decoder returns null for missing or null values and calls `Crypt::decryptString` for a reached non-null protected value. Ordinary metadata is plain and the key is protected, for two settings SELECTs and one key decrypt. A settings or decrypt exception exits at its stock boundary. Credential validation requires an integer ID, string identity fields and a non-null key. Missing or invalid credentials return HTTP 404 with `github.app_missing` and “The Gateway has no GitHub App.” Pending-only state takes this same refusal. Destroy reads neither the pending registration nor the observation for admission or projection. [Destroy action](../../../../apps/gateway/app/Actions/GitHub/DestroyGitHubAppAction.php) · [App store](../../../../apps/gateway/app/Domain/GitHub/GitHubAppStore.php) · [Settings repository](../../../../apps/gateway/app/Domain/Settings/SettingRepository.php)

## Select the ordinary stored shape

The candidate is a selected Destroy on a matched, disposable, single-writer Gateway with valid registered credentials, ordinary plain App metadata and the pinned SQLite settings schema. Qualify metadata from its existing PHP SELECT. The proposed Destroy-specific read uses the same keyed row query and adds SQLite `typeof(value)` and `typeof(is_secret)` projections on the eligible unsplit SQLite connection. Retain the raw protection field and storage types in PHP and reuse the stock logical decoder on the row. The key stays on the normal read. The credential object alone cannot establish that metadata was plain. [App store](../../../../apps/gateway/app/Domain/GitHub/GitHubAppStore.php) · [Setting model](../../../../apps/gateway/app/Models/Setting.php)

Require metadata stored as SQLite text with integer protection flag `0`. For PHP selection require the canonical JSON emitted by the stock `put()` field sequence, `app_id`, `slug`, `name`, `owner`, `owner_type`, `url`, with the admitted integer and five strings. Compare the stored text to the stock PHP encoding of those six fields. Run selection after normal credentials admission so it leaves decoder and key-read order intact. A valid protected or noncanonical row, an unqualified connection topology, or disabled selection uses the stock PHP transaction before any private dispatch. Reuse the credentials already read. A failed file identity probe on a selected request exits through PHP. [Credential decoding and metadata writer](../../../../apps/gateway/app/Domain/GitHub/GitHubAppStore.php) · [Documents binding design](../extension/enable-r3.md)

## Bind the opened SQLite store

Reuse the proposed writable Documents Enable and Disable binding and the implemented read-only Extension List precedent. Require the effective `Setting` write PDO to be the default Gateway SQLite connection used by the stock transaction, with no read split in the selected fixture. Run one `PRAGMA database_list` on that PDO. Match its `main` filename to the configured canonical regular file and release pin. Check the file device and inode and correlate an opened PHP descriptor under the fixed-file lifecycle. The PDO probe ties the main filename to the actual connection. The file and descriptor checks establish its pinned identity. [PHP configuration](../../../../apps/gateway/config/database.php) · [List PHP binding](../../../../apps/gateway/app/Infrastructure/Extensions/RustExtensionList.php) · [Enable R3](../extension/enable-r3.md#qualify-the-file-used-by-both-connections) · [Disable R3](../extension/disable-r3.md)

On startup the proposed writer opens the existing file with the Rust **named `gateway` SQLite connection**, writing enabled and creation disabled. Inspect its actual retained handle with `sqlite3_db_filename(main)`, `sqlite3_db_readonly(main) == 0` and successful Unix VFS `SQLITE_FCNTL_HAS_MOVED` with a zero moved flag. Correlate an open descriptor and recheck the device/inode pin. Keep the actual qualified handle, exclusive per transaction, with WAL and the qualified 5,000 ms busy timeout. Both sides hold the matched regular file fixed for their lifetimes. Disable selection, drain and reopen on replacement or retained-handle loss. Startup open and handle qualification are setup. Path metadata alone cannot identify the actual main file opened by a connection. [Implemented read-only List binding](../../src/extension_read.rs) · [Proposed writable binding](../extension/enable-r3.md#qualify-the-file-used-by-both-connections)

## One guarded set deletion

Use `firewall_ingress::serve` with original-peer forwarding, a 0700 directory and 0600 Unix socket. Independently gate a typed Destroy handler on the private writer listener and require trusted `PhpIngress`. In one exchange PHP sends the admitted integer App ID, the derived device and inode, and the admitted peer and established request ID. PHP keeps key material, ciphertext, registration material, raw rows and the former redacted identity. Compare file device and inode in memory against the retained handle's pin before any transaction or settings SQL. A Rust identity rejection makes zero settings statements and zero transaction commands. File identity binds the store. The later App ID comparison binds the admitted registration identity inside that store. [Unix ingress](../../src/firewall_ingress.rs) · [List design](../extension/list-r3.md)

After the file match, take exclusive use of the idle retained handle and start `BEGIN IMMEDIATE`. Bind `gateway`, `0` and `github.app` to the metadata SELECT. SQL filters out protected or unsupported storage classes before returning any value to Rust. Decode one returned plain metadata record with the supported six fields and exact JSON types, rejecting duplicate or extra fields. Compare the decoded signed integer App ID strictly with the admitted integer. Neither a numeric string nor a float qualifies. An absent, protected, unsupported or mismatched current row gives a typed error, rolls back the active transaction and reaches no deletion. [App admission and metadata schema](../../../../apps/gateway/app/Domain/GitHub/GitHubAppStore.php) · [Settings schema](../../../../apps/gateway/database/migrations/2026_12_03_000000_allow_cold_recipe_image_rebuilds.php)

```sql
SELECT value FROM main.settings
WHERE scope_type = ? AND scope_id = ? AND key = ?
  AND typeof(is_secret) = 'integer' AND is_secret = 0
  AND typeof(value) = 'text'
LIMIT 1
```

With a matching ID, execute one non-returning set DELETE on the same handle. Bind `gateway`, `0`, `github.app`, `github.app.private_key`, `github.app.registration` and `github.app.installations` in that order. The stock unique index covers each scope-and-key tuple. The registered fixture has the metadata and key rows. Either optional row may be absent, so two to four affected rows are ordinary. Other scopes and similarly prefixed keys stay intact. Read no key, registration or installation value. Finish the statement and `COMMIT` before acknowledging success. Stock instead calls four exact-key `toBase()->delete()` statements inside one transaction, each consuming the PDO affected count without a SELECT. The stock store discards those booleans. [Stock transaction](../../../../apps/gateway/app/Domain/GitHub/GitHubAppStore.php) · [Repository delete](../../../../apps/gateway/app/Domain/Settings/SettingRepository.php) · [Settings index](../../../../apps/gateway/database/migrations/2026_12_03_000000_allow_cold_recipe_image_rebuilds.php)

```sql
DELETE FROM main.settings
WHERE scope_type = ? AND scope_id = ? AND key IN (?, ?, ?, ?)
```

Return a typed committed acknowledgment with the matching request ID and admitted App ID only after successful commit. A known failure rolls back any active transaction. PHP treats a failure or a lost, invalid, timed-out or ambiguous reply as a selected error and records failed Activity. A handle left in an unknown state is retired. The original request gets one exchange and at most one mutation. The next ordinary invocation starts at normal credential admission and returns 404 when the App was deleted. A later read of absence describes current state.

## Public response and Activity

After stock commit or a matched acknowledgment, PHP projects the admitted former identity through the existing DTO. Return HTTP 200 with `data.status = 'registered'`, the former name, slug, App ID, owner and URL, the PHP helper's `settings_url`, empty installations, `installations_status = 'unknown'` and null `observed_at`. The helper retains the exact `organization` branch and `rawurlencode` for owner and slug as applicable. Preserve `meta.request_id` and matching `X-Orbit-Request-Id`. The CLI decodes the SDK response, writes its stock JSON including `request_id` and exits zero on success. Human output still points the owner to the GitHub settings page for separate removal. Destroy makes zero provider requests. [Public DTO](../../../../apps/gateway/app/Data/GitHub/GitHubAppData.php) · [URL helper](../../../../apps/gateway/app/Domain/GitHub/GitHubAppCredentials.php) · [Request ID](../../../../apps/gateway/app/Http/Middleware/EnsureRequestId.php) · [CLI page](../../../../docs/cli/github/app-destroy.mdx)

PHP retains the ordinary DELETE Activity running insert and terminal success or failure update. Keep caller/target handling and any configured after-response record notices. Count authority, Activity and notices separately from settings work. Destroy creates zero durable Operations, signed orders, engine deliveries or product Swamp invocations. [Activity middleware](../../../../apps/gateway/app/Http/Middleware/RecordCommandActivity.php) · [Activity target resolution](../../../../apps/gateway/app/Infrastructure/Activity/CommandActivityTargetResolver.php) · [Record broadcaster](../../../../apps/gateway/app/Domain/Broadcasting/RecordEventBroadcaster.php)

## Counts, comparison and rollout scope

| Work per successful ordinary registered action | Stock PHP source | Proposed guarded writer |
| --- | ---: | ---: |
| App settings SELECTs | 2 PHP | 2 PHP + 1 writer metadata |
| Ordinary protected-key decrypts | 1 PHP | 1 PHP |
| Settings DELETE statements | 4 | 1 |
| Settings transaction controls at the connection | 2 | 2 |
| Added PHP write PDO metadata probes | 0 | 1 |
| PHP file and descriptor checks | 0 added | Required with the probe |
| In-memory writer file identity comparisons | 0 | 1 |
| Private request/reply exchanges | 0 | 1 |

The pinned PHP runtime uses `BEGIN IMMEDIATE TRANSACTION` and PDO commit. Rust uses `BEGIN IMMEDIATE` and `COMMIT`. Count rollback separately only where reached. The metadata type projections add no SQL round trip. The PDO identity probe is outside the settings reads. The table excludes startup handle qualification, authority, Activity and readback. The 14 numbered panels describe the design. These are source-derived and proposed counts, with measurements withheld.

Retain the one matched synthetic WireGuard comparison through the normal authorized Gateway path. Use exactly one successful `orbit github:app:destroy --yes --json` per backend on equivalent disposable registered settings, with the qualified SQLite file and a single writer in each leg. Seed all four App rows and an unrelated sentinel. Qualify the opened database identities and take before and after settings snapshots outside action timing. Compare HTTP status, full former result, header/body request-ID agreement, CLI JSON and exit, ordinary DELETE Activity and the measured SELECTs, decrypts, deletions, transaction commands, identity work and private exchange. Check all four rows are absent, the sentinel is unchanged, and provider traffic and product dispatch are zero. Independently run stock Show once per leg and require its 404. Count that GET, its registration lookup and its Activity outside Destroy. Verify fixture cleanup. The ordinary Destroy retry behavior is source-derived. [R2 comparison](app-destroy.md) · [Stock Show action](../../../../apps/gateway/app/Actions/GitHub/ShowGitHubAppAction.php)

A different current App ID fails the guard. The same ID can be registered again with new custody. A shared-writer rollout would need coherent admission and an enforceable registration generation or equivalent across all writers. Callback consumes registration in one write phase, exchanges its code outside it, and saves credentials in a later write phase. Install checks credentials before writing pending registration, and Sync checks the App ID before saving the observation. Locking this Destroy transaction leaves those check-to-write gaps. These three routes keep their current behavior. The proposed comparison qualifies only the stable single-writer fixture. [Callback](../../../../apps/gateway/app/Actions/GitHub/CompleteGitHubAppRegistrationAction.php) · [Install](../../../../apps/gateway/app/Actions/GitHub/InstallGitHubAppAction.php) · [Sync](../../../../apps/gateway/app/Actions/GitHub/SyncGitHubAppAction.php)

## Exact source pins

Parent decision `eae9a6a1d626d85e81557ccbf053ade152969afc` pins review blob `545d875815139e86f8e0af5297b6a5e6c2ad6734` at `spikes/laravel-rust-queue/github-app-destroy-r2-parent-review.md`. Destroy R2 commit `77a3fbc7082bf3a710b9b370e40a13c010737134` pins chart `dc51fd8fc4c37562dc67a7f7c5b0ce538da83576` and brief `58948c92d49a5d2277c32596d27c8c5d703c40ab`. The proposed writer design reuses Enable R3 `762939e60c59c2f3e7b82127e2708c3a5d9734a3` and Disable R3 `207a83324cb6a7cd85195911ed0c1fb5cd9d1b14`. [R2 chart](app-destroy.mmd) · [R2 brief](app-destroy.md)

These blobs match stock `1cb521c36259c51b1402d4e42b0bc3e070b19b23` and matched PHP source `12e31ef8ce39ace868fe9f44cd52f7fceba54c3a`.

| Blob | Path |
| --- | --- |
| `67bd07e2c7a57ac3499978f34bd00401cbc22251` | `apps/gateway/routes/api/github.php` |
| `f06222cffb04c1b16ae30f4ace58651b519d4d25` | `apps/gateway/app/Http/Controllers/Api/GitHubAppController.php` |
| `d100f785c87295c2143a67ead0104659a9c1b604` | `apps/gateway/app/Actions/GitHub/DestroyGitHubAppAction.php` |
| `d2f2406c970c5e82da888fc1298ce5c2bc7d63d3` | `apps/gateway/app/Actions/GitHub/CompleteGitHubAppRegistrationAction.php` |
| `0bcf031538a21395dbd0c20973d4530d98f5a4bf` | `apps/gateway/app/Domain/GitHub/GitHubAppStore.php` |
| `ed05bcd30d8e8ca55f6edfd35a5126850c0c9c37` | `apps/gateway/app/Domain/GitHub/GitHubAppCredentials.php` |
| `ca769badab251211136992c455f697d08745d062` | `apps/gateway/app/Domain/Settings/SettingRepository.php` |
| `e3f0f479c42605528650918dc58b7773d786f7ba` | `apps/gateway/app/Data/GitHub/GitHubAppData.php` |
| `63078145da799ca5f44209b00f69dbb5df4822f6` | `apps/cli/app/Commands/GitHub/DestroyGitHubAppCommand.php` |
| `af6dae2ed5f715ab502044f72a4d628e69d2baba` | `docs/cli/github/app-destroy.mdx` |
| `5cea647e64fa611aa7fb78463ba374b4fe54b4cc` | `docs/reference/github-app.md` |
| `46ce258d3926b13793d6300a9a6a256c1c5277f6` | `apps/gateway/app/Models/Setting.php` |
| `a964990a1bb2484b259c55bb081fd94a8c64020a` | `apps/gateway/app/Http/Middleware/RecordCommandActivity.php` |
| `3f5a6d5c9db71e0a04d4b7fe7d78fce1e831624f` | `apps/cli/app/Commands/GatewayCommand.php` |
| `b9688fec699236496d17bcecf6071ca0d1154d77` | `packages/php-sdk/src/Requests/GitHub/DestroyGitHubAppRequest.php` |
| `0e98e62800a7bff9fc5bfdd8ce1b475af1c1409b` | `packages/php-sdk/src/Responses/GitHub/GitHubAppResponse.php` |
| `8d6ad4b4db74009f44728d017e300455cf1d2dd1` | `apps/gateway/app/Actions/GitHub/ShowGitHubAppAction.php` |
| `f5bcb14e009f79a0e9059b0efc6bc4e1632d3a1e` | `apps/gateway/app/Actions/GitHub/InstallGitHubAppAction.php` |
| `3ae4844157a39785f56fa4491312c19eb8a19d5a` | `apps/gateway/app/Actions/GitHub/SyncGitHubAppAction.php` |
| `12dfee962f8a9fb39b622729a86a47295618c3be` | `apps/gateway/app/Domain/Settings/SettingScope.php` |
| `c6c805000425d15c569184876b0fe53ac53ffe4d` | `apps/gateway/app/Domain/Settings/SettingScopeType.php` |
| `8f1e4af9c4a53b480d63e60910e04a8ce62a2964` | `apps/gateway/app/Domain/Shared/ResourceOperationException.php` |
| `1c82c37d3098eb05d6e69e869eb8447abee832f5` | `apps/gateway/app/Http/Responses/ApiErrorResponse.php` |
| `26b2ab3fa17e4b8eb8847e7d823588d375d568ec` | `apps/gateway/app/Http/Middleware/EnsureRequestId.php` |
| `a50b7631a54074fc6e5dbf17bbc3acf7ece0de42` | `apps/gateway/app/Http/Middleware/RequireActiveWireGuardPeer.php` |
| `373804d2c929db6ab5d784bf02a4fc04a3d10d30` | `apps/gateway/app/Http/Middleware/RequireNodeAccess.php` |
| `a62ea5ce1f08493062127134ac98b05975004170` | `apps/gateway/app/Http/Authorization/ServingNodeResolver.php` |
| `080f33a1c44ac6a786a41fece5987b3f4ca163b2` | `apps/gateway/app/Domain/Nodes/NodeAccessAuthorizer.php` |
| `bd2561ec48e1ba3d1a9f3804a1aaf0bbf51ad01d` | `apps/gateway/app/Infrastructure/Activity/CommandActivityTargetResolver.php` |
| `55c3a4c20024f05a1c43fd7549d36be2ba7a7a9f` | `apps/gateway/app/Models/Activity.php` |
| `82983984f965e270b68c8c6c309e397739b26ffd` | `apps/gateway/app/Domain/Activity/ActivityBroadcastObserver.php` |
| `a65f0ccf5d705bd942c462b9465b5f48ee4f8eae` | `apps/gateway/app/Domain/Activity/ActivityBroadcaster.php` |
| `71101e429e7edcc9edb3a8a9b8b4c49d2563be12` | `apps/gateway/app/Domain/Broadcasting/RecordEventBroadcaster.php` |
| `d5c5c368689132b9dc2e5c1bfd6baeebedf12bde` | `apps/gateway/bootstrap/app.php` |
| `e8e831eeaee1da5d8aec9291fcb1b953abb687f5` | `apps/gateway/config/database.php` |
| `4eebddd7fb980430dbad87f1e5d56dc450292372` | `apps/gateway/database/migrations/2026_12_03_000000_allow_cold_recipe_image_rebuilds.php` |
| `96b371bdba731d8f4192dd43984a08cbdebadd17` | `apps/gateway/composer.lock` |

| Precedent commit | Blob | Path |
| --- | --- | --- |
| `69617b90b7971a96de9d53e621a4868809f31460` | `f4200ba503652598e39789ab7f8ba95807380ea2` | `apps/gateway/app/Infrastructure/Extensions/RustExtensionList.php` |
| `69617b90b7971a96de9d53e621a4868809f31460` | `e61411855bf572246e00d34d349c9dbb58e6201d` | `spikes/laravel-rust-queue/src/extension_read.rs` |
| `69617b90b7971a96de9d53e621a4868809f31460` | `24edac83e0e555383cd3c5072b6a901afebfe78b` | `spikes/laravel-rust-queue/src/main.rs` |
| `69617b90b7971a96de9d53e621a4868809f31460` | `3bc11f047e7d1036b65aeb624550c2f529b256eb` | `spikes/laravel-rust-queue/Cargo.lock` |
| `14c3cb29ca0b9101d8733bc1a7384fc4470b145e` | `daaf42ac97d971d172cbfdba54fe2ca162e5d985` | `spikes/laravel-rust-queue/src/firewall_ingress.rs` |
| `762939e60c59c2f3e7b82127e2708c3a5d9734a3` | `f7e79c57f375ae493435373f55bd5dfa87e72564` | `spikes/laravel-rust-queue/public-route-design/extension/enable-r3.md` |
| `207a83324cb6a7cd85195911ed0c1fb5cd9d1b14` | `c2388ef9bb0a5ffc86a04bb11473cf984dfb6251` | `spikes/laravel-rust-queue/public-route-design/extension/disable-r3.md` |

Both PHP locks and the installed package metadata identify Laravel `v13.44.1` at `8a8c4a84852869e13190d89f9da873cd9a70f14c`. These hashes pin the inspected PDO and transaction code.

| SHA-256 | Laravel path relative to Illuminate/Database |
| --- | --- |
| `ea3e6fc85c67d289caa25bfde3bb324d6809f30f38f51098178c3d28de5a945a` | `Connection.php` |
| `afb5f1bd9ffb399da5194d3d870514344bfe28bbfc5d4bac633c8a51e14bddee` | `SQLiteConnection.php` |
| `86e26b84480a4210375bf5a1a6ac6168fda45db018f1b7ba36f01ccefe7770c2` | `Concerns/ManagesTransactions.php` |
