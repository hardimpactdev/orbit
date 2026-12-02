# GitHub App Sync R2

[Annotated chart](app-sync.mmd) · Draft for Instance 4225. `POST /api/v1/github/app/sync` requires Gateway authority and valid registered credentials. The Gateway signs an App JWT and reads installation pages at the fixed GitHub API origin. The stock adapter uses 100 rows per page and succeeds on a short page within ten pages. Exhausting ten full pages, a malformed row, a foreign App ID, duplicate ID or a provider failure gives `github.unavailable` 503 and preserves the observation. Missing credentials give `github.app_missing` 404.

## Candidate and runtime replacement

First scope is an ordinary authorized Sync with a registered App in the Gateway settings store and the existing Gateway HTTP adapter. Keep credential resolution, signing, transport and page validation inside the PHP Gateway. Pass the validated public installation rows, observation timestamp and bound App ID to the private Rust writer. Replace `GitHubAppStore::observe` with an atomic compare-and-write using the same Gateway key and public JSON shape. The transaction must serialize against all App settings writes and test the expected App identity in its own snapshot. Preserve the stock matching behavior when an App is replaced during the provider read. A superseded response cannot write stale observations for a newer App. After the write, PHP reads current stored state and runs the existing `GitHubAppData::fromStore` projection. This shares the [Show](app-show.md) public contract. Sync makes one private call for the writer, and the standalone Show selector applies to its GET route. The App private key, JWT and raw provider payload stay with the trusted PHP adapter.

Require a compatible SQLite writer boundary with PHP registration and [Destroy](app-destroy.md) before selecting Sync writes. Provider error never calls the writer. Ambiguous commit acknowledgement settles against the identified App observation or reports the error without a second write. PHP reads the public App JSON and protected private key through the settings repository and signs the request locally. Its HTTP adapter uses a five-second connect and 15-second request timeout, with redirects disabled. A successful provider read uses one to ten authenticated GET exchanges, with no installation token mint. On a provider error there are zero private writer calls.

The successful route has eight numbered steps and one ordinary request. The candidate adds one Gateway-local writer request/response, then PHP projects the public state. The route has zero signed executor orders, Operations or worker runs. Stock PHP still records ordinary POST Activity. These are source and design counts. Candidate measurements remain withheld.

## Proposed ordinary comparison

Use one ordinary `orbit github:app:sync --json` per leg on equivalent synthetic App settings with an older observation. Feed one short page of fixed GitHub installation rows to the pinned PHP adapter through an isolated fixture transport. Match response, stored App ID, row order and fresh timestamp with the fixture clock. Independently confirm one bounded provider GET, a single observation update and zero changes to credential/pending rows or product dispatch. The comparison is proposed.

## Exact source pins

Stock checkout `1cb521c36259c51b1402d4e42b0bc3e070b19b23`.

| Blob | Path |
| --- | --- |
| `67bd07e2c7a57ac3499978f34bd00401cbc22251` | `apps/gateway/routes/api/github.php` |
| `f06222cffb04c1b16ae30f4ace58651b519d4d25` | `apps/gateway/app/Http/Controllers/Api/GitHubAppController.php` |
| `3ae4844157a39785f56fa4491312c19eb8a19d5a` | `apps/gateway/app/Actions/GitHub/SyncGitHubAppAction.php` |
| `0bcf031538a21395dbd0c20973d4530d98f5a4bf` | `apps/gateway/app/Domain/GitHub/GitHubAppStore.php` |
| `83abace4fec2ed774bc9658c1807ea6ede91d39c` | `apps/gateway/app/Infrastructure/GitHub/HttpGitHubAppManagement.php` |
| `3e18b595b9cf49a19d3eb461ffc46131231a3130` | `apps/gateway/app/Infrastructure/GitHub/GitHubAppJwt.php` |
| `e3f0f479c42605528650918dc58b7773d786f7ba` | `apps/gateway/app/Data/GitHub/GitHubAppData.php` |
| `1cdd862e459e0270c29153f841a9beaa039d67a9` | `apps/cli/app/Commands/GitHub/SyncGitHubAppCommand.php` |
| `23f34631e9ab3f4b7acdfcdcadebf11ac6214b51` | `docs/cli/github/app-sync.mmd` |
| `835780bd4b3f429d1605c96ecfb7067df4f7d787` | `docs/cli/github/app-sync.mdx` |
| `5cea647e64fa611aa7fb78463ba374b4fe54b4cc` | `docs/reference/github-app.md` |
| `ca769badab251211136992c455f697d08745d062` | `apps/gateway/app/Domain/Settings/SettingRepository.php` |
| `a964990a1bb2484b259c55bb081fd94a8c64020a` | `apps/gateway/app/Http/Middleware/RecordCommandActivity.php` |
