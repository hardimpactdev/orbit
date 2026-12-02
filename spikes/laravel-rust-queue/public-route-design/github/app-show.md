# GitHub App Show

[Annotated chart](app-show.mmd) · Draft for Instance 4225. `GET /api/v1/github/app` returns the redacted registered App or a pending registration view. An authorized caller with neither valid stored object gets `github.app_missing` 404. The observation only applies to its App ID. No observation means `unknown`, including for a registered App with no sync yet. A matching observed timestamp is current only when strictly newer than the five-minute cutoff. An observed empty list remains distinguishable from unknown state.

## Candidate and runtime replacement

First scope is a Gateway-authorized Show read across valid registered, pending and missing state. Keep encrypted settings decoding, authoritative credential validity, pending existence and extraction of redacted metadata at the PHP Gateway. A private Rust projector takes the redacted App identity or pending flag, the public installation snapshot and the request clock. It replaces the output assembly and freshness logic of `GitHubAppData::fromStore` and `toArray`. Keep the stock shape, URL encoding, order, matching App ID and refusal envelope. Pass the pending flag alone. The pending state value, App key and tokens stay in the PHP Gateway. Both [Sync](app-sync.md) and [Install](app-install.md) use this projection where their selected paths need it.

The successful route has four annotated steps and one ordinary exchange. Rust adds one Gateway-local exchange. The entire Show path is a settings read. The `github.unavailable` entry in the Show page describes provider-dependent behavior. PHP Show never calls the provider and has no such branch.

## Proposed ordinary comparison

Use one `GET /api/v1/github/app` per leg through the normal WireGuard Gateway on equivalent registered synthetic App fixtures with a matching empty observation at the five-minute boundary. Compare the public wire fields and exact `stale` status and timestamp, allowing the ordinary request ID to differ. Check the absence of private fields in the response and execution records, confirm zero provider calls or product dispatches, and independently compare settings before and after. The comparison is proposed.

## Exact source pins

Stock checkout `1cb521c36259c51b1402d4e42b0bc3e070b19b23`.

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
