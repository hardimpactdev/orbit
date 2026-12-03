# GitHub App Install R2

[Annotated chart](app-install.mmd) · Draft for Instance 4225. `POST /api/v1/github/app/install` is the established `github.app_register` chart's front door. The CLI first calls [Show](app-show.md). The POST validates its optional name and owner and returns a pending browser step. When an App is registered it returns the App's GitHub installation URL, observed accounts and freshness. Otherwise it saves an encrypted, one-hour pending registration and returns the Gateway registration URL.

The same Gateway authority protects browser Register and Callback. Register serves the bound manifest only for matching unexpired state. Callback consumes valid pending state before the one-time exchange. The Gateway accepts only provider-validated App metadata and an RSA key, then stores identity and encrypted key together. A failed exchange returns `github.registration_failed` 502 and consumes the pending state. There is no stored `failed` view in PHP, which differs from the older install chart. An invalid or replayed callback gives `github.registration_invalid` 422. The operator reruns install to get a new registration state or an installation URL for a registered App. Repo installation is completed in the browser. Refreshing installation observations is the separate [Sync](app-sync.md) command.

## Candidate and runtime replacement

First scope is the registered-App branch of the authorized POST. Keep the existing PHP form validation and credential recognition. Supply Rust the redacted App identity and matching public observation read by the PHP custody adapter. It reads the public App JSON and decrypts the key locally to resolve credential presence. The POST calls its own projector once. Replace the registered branch of `InstallGitHubAppAction` with a read-only projector that emits the canonical encoded GitHub installation URL, ordered account names, the correct freshness and the stock response fields. The private key, pending registration state and provider token do not enter that projection. When no registered App is found, the existing PHP registration and its two browser routes own the entire exchange. Porting that branch would require a Gateway-held protected state store with atomic single-use claim, a one-time provider exchange and encrypted credential persistence. This candidate requires none of those writes.

The selected POST has four numbered steps and adds one Gateway-local projection request/response to the ordinary request. The CLI adds a separate ordinary GET for Show before the POST. That GET may independently use the Show selector. On the interactive path the CLI invokes its platform browser launcher. The browser then makes its own requests. Registration uses the stock Gateway's fixed GitHub manifest-conversion POST after the browser callback, with a five-second connect timeout, a 15-second request timeout and redirects disabled. This conversion is outside the registered-App POST slice.

The selected direct POST has zero browser, GitHub provider, signed order and worker calls. Ordinary PHP Activity still records the request, while the browser register and callback routes omit that middleware. These are source and design counts. Candidate measurements remain withheld.

## Proposed ordinary comparison

Use one `POST /api/v1/github/app/install` with an empty JSON object per leg through the normal WireGuard Gateway, against equivalent registered synthetic App fixtures with a matching stored observation. Match `step=install`, canonical URL, account shape and order, freshness and the response envelope. Check settings independently for no writes, and confirm zero provider calls or product dispatches. Keep the fixture comparison at the ordinary HTTP boundary so it never opens or changes a provider installation. The comparison is proposed.

## Exact source pins

Stock checkout `1cb521c36259c51b1402d4e42b0bc3e070b19b23`.

| Blob | Path |
| --- | --- |
| `67bd07e2c7a57ac3499978f34bd00401cbc22251` | `apps/gateway/routes/api/github.php` |
| `f06222cffb04c1b16ae30f4ace58651b519d4d25` | `apps/gateway/app/Http/Controllers/Api/GitHubAppController.php` |
| `6318af9baadd87b5a27aa434a4de777e6f21851e` | `apps/gateway/app/Http/Requests/GitHub/InstallGitHubAppRequest.php` |
| `f5bcb14e009f79a0e9059b0efc6bc4e1632d3a1e` | `apps/gateway/app/Actions/GitHub/InstallGitHubAppAction.php` |
| `d2f2406c970c5e82da888fc1298ce5c2bc7d63d3` | `apps/gateway/app/Actions/GitHub/CompleteGitHubAppRegistrationAction.php` |
| `cb9761f09354e446df8cad8f405f566fd0f50fc8` | `apps/gateway/app/Domain/GitHub/GitHubAppManifestPage.php` |
| `0e82abb6be213f4fc930380e64552e21b2505665` | `apps/gateway/app/Domain/GitHub/GitHubAppRegistration.php` |
| `0bcf031538a21395dbd0c20973d4530d98f5a4bf` | `apps/gateway/app/Domain/GitHub/GitHubAppStore.php` |
| `32d4370199f9e9013e493a13514902238b7e72bf` | `apps/gateway/app/Data/GitHub/GitHubAppInstallData.php` |
| `83abace4fec2ed774bc9658c1807ea6ede91d39c` | `apps/gateway/app/Infrastructure/GitHub/HttpGitHubAppManagement.php` |
| `0a5a3931f2995a6c88cd72e3c23b02d63e6a143e` | `apps/cli/app/Commands/GitHub/InstallGitHubAppCommand.php` |
| `a00dbb8f93d0144f47b6aa6736319cfe9cc01c5f` | `docs/cli/github/app-install.mmd` |
| `cbfe188d3bc7ba87716d22d687ffab169dfcbe98` | `docs/cli/github/app-install.mdx` |
| `5cea647e64fa611aa7fb78463ba374b4fe54b4cc` | `docs/reference/github-app.md` |
| `ca769badab251211136992c455f697d08745d062` | `apps/gateway/app/Domain/Settings/SettingRepository.php` |
| `c123dbece9892091f943b38d81c8e03727f4ee15` | `apps/cli/app/Services/BrowserLauncher.php` |
| `a964990a1bb2484b259c55bb081fd94a8c64020a` | `apps/gateway/app/Http/Middleware/RecordCommandActivity.php` |
