# Conn Server release

Conn Server releases are published on `hardimpactdev/orbit` (public) by
`.github/workflows/conn-server-release.yml`. **Publishing is off** until the maintainers approve
releases from this repository: `PUBLISH_APPROVED` in `release-lib.mjs` is `false`, so the gate
refuses every pushed tag and only dry runs build. Turn it on in a reviewed change, after the
one-time settings below. Each release has the same four files as before:

- `conn-server-<version>-linux-x64.tar.gz` and its `.sha256`, which Orbit's Core YAML pins.
- `conn-server-<version>-macos-arm64.zip` and its `.sha256`: `Conn Server.app`, signed with
  Developer ID (team 9SVJ4SYB9B), the hardened runtime and a secure timestamp, with no
  entitlements. It is not notarized.

Each file is served at the same path as before the move:
`https://github.com/<repository>/releases/download/conn-server-v<version>/<file>`. Each of the
four files also has a build provenance attestation from the release workflow, so a file that is
replaced after publication no longer verifies ("Checking a release" below).

A release is never marked Latest. Releases made before the move stay on `nckrtl/conn`, and the
Core YAML pins that name them keep working. A pin is a URL plus a SHA-256. Orbit's nightly
(`crates/core-yaml/src/bin/nightly/releases.rs`, `CONN_SERVER_RELEASES`) looks for newer releases
on `hardimpactdev/orbit` only. The rolling `builds-main` release of `ci.yml` is not touched.

## Who may do what

| Step | Where | What it holds |
| --- | --- | --- |
| Gate | GitHub-hosted ubuntu | read-only token |
| Linux build | GitHub-hosted ubuntu | read-only token |
| Unsigned app build | GitHub-hosted `xcode-27` or repo-level `orbit-nick` (macOS 27, arm64; owner + `orbit-nckrtl[bot]` opt-in behind `ORBIT_NICK_CI_ENABLED`) | read-only token, no identity |
| Attest the unsigned zip and manifest | GitHub-hosted ubuntu, tag run before draft approval | `id-token`, `attestations: write`; no checkout |
| Draft, signed intake | GitHub-hosted ubuntu, environment `conn-server-release` (a person approves each job) | `contents: write`; intake: a sparse checkout of the release tools, no credentials persisted |
| Preflight | a repository admin's own machine, `preflight.sh`, never the signing account | the admin's own `gh` login, GET requests only; the admin's SSH key signs the record |
| Signing | the signing Mac, by hand, `sign-macos.sh` from a root-owned install, only once "Signing prerequisites" hold | the Developer ID identity in the keychain; a short-lived fine-grained **read-only** `GH_TOKEN` for that run; no stored `gh` login; GET requests only |
| Upload of the signed zip to the draft | the release maintainer's own machine, not the signing Mac | their own `gh` login |
| Verify signed app | GitHub-hosted `xcode-27` or repo-level `orbit-nick` (macOS 27; owner + `orbit-nckrtl[bot]` opt-in behind `ORBIT_NICK_CI_ENABLED`) | read-only token |
| Attest the four files | GitHub-hosted ubuntu | `id-token`, `attestations: write`; no checkout |
| Publish and check | GitHub-hosted ubuntu | `contents: write`, `attestations: read`; a sparse checkout of the release tools, no credentials persisted |

The Linux jobs (gate, Linux build, attestations, draft, intake, publish) stay on GitHub-hosted
runners. The signing account on `mini` must have no GitHub write access. Only the signing Mac
needs the Developer ID identity.

- **Only a reviewed tag publishes, and only once publishing is approved.** The tag must be
  `conn-server-v<version>`, its version must equal the crate's, its commit must be on `main`, and
  `PUBLISH_APPROVED` must be on. The gate refuses any other push. A `workflow_dispatch`
  on any branch or tag builds, checks, signs ad hoc and uploads artifacts without publishing.
  The workflow has no `pull_request` trigger. The gate accepts only `push` and `workflow_dispatch`.
- **Every release is a new, unique version.** Inside an Instance's container, Orbit's installer
  selects an installed Conn Server by its version. A container that already holds a version keeps
  that executable and downloads nothing, even if a release of the same version now has different
  bytes, while a fresh one installs the new bytes, so Instances diverge. (Orbit's node-level release
  tool also checks the digest.) Before the first release from this repository is published or
  promoted under Orbit, the crate's version must be newer than every existing Conn Server release,
  including the legacy `nckrtl/conn` ones (`conn-server-v0.7.5` is the newest there). Never reuse an
  old tag or version. Orbit's Core YAML pin stays at `conn-server-v0.7.3` until a reviewed change
  moves it to such a release.
- **No signing runner in CI.** The release workflow never names `conn-mac-release`.
  The signing identity never reaches a workflow job.
- **No pull request job on a self-hosted runner (except the seven reviewed macOS CI/build opt-ins), and no attest/draft/intake/publish or Linux job on one for any event.**
  `workflows.test.mjs` holds these rules over every workflow above this folder: every job a
  `pull_request` event or a reusable-workflow call can start runs on a GitHub-hosted runner (a
  call to this repository's own reusable workflow is checked through that file), with **seven**
  strictly scoped exceptions under `REVIEWED_PR_SELF_HOSTED_RUNS_ON` in `release-lib.mjs` (never
  treated as GitHub-hosted): `.github/workflows/ci.yml` `macos-agent` and `release-agent-darwin`,
  `.github/workflows/macos-ipc.yml` `swift`, `.github/workflows/conn-gpui-checks.yml` `macos`,
  `.github/workflows/conn-ios-checks.yml` `apple`, and `.github/workflows/apple-signing-inputs.yml`
  `build-station` and `build-commander` (all gated by `ORBIT_NICK_CI_ENABLED`, with GPUI
  temporarily on `orbit-mini-vm` and the other six on `orbit-nick`),
  plus **two** release macOS jobs under `REVIEWED_RELEASE_SELF_HOSTED_RUNS_ON`
  (`.github/workflows/conn-server-release.yml` `macos` and `verify-signed`, gated by
  `ORBIT_NICK_CI_ENABLED` -> `orbit-nick` only for `workflow_dispatch` or `conn-server-v*` tag
  pushes triggered directly by the repository owner `nckrtl` (immutable actor/sender ID `18613261`)
  or the owner's official `orbit-nckrtl[bot]` GitHub App (immutable bot user ID `331678173`,
  matching `actor`, `actor_id`, `triggering_actor`, `sender.login` and `sender.id`) on
  `hardimpactdev/orbit`, with forks and every other actor falling back to `xcode-27`). Each read-only,
  unsigned CI/build job routes to its fixed repo-level self-hosted label only under its exact reviewed
  routing expression on `hardimpactdev/orbit` for trusted human same-repo pull requests (`OWNER`,
  `MEMBER`, `COLLABORATOR`, or the verified human account ID `18613261` matching PR author, actor
  and triggering actor), same-repo pull requests from the official
  `orbit-nckrtl[bot]` GitHub App (immutable bot user ID `331678173`, `type: Bot`, matching PR
  author, `actor`, `actor_id` and `sender`, with `triggering_actor` matching `orbit-nckrtl[bot]`
  or owner `nckrtl` on reruns), human pushes to `refs/heads/main`,
  or verified `github-merge-queue[bot]` pushes to `refs/heads/main` (immutable bot user ID
  `118344674`, `type: Bot`, matching `actor`, `actor_id` and `sender`, with `triggering_actor`
  matching `github-merge-queue[bot]` or owner `nckrtl` on reruns), and
  falls back to GitHub-hosted `xcode-27` for forks, untrusted users, all other bots (including
  Dependabot), mismatched triggers, other automated pushes (including pushes by
  `orbit-nckrtl[bot]`), `merge_group`, `workflow_dispatch`, other events, alternate repositories,
  missing metadata or the required flag off/unset. Each of the nine jobs also resets its
  self-hosted workspace (including `.git`, guarded to `$RUNNER_WORKSPACE` / `*/_work/*/*`) from
  `runner.temp` before `actions/checkout` so persistent runners never leak sparse-checkout state
  across jobs. No workflow names the signing Mac's runner
  (`conn-mac-release`), and the only jobs on the reviewed non-hosted list are Orbit's nightly Core
  YAML job and those nine macOS CI/build/release opt-ins (none runs on the signing Mac account or
  touches signing prerequisites; prerequisite 1 still forbids any runner on the signing user, root
  or an admin). For manual hosted fallback on new runs (set `ORBIT_NICK_CI_ENABLED` off/unset),
  repo-only registration and fork approval caveats, see `monorepo/README.md#ci`.
  `tools/check.sh --group rust` runs these tests in CI.
- **The signer runs nothing from the artifact.** `sign-macos.sh` runs from its own install. It
  checks, with GET requests only:
  - that the tag points at the given commit, and that the commit is on `main`;
  - that the run is the release workflow's push run of that tag at that commit, still running;
  - that in the run's current attempt the draft job started after the attempt began, ran on a
    hosted runner and succeeded, so it was approved in this attempt; that signed intake has not
    started; and that a preflight approver approved `conn-server-release` (Actions read:
    `runs/{id}`, `runs/{id}/jobs?filter=all`, `runs/{id}/approvals`);
  - the artifact's provenance, with `gh attestation verify --format json`: from this workflow,
    this tag and this commit, on a GitHub-hosted runner, signed in this run in the attempt of a
    successful attest job, at or after the build attempt the manifest names;
  - the manifest: version, tag, commit, repository, run, and the zip's sha256;
  - every zip member: no symlinks, hardlinks, `..`, absolute paths or AppleDouble files; no
    writable or setuid modes; the executable at 755;
  - Info.plist: bundle id, version, commit and build number, and an arm64 Mach-O executable.

  It then extracts the zip and checks that the folder equals the manifest byte for byte. Only then
  does it sign. It never reads the draft release: a read-only token cannot see drafts, and it does
  not need to. The script contains no credentials and writes nothing to GitHub.
- **The hosted side checks the actual draft.** The draft job records the id of the one draft of
  the tag. Signed intake, after its own approval, reads that release by id with the job's
  `contents: write` token, which can see drafts. It checks that the release is still a draft of
  this tag, made by `github-actions[bot]`, holding exactly the four files, each `uploaded`, each
  downloaded by asset id and equal to GitHub's `digest` when GitHub reports one; that the tarball
  equals the one this run built; and that the tag has not moved. It logs who uploaded the signed
  zip. Publish reads the same release by id again before it publishes it.
- **Apple Developer ID trust, checked by codesign.** The signer embeds this designated
  requirement (`node release.mjs requirement` prints it):

  ```text
  anchor apple generic and identifier "com.nckrtl.conn-server"
    and certificate 1[field.1.2.840.113635.100.6.2.6] exists
    and certificate leaf[field.1.2.840.113635.100.6.1.13] exists
    and certificate leaf[subject.OU] = "9SVJ4SYB9B"
  ```

  That is: Apple's root, Apple's Developer ID intermediate (6.2.6), a Developer ID Application
  leaf (6.1.13) of team 9SVJ4SYB9B, and the bundle id. It is stricter than codesign's default,
  which also accepts a Mac App Store leaf. The signer and the hosted Mac both run
  `codesign --verify --strict --deep --test-requirement "=<requirement>"`, so a signature that
  does not chain to Apple's Developer ID CA fails, whatever the certificate's name says. They
  also check that the signature embeds exactly this requirement.
- **No entitlements.** The signer passes no `--entitlements`. Both checks read
  `codesign -d --entitlements - --xml` and fail on any key, so the hardened runtime is never
  relaxed (`get-task-allow`, `disable-library-validation`, JIT and the rest).
- **Two checks after signing.** The signer and the hosted Mac both verify the signed app: the
  requirement above, the identifier, team and Developer ID chain, the hardened runtime, the secure
  timestamp and no entitlements. They also check that the signed bundle is the unsigned one plus
  `Contents/_CodeSignature` and the executable signature. The hosted Mac also runs the signed
  `conn-server --version` and starts the SDK host. A failed check on the signer removes its output
  folder.

  Both checks match the extracted executables to their archive hashes and compare copies after
  `codesign --remove-signature`. Apple can leave each signature’s allocation in
  `__LINKEDIT.vmsize`. If the stripped bytes differ, `release-lib.mjs` requires each thin arm64
  executable to have a final `__LINKEDIT` ending at EOF and a terminal `LC_CODE_SIGNATURE`.
  It checks each original allocation against that segment’s file size rounded up to 16 KiB,
  including the signature slot. Padding after the linker’s SuperBlob must be zero. After
  signing, each nonzero padding byte must match the original signature slot at the same
  file offset. Each stripped copy must match removal of that command, slot
  and alignment padding, retaining its original allocation. Every byte outside the eight-byte
  `vmsize` field must match between copies.
- **The four files, attested and checked in public.** After the hosted Mac's verification, a
  separate job attests all four files (`actions/attest-build-provenance`; signed by the release
  workflow's identity through Sigstore and kept by GitHub's attestation store, apart from the
  release). After publishing, `verify-release.sh` checks that the release holds exactly the four
  files at their download paths, downloads each from its public URL without credentials,
  compares it byte for byte with the verified file, and verifies its attestation. It also checks
  that the release is not Latest.
- **Release immutability.** Check both organization and repository policy. Immutable
  releases lock published assets and tags, which affects Orbit’s rolling `builds-main`
  release. Stop on a conflict. Preserve existing protections. Attestations let
  `verify-release.sh` detect replacement of any of the four files.

## What the signer can see

The signing token is read-only, so GitHub hides some facts from it. These answers come from
GitHub's published REST description (`github/rest-api-description`), and, where marked, from
GETs measured on GitHub with a public and an admin view:

| Fact | Read-only token | How the release gets it |
| --- | --- | --- |
| The draft release | Not visible: drafts are listed only for users with push access, and `releases/tags/{tag}` returns published releases only | The hosted intake job reads it by id |
| Ruleset rules, conditions, `enforcement`, `updated_at`, `current_user_can_bypass` | Visible | Read by the signer |
| Ruleset `bypass_actors` | Not visible: returned only with write access (measured: the public GET omits it, the admin GET includes it) | The admin's preflight record |
| Environment reviewers, `prevent_self_review`, branch policy, `updated_at` | Visible | Read by the signer |
| Environment `can_admins_bypass` | Visible (measured in the public and the admin GET; not in the published description) | Read by the signer; must be `false`; a missing value refuses |
| The run, its jobs in every attempt, its environment reviews | Visible with Actions read | Read by the signer |
| The token's own permissions | Not visible: the API shows no fine-grained token's permissions | The admin's preflight record, bound by the token's sha256 |

A fact neither the signer's view nor a valid preflight record shows is a refusal, never a pass.
Approvals (`runs/{id}/approvals`) carry no attempt and no time, so the attempt binding comes from
the draft job: an environment job starts only after its own approval, and with
`can_admins_bypass: false` nobody can start it without one.

## Approvals: one maintainer, or two persons

Both modes keep an explicit approval of each environment job. The preflight record names the
mode, and the environment's "prevent self-review" must agree with it.

- **Single maintainer (default).** One release maintainer pushes the tag and approves both
  environment jobs of the run, **Draft release** and **Signed app intake**, explicitly, one at a
  time. "Prevent self-review" is off, so they can approve their own run. "Allow administrators to
  bypass configured protection rules" is off (`can_admins_bypass: false`), so even an admin must
  approve; nobody starts the jobs without an approval. No second person is required.
- **Two persons (optional).** Turn "prevent self-review" on, list at least two approvers in the
  preflight (`--review-mode two-person --approvers a,b`), and run the preflight again. The
  signer then also requires an approval of the run by someone other than its actor and
  triggering actor; GitHub itself stops the actor from approving.

## Signing prerequisites (fail closed)

The owners must confirm the shared prerequisites below for each run. The signer also
checks the local account, trusted installation, signed preflight and GitHub evidence.
Stop on missing evidence or a failed check.

1. **Runner isolation.** At last report both admin host runners had been retired, the VM
   was Rust-only and a locked, isolated account had been prepared. The Mac owner must
   recheck registrations, services and account isolation. No runner may share the signing
   account, GitHub identity or keychain. The signer refuses while:
   - a runner process (`Runner.Listener`, `Runner.Worker`, `actions-runner/run…`) runs as the
     signing user or as root;
   - `launchctl list` of the signing user shows an `actions.runner.*` service, or
     `~/Library/LaunchAgents` or `/Library/LaunchAgents` holds one;
   - a `/Library/LaunchDaemons/actions.runner.*` plist runs as root, as the signing user, as no
     user, or as a member of the `admin` group (`dsmemberutil`);
   - a runner configuration (`.runner`, `.credentials_rsaparams`) is in the signing user's home.

   The release workflow needs no runner of its own; add none.
2. **A trusted install and a sealed environment.** The signer runs only from a folder that, with
   every folder above it, is owned by root and not writable by group or others. Its `bin/` holds
   exactly `node` and `gh`, root-owned regular files, not links. In release mode it drops every
   environment variable except `HOME`, `USER`, `LOGNAME`, `TMPDIR` and `GH_TOKEN` (so no
   `NODE_OPTIONS`, `GH_HOST`, `GH_CONFIG_DIR`, `DYLD_*` or proxy settings reach its tools) and any
   exported shell function, sets `PATH` to `<install>/bin:/usr/bin:/bin:/usr/sbin:/sbin`, and
   points `gh` at an empty configuration folder. The signing identity is fixed in the script.
3. **No stored login or write access.** The signer refuses a stored `gh` login. If cleanup
   is needed, stop. Obtain separate, explicit authority from the account or token owner
   for each `gh auth logout` or write-token revocation. Logging out does not revoke a token.
   Supply the one-run `GH_TOKEN` through the environment only. The signer uses GETs only.
   It requires a fine-grained token (`github_pat_`) and rejects reported OAuth scopes.
   The signed preflight binds the token’s SHA-256 to these approved settings for Orbit.

   - Select only `hardimpactdev/orbit` under resource owner `hardimpactdev`.
   - Grant read access to Actions, Attestations, Contents and Metadata only, with no
     account permissions.
   - Set expiry within eight days of preflight and revoke the token after the run.

   The organization owner manually confirms both personal access token (PAT) policies
   in organization settings. Fine-grained PATs must require approval and classic PAT
   access must be blocked. Owners’ own fine-grained PATs are exempt from the approval
   requirement. An exempt token provides no evidence of approval. Confirm actual token
   approval before use. The admin supplies the approved scope and expiry to preflight.
   Neither `preflight.sh` nor `sign-macos.sh` reads the two organization policies.
   Any policy change needs separate organization-owner authorization because it can
   affect other integrations.

   The signer refuses a token whose sha256 is not the record's, a record whose token has
   expired, and a token that GitHub's `GitHub-Authentication-Token-Expiration` header, when sent,
   says expires later than the record says.
4. **A signed preflight that matches.** A repository admin runs `preflight.sh` on their own
   machine (it refuses on an account that holds the Developer ID identity, and needs an admin
   login) and signs the record with an SSH key listed in the install's
   `preflight_allowed_signers`. The signer refuses:
   - a record without a signature, signed by another key, changed after signing, older than 7
     days, for another repository, or with a result other than `pass`;
   - while the signing account's `~/.ssh` or SSH agent holds a listed key;
   - while any covering tag ruleset or the environment differs from the record (`updated_at`,
     reviewers, branch policy, `prevent_self_review`, `can_admins_bypass`), or a new covering
     ruleset appears;
   - unless the controls hold (next item).

   `preflight_allowed_signers` ships empty: until a reviewed commit on `main` lists an admin's
   public key, no preflight verifies and the signer refuses.
5. **Release controls in force.** From the admin's view (the record) and the signer's own view:
   - an active tag ruleset covers `refs/tags/conn-server-v*`, excludes none of these tags, blocks
     updates and deletions, and has **no bypass actor at all**, administrators included; the
     signer's own user cannot bypass it (`current_user_can_bypass: never`);
   - a distinct active tag ruleset covers the same tags and restricts creation; only the
     release admin role (`RepositoryRole` 5, bypass mode `always`), a named team or a named user
     may bypass it, and only for creation. Never `OrganizationAdmin`, another role, a deploy key
     or an app;
   - the environment `conn-server-release` has required reviewers, `can_admins_bypass: false`,
     "prevent self-review" as the mode requires, and deploys from the tag pattern
     `conn-server-v*` only.
6. **Draft writes stay on the hosted or operator side.** The workflow's `draft`,
   `signed-intake` and `publish` jobs write with the job's `GITHUB_TOKEN`. The signed zip reaches
   the draft from the release maintainer's own machine (`gh release upload`), never from the
   signing Mac.

## The legacy repository (`nckrtl/conn`)

The `nckrtl/conn` maintainer owns retirement of its publisher and continuity of GPUI
checks. At last report the legacy publisher and GPUI workflow were disabled. Orbit’s
`conn-gpui-checks.yml` provides the GitHub-hosted replacement. Obtain fresh evidence of
both legacy workflow states and recent replacement runs from the maintainer.

## One-time settings (repository and organization admin, not done here)

These are production requirements. Each owner must authorize changes in their own scope.

1. **Tag ruleset "no update or deletion"** on `hardimpactdev/orbit`, active, target
   `refs/tags/conn-server-v*`, no exclusions: rules "Restrict updates" and "Restrict deletions";
   bypass list empty.
2. **Tag ruleset "creation"**, active, the same target: rule "Restrict creations"; bypass list
   the repository admin role (or a named release team or user), mode "Always", nothing else.
3. **Environment `conn-server-release`**:
   - required reviewers: the release maintainers;
   - review mode matches the existing self-review protection described above;
   - "Allow administrators to bypass configured protection rules": off;
   - deployment branches and tags: selected, the tag pattern `conn-server-v*` only;
   - no secrets.
4. **Organization `hardimpactdev`.** Obtain the owner’s confirmation of both PAT policies
   in signing prerequisite 3.
5. **Signing Mac.** Install this folder from a reviewed commit on `main`, with root-owned copies
   of `node` and `gh` (the official installers put root-owned binaries in `/usr/local/bin`;
   never Homebrew's, which the signing user can write):

   ```sh
   git -C <trusted clone> verify-commit <commit>   # or check the commit on GitHub
   sudo mkdir -p /usr/local/libexec/conn-server-signer/bin
   git -C <trusted clone> archive <commit> conn/apps/server/tools/release \
     | sudo tar -x --strip-components 5 -C /usr/local/libexec/conn-server-signer
   sudo cp /usr/local/bin/node /usr/local/bin/gh /usr/local/libexec/conn-server-signer/bin/
   sudo chown -R root:wheel /usr/local/libexec/conn-server-signer
   sudo chmod -R go-w /usr/local/libexec/conn-server-signer
   ```

   Do not log `gh` in on the signing account. Keep the Developer ID identity in the login
   keychain, as before. The installed `gh` must support `gh attestation verify --source-ref
   --source-digest --deny-self-hosted-runners --format json`.
6. **Preflight key.** Each admin who may sign a preflight adds one line to
   `preflight_allowed_signers` in a reviewed commit on `main` (format in the file), and keeps the
   private key on their own machine. Reinstall the signer after the change.
7. **Release immutability.** Confirm the effective policy and its impact on existing releases.

## Releasing

1. Merge the version bump of `conn/apps/server/Cargo.toml` to `main`.
2. Make the signing token (prerequisite 3) and, on the admin's own machine, run the preflight:

   ```sh
   conn/apps/server/tools/release/preflight.sh --review-mode single-maintainer \
     --approvers <login> --token-expires-at <expiry from the settings page> \
     --token-permissions actions:read,attestations:read,contents:read,metadata:read \
     --signing-key ~/.ssh/<admin key> --out preflight.json
   ```

   It asks for the token on stdin and keeps only its sha256. It writes `preflight.json` and
   `preflight.json.sig` only when every control holds. A record is good for 7 days, and only
   while the settings stay unchanged.
3. Before pushing, obtain consent for public attestations of the unsigned zip and manifest.
   The tag push triggers them before the first environment approval.
   An authorized tag creator pushes `conn-server-v<version>` at the merged commit.
4. The run builds both files and attests the unsigned app. Approve **Draft release**: the draft
   gets the Linux tarball, and the job summary shows the draft id and the signer command.
5. On the signing Mac, with the record and its `.sig` copied over:

   ```sh
   GH_TOKEN=<the reviewed read-only token> \
     /usr/local/libexec/conn-server-signer/sign-macos.sh --tag conn-server-v<version> \
     --commit <the tag's commit> --run-id <run id> --preflight preflight.json --out "$(mktemp -d)/signed"
   ```

   Take the commit from the reviewed tag, not from the run page. Do not re-run the workflow
   between the draft approval and signing: a new attempt needs a new approval of the draft job,
   and the signer refuses until it has one.
6. Copy the signed zip and its `.sha256` to the release maintainer's machine and upload them to
   the draft there:

   ```sh
   gh release upload conn-server-v<version> --repo hardimpactdev/orbit \
     conn-server-<version>-macos-arm64.zip conn-server-<version>-macos-arm64.zip.sha256
   ```

7. Approve **Signed app intake**. It checks the actual draft, the hosted Mac verifies the app,
   the four files are attested, then **Publish** releases the draft with `make_latest=false` and
   checks the four public URLs. Revoke the token.
8. Orbit's nightly finds the release and proposes the new Core YAML pin.

## Checking a release

Anyone with `gh` and read access can check a published release at any time:

```sh
conn/apps/server/tools/release/verify-release.sh --tag conn-server-v<version> \
  --commit <the tag's commit> --out "$(mktemp -d)/check"
```

It fails when the tag moved, when the release holds other files than the four, or when a public
file does not match its attestation from the release workflow for that tag and commit. One file:
`gh attestation verify <file> --repo hardimpactdev/orbit --signer-workflow
hardimpactdev/orbit/.github/workflows/conn-server-release.yml --source-ref
refs/tags/conn-server-v<version> --source-digest <commit> --deny-self-hosted-runners`.

An environment approval waits up to 30 days. If signing is still needed on a rerun, rerun the
draft job and its dependents (or all jobs) and approve **Draft release** again. The signer
requires a successful draft approval in the current attempt and a waiting **Signed app intake**.
“Re-run failed jobs” can carry over the successful draft job from a previous attempt.

Before approving a rerun against an existing draft, verify the repository, reviewed tag and
commit, and run ID. Confirm that the release ID from the draft job still identifies a draft of
that tag created by `github-actions[bot]`. The draft job refreshes only the Linux tarball and its
checksum. If either macOS asset already exists, download it from that draft by asset ID and
compare it byte for byte with the corresponding verified signer output for this run. Keep
identical files and upload only missing files. If the identity or bytes differ, stop before
replacing anything or approving intake.

## Dry run

Run the workflow with `workflow_dispatch` on a branch. It runs the gate, both builds, the
reproducibility check of the tarball, the app smoke test, and the manifest. It then signs ad-hoc
with `sign-macos.sh --rehearse` and runs `verify-signed.sh --adhoc` on the hosted Mac. It makes
no attestation, no draft and no release.

## Isolated rehearsal

**Plan only.** The Orbit candidate is `hardimpactdev/orbit` at
`a45eea0f8018a427559b236e70d9c4165bebef39` (0.7.7). #180 is client-only and leaves
the release inputs unchanged. Keep this pin. This plan authorizes no repository creation,
public upload, workflow run, signing, publishing or deployment.

GitHub Free lacks required environment reviewers and artifact attestations for private
repositories. Also, `verify-release.sh` uses anonymous HTTPS downloads. The proposed route
is a separate public repository such as `hardimpactdev/conn-server-rehearsal`.

**Before requesting consent**, check the organization’s immutable release policy and
the proposed repository settings with their owners. Confirm the effective policy in the
empty repository before requesting upload consent and again before tag approval.
Explain any locks on published assets and tags. Stop on uncertainty or conflict.
Never weaken protections to make the rehearsal possible.

Treat source, metadata, logs, artifacts, signing identity and attestations as permanently
public. A protected tag push immediately starts a run that publicly attests the unsigned
zip and manifest **before Draft release approval**. Rejecting the draft cannot undo this
disclosure. Deletion cannot recall copies.

### Prepare and review offline

1. **Run the Linux checks offline** from the repository root.

   ```sh
   node --test conn/apps/server/tools/release/*.test.mjs
   ```

   The tests cover the gate, workflow permissions, signer installation, approvals, handoff,
   archive and signature checks, and public downloads. They use synthetic GitHub responses,
   stand-in tools and a throwaway SSH preflight key. They need no Developer ID or network.
2. **Review the export before any public action.** Verify the pinned commit against the
   public Orbit repository. Use `git archive` at that SHA with only these paths. Stage
   the files in an empty local directory, preserving paths and executable modes.

   - `.github/workflows/conn-server-release.yml` (the only workflow)
   - `conn/apps/server/`
   - `contracts/gateway-operations/` and `contracts/target-notices/`
   - `conn/apps/gpui/icons/Conn.icns`

   Exclude agent folders, symlinks and all keys, including the test TLS material under
   `crates/conn-server/src/managed/testdata/nats-tls/`. Keep reviewed build inputs such as
   the tracked SDK host `.npmrc`. Never copy history, local configuration, credentials,
   private data, build output or code from forks.
   Use harmless synthetic public fixtures. Prepare the changes below on a separate local
   branch before any disclosure.

3. **Prepare sandbox-only changes for review.** These still need implementation.

   - Bind `REPOSITORY` in `release-lib.mjs`, `preflight.sh`, `sign-macos.sh` and
     `verify-release.sh` to the approved sandbox. The workflow uses `GITHUB_REPOSITORY`,
     but the gate does not check it. Add a sandbox repository guard. Update repository
     names, URLs, run and attestation claims in `release.test.mjs`, `sign-macos.test.mjs`,
     `handoff.test.mjs` and `fixtures/`. Test rejection of Orbit and fork inputs.
   - Choose a unique test version in the server’s `Cargo.toml` and `Cargo.lock`.
     For example, `0.7.7-rehearsal.1` requires `conn-server-v0.7.7-rehearsal.1`.
     Use a distinct test bundle ID in `tools/macos-app.sh`, `verify-signed.sh`,
     `release-lib.mjs` and their tests. Preserve Developer ID and team checks.
     Mark the repository, draft and final title and notes **TEST ONLY – DO NOT INSTALL**.
     The publish job rewrites both title and notes. Add explicit GitHub prerelease
     marking and verification. The existing `make_latest=false` alone does not do this.
   - Keep `PUBLISH_APPROVED=false` for the dry run. The gate runs all release tests.
     A later, separately approved sandbox change must pair activation with updates to
     `release.test.mjs` (the false constant, default refusal and CLI refusal assertions).
     Retain explicit disabled-gate tests and every refusal for invalid tags and events.
     Leave Orbit’s gate, recipe, nightly and consumers unchanged. Never merge sandbox
     changes back.

4. **Approve the final tree.** Scan for secrets, run the offline checks and review every
   file, omission and public commit detail on each revision. Only the cleaned export
   **plus the reviewed sandbox changes**, with publishing disabled, may form the initial
   root commit. Record its tree hash. Require a reviewer other than the author with
   write access or higher and the rights required by branch protection. Confirm that
   reviewer’s eligibility before upload and for each later change. Stop if unavailable.
   Never bypass review.

### Separate owner decisions

Sandbox approval covers only the named sandbox actions. It grants no authority over Orbit,
the organization, the Macs or `nckrtl/conn`. Before a protected run, obtain fresh evidence
from each owner. If a check fails or evidence is missing, stop for that owner’s separate
approval and recheck after any authorized change.

- **Organization owner** checks both PAT policies manually and confirms approval of the
  sandbox token. Account for the owner exemption in signing prerequisite 3. Policy
  changes require separate authorization because other integrations depend on them.
- **Mac owner** confirms runner and account isolation on `mini` and absence of stored
  logins and write tokens. Stop for specific permission before any runner or account change,
  `gh auth logout`, write-token revocation or signer installation.
- **Legacy maintainer** confirms retirement and GPUI continuity as described above.
  Only that maintainer can authorize legacy changes.

### After explicit authorization

1. **Public dry run.** Obtain approval for the owner, name and public visibility before
   creation. Start with Actions disabled. Confirm the effective policy and obtain consent
   for the exact reviewed tree before upload. Protect `main`, require independent review
   and compare the published tree with the approved hash.
   Allow only the reviewed release workflow on GitHub-hosted runners. Exclude fork code,
   inherited secrets and production access. Once the dry run and ad-hoc signing are
   approved, enable Actions and use `workflow_dispatch` on reviewed sandbox `main`.
   Confirm both builds and ad-hoc verification. Expect no draft or attestation.
2. **Ad-hoc check on the `nick` Mac.** With the Mac owner’s approval, download the unsigned
   app artifact into an empty directory (`$unsigned`). From the checkout root, set
   `$revision` to the reviewed tools commit. Take `$repository`, `$build_commit` and
   `$version` from the reviewed run.
   Set `$signed` to a new output directory or an existing zip and checksum directory.
   Run the signing step only for a new pair after explicit ad-hoc signing approval.

   ```sh
   set -euo pipefail
   verifier=$(mktemp -d)
   git archive "$revision" conn/apps/server/tools/release | tar -x -C "$verifier"
   tools="$verifier/conn/apps/server/tools/release"
   base="$unsigned/conn-server-$version-macos-arm64-unsigned"
   # Skip this step for a saved pair.
   "$tools/sign-macos.sh" --rehearse --zip "$base.zip" --manifest "$base.json" \
     --tag "" --commit "$build_commit" --version "$version" --out "$signed"
   ```

   Verify either pair without running the app.

   ```sh
   "$tools/verify-signed.sh" --unsigned-dir "$unsigned" --signed-dir "$signed" \
     --version "$version" --tag "" --commit "$build_commit" --repository "$repository" \
     --adhoc --no-run
   ```

   A clean pair must pass. Look for `ok verified __LINKEDIT.vmsize rounding` on a pair
   that crosses a page boundary. Repeat with a copy whose instruction bytes changed before
   ad-hoc signing and whose zip checksum was refreshed. It must pass signature verification
   and fail with `differs beyond its signature`. Keep `--no-run` for both checks.
3. **Sandbox controls.** The sandbox admin verifies two active rulesets covering all
   `refs/tags/conn-server-v*` tags. Restrict creation to authorized maintainers. Block
   updates and deletions without bypass. Limit the secret-free `conn-server-release`
   environment to `conn-server-v*` tags. Require reviewers with at least read access,
   no admin bypass and a preflight mode matching self-review protection. Environment
   approvals are separate from code review. Stop if any required control is missing.

   Once the separate owner checks pass and sandbox activation is authorized, independently
   review the gate change and dedicated admin public key in `preflight_allowed_signers`
   before merging to sandbox `main`. Record the sandbox SHA separately from Orbit’s pin.
   With the Mac owner’s permission, use a separate root-owned signer install from that
   SHA. Use an approved sandbox-only fine-grained token with exactly Actions, Attestations,
   Contents and Metadata read access, expiring within eight days. The admin signs a fresh
   preflight on their own machine and keeps the private key there. Keep the token, record
   and signature private. Repeat preflight after seven days or any control change.
4. **Protected run.** Obtain explicit consent for the tag and public attestations before
   pushing the matching test tag at the reviewed sandbox SHA. Check the push run and
   attestations for the unsigned zip and manifest. Approve **Draft release** for this
   attempt. Sign only with separate Developer ID authorization while **Signed app intake**
   waits.
   The maintainer checks the draft ID and uploads the verified zip and checksum from
   another machine using the explicit sandbox `--repo`. Approve intake separately, only
   after public release is authorized. Hosted signature verification and attestation of
   all four files then lead directly to publication without another approval.
5. **Verify and close.** Run the sandbox `verify-release.sh` with the test tag, sandbox
   SHA, a new output directory and `--expect-dir` pointing to the four verified files.
   Check anonymous downloads, checksums, exact bytes and hosted attestations for that
   repository, workflow, tag and SHA. Confirm prerelease status and that it is not Latest.
   Never install, deploy, promote or pin these assets.

Before the protected run, test refusals offline for a wrong repository, tag, SHA, run or
attempt, missing approvals or attestations, stale preflight and changed assets. On failure,
stop, withhold approvals, cancel pending work and record the failing step. Never bypass
checks or move a protected tag. If publication already occurred, report the exposure.
On success or failure, revoke the one-run token. Arrange authorized sandbox shutdown
and signer cleanup with their owners. Keep protections in force.
Keep a redacted record of both SHAs, tree hash, reviews, run and attempt, draft ID, asset
hashes, attestations, results and cleanup. Obtain approval for any removal and record what
remains public.

## Not yet proven on hardware

These are explicit gaps. The Linux tests cannot reach them, and the dry run or the sandbox
release must prove each one first.

- The executable comparison on Apple hardware with both a clean pair and a re-signed code
  change. The dry run covers ad-hoc signing. The sandbox release covers Developer ID.
- That a bundle zipped with `ditto --norsrc --noextattr --noacl` still passes
  `codesign --verify --strict` after a fresh extraction. The old zips kept extended attributes as
  `._` members, which these checks now refuse; the published 0.7.3 zip has 39 of them.
- That `tools/release-tarball.mjs --platform macos-arm64` builds on `xcode-27` (macOS 27) with Rust 1.99.1
  and Node 26.12.1.
- That the release asset download by id (`Accept: application/octet-stream`) works for a
  draft's assets with the job's `GITHUB_TOKEN`, and that new assets carry `digest`.
- That a fine-grained token with exactly Actions, Attestations, Contents and Metadata read can
  run `gh run download` of a run's artifact, read the run's jobs and approvals, and run
  `gh attestation verify`.
- That `gh attestation verify --format json` reports
  `verificationResult.signature.certificate.runInvocationURI` as
  `https://github.com/<repo>/actions/runs/<id>/attempts/<n>`. The fixture copies that shape.
- That `jobs?filter=all` lists a job carried over by "Re-run failed jobs" so that the
  `started_at` check against `run_started_at` sees it as old. The check refuses either way; a
  real rerun proves the message.
- That a ruleset's `updated_at` changes when only its bypass list changes, and an environment's
  when only its reviewers or self-review setting change. The signer also compares the reviewers
  and both booleans directly; the bypass list it can only bind through `updated_at`.
- That `current_user_can_bypass` is returned to a fine-grained read-only token. A missing value
  is not a pass; the preflight's bypass list decides.
- That GitHub sends `GitHub-Authentication-Token-Expiration` for fine-grained tokens. It is
  optional here.
- Apple's timestamp service from the signing Mac (`codesign --timestamp`).
- That `codesign --requirements "=designated => …"` embeds the requirement in the form
  `requirementProblems` expects (`codesign -d -r-` printing `/* exists */`), and that
  `--test-requirement` passes with the real Developer ID certificate. The tests use the printed
  form documented by Apple; only the sandbox release proves it.
- That `codesign -d --entitlements - --xml` prints nothing (or an empty dict) for a signature
  without entitlements on the installed macOS.
- Fresh checks on the signing Mac for runner processes, `launchctl` services, account
  membership, absence of a stored `gh` login and install permissions.
- `ssh-keygen -Y find-principals` and `-Y verify` on macOS's OpenSSH (proven here with Linux
  OpenSSH only).
- That `xcode-27` (GitHub-hosted, macOS 27) can run the GPUI checks within 90 minutes from a cold cache,
  with the CEF download, for every event.
- TCC grants keyed by the bundle id `com.nckrtl.conn-server`. The id is unchanged; DROP-IN.md
  says what is still unproven there.
