# GitHub App Destroy R2

[Annotated chart](app-destroy.mmd) · Draft for Instance 4225. `DELETE /api/v1/github/app` removes local custody of a valid registered App. The CLI confirms the action before its HTTP request. The API checks Gateway authority. An App with no valid registered credentials, including pending-only state, returns `github.app_missing` 404. Success returns the removed App's redacted identity with empty installations and unknown observation status. The operator can then use its GitHub settings URL to remove the external registration.

## Candidate and runtime replacement

First scope is an ordinary admitted deletion against a valid synthetic registered App on an isolated Gateway. Retain the PHP authority and credential validity check and pass Rust only the bound App ID. PHP keeps the redacted former identity for the response. Replace `GitHubAppStore::delete` with a private Rust transaction against the existing Gateway settings. Compare the selected ID against the authoritative App row under the shared writer boundary, then delete the exact metadata, encrypted-key row, pending registration and installation observation together. Row deletion needs no key decryption. Keep the returned identity from the admitted App. A changed identity must never be deleted by a stale request. Require the PHP callback, Install pending writer and Sync observation writer to use the same serialization boundary to qualify concurrent use. The initial paired comparison has no competing writers.

Return success after the one commit. A later fresh request after deletion returns 404, as stock does. An ambiguous acknowledgement is never a reason to run another delete on the request. Reconcile only the exact attempted identity under the shared writer contract. PHP reads the App and decrypts the protected key locally for the stock credential check. Rust needs only the public identity match to delete the four rows. The successful path has six numbered steps and one public exchange. The candidate adds one Gateway-local request/response for one delete transaction. The request has zero provider exchanges, signed orders or Operation dispatches. PHP still records ordinary DELETE Activity. These are source and design counts. Candidate measurements remain withheld.

## Proposed ordinary comparison

Use one `orbit github:app:destroy --yes --json` per leg through the normal WireGuard Gateway against equivalent synthetic registered App settings. Seed the four App settings and one unrelated setting. Match the redacted removed identity, empty installations, URL, status and request metadata. Check all four rows are absent, the unrelated setting survives, the independent Show path returns 404 and no provider request or product dispatch occurred. The comparison is proposed.

## Exact source pins

Stock checkout `1cb521c36259c51b1402d4e42b0bc3e070b19b23`.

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
