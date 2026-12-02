# GitHub App Show R3

`GET /api/v1/github/app` returns the Gateway's registered App or pending view and its stored installation observation. R3 reuses the first PHP credential result and proposes one private Rust projection for the supported successful Show shape. This synchronous public GET is outside the 132 durable calls. [Annotated chart](app-show-r3.mmd) · [Preserved R2](app-show.md)

## Candidate scope and authority

The selected route is `github:app:show` after PHP's ordinary `RequireActiveWireGuardPeer` check on `REMOTE_ADDR` and `RequireNodeAccess` with `ServingNode::Gateway`. PHP retains request-ID handling, the controller response and the Activity wrapper. GET Activity looks up the caller and starts an in-memory record before downstream handling. PHP keeps failures and sampled successes and delivers configured Activity notices after the response. Auth, Activity SQL and its sampling cache, and notices are outside the App settings and projection counts. [Route](../../../../apps/gateway/routes/api/github.php) · [Controller](../../../../apps/gateway/app/Http/Controllers/Api/GitHubAppController.php) · [Activity middleware](../../../../apps/gateway/app/Http/Middleware/RecordCommandActivity.php) · [Record broadcaster](../../../../apps/gateway/app/Domain/Broadcasting/RecordEventBroadcaster.php)

Enable the candidate for Show alone, with stable stored App, registration and observation settings and a supported redacted projection. Registered and pending success can reach the private projector. Missing App and admission failures terminate in PHP. With selection disabled, Show follows its existing PHP path. Sync, Install and Callback continue calling the shared store and `GitHubAppData::fromStore()` as before. The CLI's separate Install preflight is a Show GET. The Install POST continues to project its own result. [Show action](../../../../apps/gateway/app/Actions/GitHub/ShowGitHubAppAction.php) · [Sync action](../../../../apps/gateway/app/Actions/GitHub/SyncGitHubAppAction.php) · [Install action](../../../../apps/gateway/app/Actions/GitHub/InstallGitHubAppAction.php) · [Callback action](../../../../apps/gateway/app/Actions/GitHub/CompleteGitHubAppRegistrationAction.php)

## Ordered reads and refusals

PHP first calls the existing `credentials()`. It reads and decodes `github.app` before getting `github.app.private_key`. A missing value, malformed JSON caught by the store or non-array JSON yields a null decode and still reaches the key get. A settings or decrypt exception stops at the failing read. After both gets the helper checks for an integer App ID, string identity fields and a non-null key. PEM and provider verification belong to other paths. Record the credential object or explicit null in a request-local value. [App store](../../../../apps/gateway/app/Domain/GitHub/GitHubAppStore.php) · [Credential DTO](../../../../apps/gateway/app/Domain/GitHub/GitHubAppCredentials.php)

A null credential result alone reaches `github.app.registration`. Keep the stock decode and DTO checks for string state, name and Gateway URL, nullable string owner and integer expiry. A valid stored registration admits pending even past expiry. Register and Callback own the expiry and state check. If the registration helper also yields null, PHP returns HTTP 404 with `github.app_missing` and “The Gateway has no GitHub App. Run github:app:install.” before any observation read or private exchange. A reached registration decrypt failure still takes the ordinary PHP exception path. [Registration DTO](../../../../apps/gateway/app/Domain/GitHub/GitHubAppRegistration.php) · [Show action](../../../../apps/gateway/app/Actions/GitHub/ShowGitHubAppAction.php)

Read and decode `github.app.installations` once after successful admission. Stock then calls `credentials()` again inside `observation()` even when the observation decode yields null. It resolves freshness next and, if that succeeds, calls `credentials()` a third time before row projection. R3 uses the admitted nullable App ID for matching and the same credential result for public metadata. The first credential observation fixes the identity for the whole selected request. Under concurrent replacement or removal, legacy rereads can see a different result or fail at one of the removed reads. The remaining reads are separate statements and provide no database snapshot. The comparison qualifies stable settings for both legs. [App store](../../../../apps/gateway/app/Domain/GitHub/GitHubAppStore.php) · [Stock projection](../../../../apps/gateway/app/Data/GitHub/GitHubAppData.php)

Each reached logical get issues one uncached Eloquent SELECT with the exact key, `scope_type = 'gateway'`, `scope_id = 0` and `first()`. A missing row or null value returns null before the protection check. Only a non-null value with the row's protection flag set reaches `Crypt::decryptString`. PHP keeps that decoder on every reached get. Stock writes plain metadata and observation and protects the key and pending registration. Unusual flags on any key can change the decrypt count. Errors truncate the sequence at the point reached. [Settings repository](../../../../apps/gateway/app/Domain/Settings/SettingRepository.php) · [Scope](../../../../apps/gateway/app/Domain/Settings/SettingScope.php) · [Setting model](../../../../apps/gateway/app/Models/Setting.php)

| Stable successful reads or missing result | Stock ordered gets | R3 ordered gets | Settings SELECTs stock / R3 | Ordinary decrypts stock / R3 |
| --- | --- | --- | --- | --- |
| Registered, protected key present | App, key, observation, App, key, App, key | App, key, observation | 7 / 3 | 3 / 1 key |
| Pending, App and key absent, protected registration present | App, key, registration, observation, App, key, App, key | App, key, registration, observation | 8 / 4 | 1 / 1 registration |
| Missing, App, key and registration absent | App, key, registration | App, key, registration | 3 / 3 | 0 / 0 |

Counts use one query per logical get and describe paths that reach every listed read. PHP retains the separate metadata, key, conditional registration and observation phases. A selected canonical success adds one local exchange. The missing result and PHP-only projection add zero. These are source and design counts.

## Observation and public fields

PHP applies `($stored['app_id'] ?? null) === $admittedAppId`. For a registered App the admitted ID is an integer. A numeric string or float with the same value fails the match. For pending the admitted ID is null. A decoded observation with an absent or null ID can match and carry installations with null App fields. A numeric ID fails the pending match. A null or rejected observation yields empty installations, null `observed_at` and `unknown`. A matching empty list can be current or stale. A matching observation without a string timestamp can retain its rows with `unknown`. [Store matcher](../../../../apps/gateway/app/Domain/GitHub/GitHubAppStore.php) · [Stock projection](../../../../apps/gateway/app/Data/GitHub/GitHubAppData.php)

On a string timestamp, PHP first runs `CarbonImmutable::parse($observedAt)`, then captures `now()->subMinutes(5)` once at the stock comparison point. Parse errors precede row validation and take the ordinary PHP error path. For valid inputs Rust compares the two instants using signed epoch seconds and microseconds, with `current` only for strict greater-than and `stale` at equality. Keep the literal stored timestamp string for `observed_at`. Sync writes three fractional digits in UTC. The cutoff and a parsed stored timestamp can carry full PHP microseconds. A missing string timestamp requires no parse or cutoff capture. [Stock freshness](../../../../apps/gateway/app/Data/GitHub/GitHubAppData.php) · [Timestamp producer](../../../../apps/gateway/app/Infrastructure/GitHub/HttpGitHubAppManagement.php)

After timestamp handling, PHP keeps stock `is_array` gating, `ValidatedData::object` per row, and `array_values` to reindex the outer collection while preserving incoming order. A scalar row or numeric inner key takes the stock PHP validation error. A non-array or missing installations container projects an empty list as stock does. Rows eligible for transfer have the exact canonical key sequence `id`, `account`, `type`, `repositories`, `suspended`. They carry a positive integer ID, a string account, supported `user` or `organization` type, `all` or `selected` repository selection and a boolean suspension flag. Shapes the stock object validator accepts outside that canonical schema use the ordinary PHP field projection, preserving order and extra fields with the already-read credentials and observation. [Sync adapter](../../../../apps/gateway/app/Infrastructure/GitHub/HttpGitHubAppManagement.php) · [Row validation](../../../../apps/gateway/app/Support/ValidatedData.php) · [SDK DTO](../../../../packages/php-sdk/src/Responses/GitHub/GitHubAppResponse.php)

For registered state PHP retains the stored `url` and calls `GitHubAppCredentials::settingsUrl()`. The exact `organization` branch applies `rawurlencode` to the owner and slug for the organization settings path. The personal path encodes the slug. Pending returns null App fields including both URLs. PHP's public controller keeps HTTP 200, `data` and `meta.request_id`. `EnsureRequestId` attaches the same request ID to `X-Orbit-Request-Id` for success. Public Show supplies no registration or install URL. The CLI still parses with `GitHubAppResponse`, adds `request_id` to its JSON output and exits zero on success. Its normal human output and error handling stay in the CLI. [URL helper](../../../../apps/gateway/app/Domain/GitHub/GitHubAppCredentials.php) · [Request ID](../../../../apps/gateway/app/Http/Middleware/EnsureRequestId.php) · [CLI source](../../../../apps/cli/app/Commands/GitHub/ShowGitHubAppCommand.php) · [CLI page](../../../../docs/cli/github/app-show.mdx)

## Private runtime replacement

Use the existing `firewall_ingress::serve` pattern with an owner-only 0700 directory and 0600 Unix socket. The proposed Show-specific selector and typed projector are independently gated. Register the endpoint only on the private listener and require trusted `PhpIngress`. The admitted PHP process supplies the original peer and established request ID. The private request carries the redacted registered `app_id`, `name`, `slug`, `owner`, `url` and `settings_url` or a pending flag, the ordered canonical public installation records, and the optional literal timestamp and full-precision instant pair. Raw stored objects, other keys, protection flags and ciphertext stay in PHP, along with key material, registration fields, codes, tokens and signing. [Unix ingress](../../src/firewall_ingress.rs) · [Implemented private projector precedent](../../src/doctor_role.rs)

One request and reply replace freshness comparison and public data assembly for the selected canonical result. Rust uses the copied inputs with zero provider, cache, database or filesystem reads. The reply projects `status`, `name`, `slug`, `app_id`, `owner`, `url`, `settings_url`, `installations`, `installations_status` and `observed_at` in stock order. PHP validates the typed reply and writes its normal envelope. Invalid private replies and exchange failures surface through PHP's selected error path, with no second exchange or credential read. Show itself has no GitHub request branch. Signed orders, Operations, engine deliveries and product Swamp invocations are zero. [Public data DTO](../../../../apps/gateway/app/Data/GitHub/GitHubAppData.php) · [Show action](../../../../apps/gateway/app/Actions/GitHub/ShowGitHubAppAction.php)

## Proposed ordinary comparison

Keep R2's single matched pair of ordinary GETs, one per backend through the existing authenticated Swamp workflow with a real authorized WireGuard peer and normal Gateway admission. Use isolated equivalent registered App settings, a synthetic credential and a protected key, plus a plain matching observation with an empty list. Freeze PHP at the same fractional instant in both legs, for example `2026-12-02T12:05:00.123000Z`, and seed `2026-12-02T12:00:00.123Z` as the stored timestamp. Both bodies should contain the exact timestamp and `stale` even with the empty list. Compare HTTP status, full body and header/body request-ID agreement in each leg, allowing different request IDs across legs. [R2 comparison](app-show.md)

Independently count ordered App settings SELECTs and successful decryptions, auth and Activity work, and private requests/replies. Inspect the captured private request for the approved redacted projection and transport fields and the retained records for ordinary Activity metadata. Compare App settings before and after each leg, confirm zero provider traffic, signed orders, Operations, engine deliveries and product Swamp invocations, and verify fixture cleanup. The case exercises registered admission and the stale result at equality. Inspect the captured fractional values because the equality result alone also holds after truncating both instants. Pending, missing, malformed storage and nonempty row ordering remain source-derived branches. Measurements remain withheld.

## Exact source pins

Parent decision `14b7b08e50c71d5ecd59d8cf7c32380bb2807853` pins review blob `7e182ab86ec9edbe36c9cc46188f0efb5dabd13c` at `spikes/laravel-rust-queue/github-app-show-r2-parent-review.md`. R2 commit `8526f17b1faf5a8c8742f423dda7b8b96c8f475a` pins chart `8e3a389907f236d90887e13414124ec41558310e` and brief `51741ba9f3c4545b8c9561fa2a48865966895d50`. R3 is a design for individual review. [R2 chart](app-show.mmd) · [R2 brief](app-show.md)

The following blobs match stock `1cb521c36259c51b1402d4e42b0bc3e070b19b23` and the matched PHP source `12e31ef8ce39ace868fe9f44cd52f7fceba54c3a`.

| Blob | Path |
| --- | --- |
| `67bd07e2c7a57ac3499978f34bd00401cbc22251` | `apps/gateway/routes/api/github.php` |
| `f06222cffb04c1b16ae30f4ace58651b519d4d25` | `apps/gateway/app/Http/Controllers/Api/GitHubAppController.php` |
| `8d6ad4b4db74009f44728d017e300455cf1d2dd1` | `apps/gateway/app/Actions/GitHub/ShowGitHubAppAction.php` |
| `0bcf031538a21395dbd0c20973d4530d98f5a4bf` | `apps/gateway/app/Domain/GitHub/GitHubAppStore.php` |
| `ed05bcd30d8e8ca55f6edfd35a5126850c0c9c37` | `apps/gateway/app/Domain/GitHub/GitHubAppCredentials.php` |
| `0e82abb6be213f4fc930380e64552e21b2505665` | `apps/gateway/app/Domain/GitHub/GitHubAppRegistration.php` |
| `e3f0f479c42605528650918dc58b7773d786f7ba` | `apps/gateway/app/Data/GitHub/GitHubAppData.php` |
| `40b2b8890be5c38b5013d6b22f52fd41a2e48df3` | `apps/cli/app/Commands/GitHub/ShowGitHubAppCommand.php` |
| `1cd8f46f27f86a4c7a276abbdd6545938f1aa678` | `docs/cli/github/app-show.mdx` |
| `5cea647e64fa611aa7fb78463ba374b4fe54b4cc` | `docs/reference/github-app.md` |
| `ca769badab251211136992c455f697d08745d062` | `apps/gateway/app/Domain/Settings/SettingRepository.php` |
| `46ce258d3926b13793d6300a9a6a256c1c5277f6` | `apps/gateway/app/Models/Setting.php` |
| `a964990a1bb2484b259c55bb081fd94a8c64020a` | `apps/gateway/app/Http/Middleware/RecordCommandActivity.php` |
| `26b2ab3fa17e4b8eb8847e7d823588d375d568ec` | `apps/gateway/app/Http/Middleware/EnsureRequestId.php` |
| `a50b7631a54074fc6e5dbf17bbc3acf7ece0de42` | `apps/gateway/app/Http/Middleware/RequireActiveWireGuardPeer.php` |
| `373804d2c929db6ab5d784bf02a4fc04a3d10d30` | `apps/gateway/app/Http/Middleware/RequireNodeAccess.php` |
| `a62ea5ce1f08493062127134ac98b05975004170` | `apps/gateway/app/Http/Authorization/ServingNodeResolver.php` |
| `080f33a1c44ac6a786a41fece5987b3f4ca163b2` | `apps/gateway/app/Domain/Nodes/NodeAccessAuthorizer.php` |
| `12dfee962f8a9fb39b622729a86a47295618c3be` | `apps/gateway/app/Domain/Settings/SettingScope.php` |
| `c6c805000425d15c569184876b0fe53ac53ffe4d` | `apps/gateway/app/Domain/Settings/SettingScopeType.php` |
| `a65f0ccf5d705bd942c462b9465b5f48ee4f8eae` | `apps/gateway/app/Domain/Activity/ActivityBroadcaster.php` |
| `55c3a4c20024f05a1c43fd7549d36be2ba7a7a9f` | `apps/gateway/app/Models/Activity.php` |
| `82983984f965e270b68c8c6c309e397739b26ffd` | `apps/gateway/app/Domain/Activity/ActivityBroadcastObserver.php` |
| `71101e429e7edcc9edb3a8a9b8b4c49d2563be12` | `apps/gateway/app/Domain/Broadcasting/RecordEventBroadcaster.php` |
| `83abace4fec2ed774bc9658c1807ea6ede91d39c` | `apps/gateway/app/Infrastructure/GitHub/HttpGitHubAppManagement.php` |
| `6255bafe4fd45d384eff43477606a94d82a9dd81` | `apps/gateway/app/Support/ValidatedData.php` |
| `3ae4844157a39785f56fa4491312c19eb8a19d5a` | `apps/gateway/app/Actions/GitHub/SyncGitHubAppAction.php` |
| `f5bcb14e009f79a0e9059b0efc6bc4e1632d3a1e` | `apps/gateway/app/Actions/GitHub/InstallGitHubAppAction.php` |
| `d2f2406c970c5e82da888fc1298ce5c2bc7d63d3` | `apps/gateway/app/Actions/GitHub/CompleteGitHubAppRegistrationAction.php` |
| `8f1e4af9c4a53b480d63e60910e04a8ce62a2964` | `apps/gateway/app/Domain/Shared/ResourceOperationException.php` |
| `1c82c37d3098eb05d6e69e869eb8447abee832f5` | `apps/gateway/app/Http/Responses/ApiErrorResponse.php` |
| `d5c5c368689132b9dc2e5c1bfd6baeebedf12bde` | `apps/gateway/bootstrap/app.php` |
| `96b371bdba731d8f4192dd43984a08cbdebadd17` | `apps/gateway/composer.lock` |
| `91ba1c91d0372c04690ebb91279af8c77c0ee9b8` | `packages/php-sdk/src/Requests/GitHub/ShowGitHubAppRequest.php` |
| `0e98e62800a7bff9fc5bfdd8ce1b475af1c1409b` | `packages/php-sdk/src/Responses/GitHub/GitHubAppResponse.php` |

Both lockfiles and the installed package metadata identify Carbon 3.15.1 at `ce0e5636fae7d1e99856eb70cae4c719a284aa08`. The installed files below pin the comparison and date conversion reviewed for full fractional precision.

| SHA-256 | Path within Carbon |
| --- | --- |
| `65bbdc7d2b04f9ef0fa6043903b4f74ac25b8120f1ed599b3425fcb68a723acf` | `src/Carbon/Traits/Comparison.php` |
| `2271636f27b87687a99c944fa4dc067c8541236ec3350a0b6df8fa9f89d4fa91` | `src/Carbon/Traits/Date.php` |

| Precedent commit | Blob | Path |
| --- | --- | --- |
| `14c3cb29ca0b9101d8733bc1a7384fc4470b145e` | `daaf42ac97d971d172cbfdba54fe2ca162e5d985` | `spikes/laravel-rust-queue/src/firewall_ingress.rs` |
| `d533945141943ed7b6b4305f56361bd957ecebec` | `0f9abbb2a9cd77ca250d4619fe0fa44108117e13` | `spikes/laravel-rust-queue/src/doctor_role.rs` |
