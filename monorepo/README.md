# Verifying a cross-product change

Use the [documentation index](../README.md#documentation) to find the owner of a definition. Orbit owns the Gateway API and event semantics. Conn owns the Server wire protocol, its clients and the typed consumer of the Gateway API. Orbit’s [tool catalog](../crates/core-yaml/core.yaml) pins a released Conn Server artifact. Each product keeps its own build and release.

## Checks

Start in a clean Linux feature Instance at the proposed combined commit. Record its full SHA. Use the reviewed integration base for the diff. The range selects paths, while the commands execute the files in the current checkout. To verify a second revision, use a checkout at that revision.

```sh
: "${base:?Set base to the reviewed integration base commit}"
git rev-parse HEAD
python3 monorepo/check.py plan --diff "$base..HEAD"
python3 monorepo/check.py run --diff "$base..HEAD"
```

For a Gateway contract change, inspect both the [Orbit API document](../docs/openapi.json) and the [Conn generator inputs](../conn/apps/server/crates/conn-gateway-api/README.md) at that SHA. `conn-gateway-api` generates from that same `docs/openapi.json`, which the Gateway embeds and serves; there is no separate Conn snapshot. Run the [contract checks](../contracts/README.md):

```sh
python3 monorepo/check.py api-drift         # generated ids served, unsupported ids not, pin = sha256 of the document
contracts/check-gateway-api.sh              # served bytes to generated client and both clients' fixtures, with the negative proofs
(cd contracts && cargo test --locked -j2) && python3 contracts/check_boundaries.py
```

`api-drift` fails when a generated operation is not served, an `unsupported` one is served again, or the pin is stale. It lists the 5 unsupported routes Conn code still calls (GAP). On the **contract branch**, resolve the differences, check request and response schemas, authentication, and error behavior against the same revision's Gateway, and exercise each changed call through its Conn caller. For a session handoff, for example, build the Gateway and Conn caller from that commit, acquire a session in the disposable environment, and verify that the client reaches the intended Conn Server. Record both build revisions with the result.

### Task check (`task_check`)

A Project's `task_check` runs with non-login `bash -e` in the Instance's application folder, not at the repository root. Orbit verifies the candidate commit and a clean tree from `/srv/workspace`, then changes to `/srv/workspace/<root>`. That root is the Instance's root override, else the Project's, without a trailing `/public`; a `docs` override starts in `/srv/workspace/docs`. Only `HOME` and `USER` are set, and no profile is loaded, so `cargo` and `node` are not on `PATH`. For this repository, use the helper:

```sh
cd /srv/workspace && monorepo/task-check.sh
```

[`task-check.sh`](task-check.sh) does the following:

- It sets `PATH` to Orbit's read-only runtime folder (`/opt/orbit-runtime/bin`), the Instance user's rustup toolchains (`$HOME/.cargo/bin`), the system and Homebrew. It sources no profile.
- It selects Python 3.11 or later explicitly and puts a private, temporary `python3` link to it first on `PATH`, so every step and nested tool that runs `python3` uses that interpreter. It requires `git`, `cargo`, `rustup` and `node`.
- It resolves the base in a checked assignment: `refs/remotes/origin/main`, never a local branch, and never another remote branch such as a resumed task's `origin/<branch>`. It then runs `check.py run --strict` on the merge base `..HEAD`.
- The run fails when the base is missing or shares no history, when HEAD is already in the base (`HEAD..HEAD`), when the range changes nothing or selects no step, when a step's tool is missing, or when no step executed. Platform steps (macOS, Xcode) and live steps (a NATS server) are reported as `INAPPLICABLE`, never as passed. A plain `check.py run`, without `--strict`, behaves as before.
- `monorepo/task-check.sh --plan` prints the selection only.
- On Linux, some selections need more tools on the helper's `PATH` (`/opt/orbit-runtime/bin`, `$HOME/.cargo/bin`, `/usr/local/bin`, `/usr/bin`, `/bin`, `/opt/homebrew/bin`). The full check and the server checks need `musl-gcc` for the x86_64 musl production build. Every change to `monorepo/`, `tools/ci-plan/` or the CI definitions runs the full check. The tooling checks need `actionlint`. The helper installs nothing: a missing tool fails its step. On macOS the musl build is reported as `INAPPLICABLE (platform)`, since it is Linux-only by design.
- On Linux, Orbit's clippy, test and live NATS steps go through `dev/cargo.sh` (the build-slot wrapper). On macOS they use the native `cargo` with the root `rust-toolchain.toml`, as Orbit's macOS work does. `contracts/check-gateway-api.sh` needs Linux (`dev/cargo.sh`, GNU `sed -i`, `sha256sum`) and CI runs it only on Ubuntu, so on macOS it is `INAPPLICABLE (platform)`. The `api-drift` step still runs there.
- The annotation overlay browser test runs, under `run --strict`, through CI's required runner (`conn/apps/gpui/crates/conn-panel-browser/run-overlay-browser-tests.sh`). It uses the browser that `CONN_OVERLAY_TEST_CHROME` names, else Chrome or Chromium on `PATH`, and fails on no browser or WebSocket, zero cases or any skipped case. Orbit's launcher passes only `HOME` and `USER`, so a task check finds the browser on the helper's `PATH` or not at all. An interactive `check.py run` still skips the suite without a browser.

`TASK_CHECK_BASE=<40-character commit id>` pins the base instead, for example `cd /srv/workspace && TASK_CHECK_BASE=<commit> monorepo/task-check.sh`. Pin a commit you trust: the reviewed integration base or main's commit. Refs in a task clone are task-controlled. The helper never trusts a ref other than `refs/remotes/origin/main`, but that ref is only as current as the clone's last fetch. A pinned id has to be a commit already in the clone. The rustup toolchains in `$HOME/.cargo/bin` are the Instance user's own.

A task check is a local gate. It never replaces CI's hosted Required checks, which still decide every merge.

Activation is deferred until the combined repository is the Project's seed. Nothing here changes Orbit's check protocol, Project settings or templates. On a Mac, a new task clone has `refs/remotes/origin/main`, but a resumed remote branch has only its own `refs/remotes/origin/<branch>`, and merge preparation creates `origin/main` later. The helper fails closed there until `origin/main` exists or `TASK_CHECK_BASE` is set. The Mac launcher puts the system first on `PATH`, so its `/usr/bin/python3` may be older than 3.11; the helper selects a newer `python3.1x` when there is one. The macOS run has not been verified yet.

`conn/tools/orbit-task-check.sh` checks Conn alone and changes to `conn/` itself.

For docs, run [Orbit's site checks](../docs/README.md) and [Conn's site checks](../conn/docs/README.md). Follow links in the root index at the same SHA, including links to sibling product pages. Each site's internal link checker sees only its own root.

## CI

One workflow, [`.github/workflows/ci.yml`](../.github/workflows/ci.yml), runs on pull requests, merge groups, main pushes and manual dispatch. `check.py` reads the same selection from [`tools/ci-plan`](../tools/ci-plan).

- **Plan.** `python3 tools/ci-plan/plan.py <base>` reads the full diff with `--no-renames`, so both paths of a rename and every deletion count. Each Cargo graph is read with `cargo metadata --locked` from its own workspace folder, and cross-workspace path dependencies are followed. An unknown path in a Conn workspace runs that whole workspace. An unknown path elsewhere in `conn/`, a new top-level entry, more than 3,000 paths, a push with no base, or a change to the CI definitions, `tools/ci-plan` or `monorepo/` runs every check cold, without restored caches or a reused proof. A path that matched a check rule but selected no job runs every check. `selected` is the only list of check jobs that run.
- **Conn iOS** (`conn-ios-checks.yml`). `conn-ffi`'s normal and build dependencies reach the committed Swift bindings, so a change to any of them, to the core workspace or under `conn/apps/ios/` selects it. On Linux it runs the script tests, `check_project.py` and `ios-bindings.sh --check`, which regenerates the bindings into a temporary folder and fails on any difference. On GitHub-hosted macOS it parses every Swift file, runs `build-core.sh` and typechecks the bindings with the app files `designkit_free.py` selects. DesignKit never reaches CI, so the full app build, link and `ConnTests`/`ConnUITests` run on the maintainer's Mac before an iPhone release. The job summary says so on every run.
- **Gateway API and contracts** (`conn-checks.yml`). `docs/openapi.json`, a fixture in `contracts/` or `contracts/check-gateway-api.sh` selects the API job: it installs Orbit's and Conn's pinned toolchains and runs `CI=true contracts/check-gateway-api.sh --no-negative` from the repository root, then the `api-drift` report. The negative proofs run in the full local script. The `contracts/` workspace, its crates and `check_boundaries.py`, and any `Cargo.toml` or `Cargo.lock`, select the contracts job: fmt, clippy and tests in `contracts/`, then the boundary check over the Orbit, contracts, Conn, Desktop and Server graphs. A contract crate also selects its users through their real Cargo graph (`orbit-target-notices` reaches `conn-server`). Only `docs/openapi.json` and non-test includes release the Gateway: a fixture that only Orbit's inline test modules include, a checker script or a contract crate releases nothing.
- **Conn Server release tools** (`tooling`). A change under `conn/apps/server/tools/release/`, its Node tests included, or to any workflow file runs the release-tool suite (`node --test tools/release/*.test.mjs` on the server checks' Node). No Conn build or Rust check reads these files, so they select nothing of the server, core, Desktop or iPhone. When the server checks run anyway, `tools/check.sh --group rust` runs the same suite and tooling does not repeat it. Other files under `conn/apps/server/tools/` still select the whole server workspace.
- **Orbit's macOS app, static PHP and the Core YAML nightly updater.** A change under `apps/macos/` selects `macos-ipc`, which calls [`macos-ipc.yml`](../.github/workflows/macos-ipc.yml) (`apps/macos/scripts/test-ipc.sh`: OrbitCore's IPC tests and the onboarding state). `tools/static-php/` and `static-php.yml` select tooling's static PHP step (`build.py verify-pins` and the scripts' tests); `static-php.yml` itself builds, proves and publishes only for main pushes and manual runs. Sources under `crates/core-yaml/src/bin/nightly/`, and files they include, select only the rust job's `--features nightly --bin core-yaml-nightly` clippy and tests: no package, release, NATS or macOS job. Every `orbit-core-yaml` change, including its library, manifest and catalog, keeps its usual selection and adds that check. Nothing runs the updater.
- **Runners.** Every job runs on a GitHub-hosted runner with no secrets, and no repository variable picks a runner.
- **Checks verdict.** `tools/ci-plan/gate.py --checks` needs `plan` and every check job. A selected job that failed, was cancelled, skipped or is absent fails it, and so does a job that ran without being selected. Release jobs need only `plan` and this verdict, build only when it succeeded, and run only for a main push that changed an Orbit binary. Conn-only and docs-only changes, pull requests, merge groups and manual dispatches never publish.
- **Required checks.** `tools/ci-plan/gate.py` needs every job, repeats the verdict, and requires the release jobs to have run exactly when a main push needs them.
- **Publication is a reviewed opt-in.** [`tools/ci-plan/publishing.json`](../tools/ci-plan/publishing.json) has one switch each for `builds-main` (ci.yml's release jobs), `static-php` and `core-yaml-nightly`. `builds-main` is on, so Orbit's existing main builds of the Gateway and Agent continue: a main push that changed one of them builds it after the checks verdict and publishes it to the rolling `builds-main` release. `static-php` and `core-yaml-nightly` are off until their own reviewed opt-in. The plan still lists the releases a push would make (`releases`), and its `publish` output carries the switch. The release jobs run only when it is on, Required checks expects them skipped while it is off, and `github.py publish` refuses before any write when it is off. Static PHP and the nightly read their switch from the run's own commit and also need their existing conditions. Conn Server releases keep their own switch, `PUBLISH_APPROVED`. Turning a switch on is a reviewed change under `tools/ci-plan/`, so it runs every check cold.
- **Proofs.** A same-repository pull request or merge group records `ci-tree-v2-<tree>-<base tree>-<plan digest>`. A main push reuses one only when the run carried main's own copy of every trusted input (`github.py` `TRUSTED`) and planned the same selection.

## Builds and releases

| Owner | Verification and handoff |
| --- | --- |
| CI branch | Confirm path selection for Orbit-only, Conn-only and mixed changes. Verify required checks at the combined SHA, including both sites for shared documentation changes. Record each platform check that was skipped. |
| Apple builds | Use VMPal to make a disposable clone of the single stopped `nick-vm` template. Run builds and simulator tests in the clone through VMPal guest execution. Keep the template stopped and use no SSH. Record the SHA and artifacts before removing the clone. |
| Release branch | Deliver verified artifacts for host signing. Sign clients on `nick` and Conn Server on `mini`. Verify artifact identity, checksums and the consumer's release pin before publication through the product's release process. |

The iPhone project needs the private DesignKit repository as a sibling of this checkout. The release branch must resolve the package from that sibling in both the [XcodeGen spec](../conn/apps/ios/project.yml) and the generated Xcode project, then build it in a disposable clone. From `conn/apps/ios/`, both now name `../../../../design-kit/DesignKit`, the sibling package. `conn/apps/ios/scripts/check_project.py` checks that the path resolves outside the checkout and that both files agree, without opening DesignKit. The generated project was edited by hand to match, so regenerate it with XcodeGen on a Mac and build there to confirm. The [bundled panel list](../conn/apps/gpui/panels/bundled-panels.txt) belongs to Conn Desktop. External panel repositories retain their own releases.

Conn Server releases move to [`.github/workflows/conn-server-release.yml`](../.github/workflows/conn-server-release.yml): GitHub-hosted builds, a separate signer, and a draft a person approves ([release guide](../conn/apps/server/tools/release/README.md)). Publishing stays off until the maintainers approve releases from this repository: `PUBLISH_APPROVED` in `release-lib.mjs` is `false`, so the gate refuses every pushed tag and only dry runs build. The initial import publishes nothing. A Conn Server release under Orbit must carry a new, unique version, newer than every legacy `nckrtl/conn` release, because an Instance's container keeps an installed version; never reuse a version or tag ([release guide](../conn/apps/server/tools/release/README.md)). Orbit's [tool catalog](../crates/core-yaml/core.yaml) keeps its `conn-server-v0.7.3` pin (URL and SHA-256 on `nckrtl/conn`), and the Core YAML nightly looks for newer releases on `hardimpactdev/orbit`. `ci.yml` publishes only Orbit binaries, never for Conn-only or docs-only changes, and its rolling `builds-main` release is unchanged. This tree keeps no copy of `nckrtl/conn`'s own workflows; that repository's settings and workflows are unchanged.

## Recovery

For a failed integration check, record the base, candidate SHA, failing command and working directory. Reproduce in a fresh feature Instance at that SHA. If a docs link fails, locate the page from its product's navigation and fix the referring link. A published cross-site link should target an existing public destination.

For a failed deployment, use the owning product's recovery path. Orbit provides [Gateway rollback](../docs/api/gateway/release-rollback.mdx) and [Instance rollback](../docs/api/instance/rollback.mdx). For Conn, use the matching [published release](https://github.com/nckrtl/conn/releases) and preserve the Server state described in the [Server guide](../conn/docs/apps/server.mdx). Check stored-state compatibility before starting a different Server version.

If recovering an integration repository, restore its private Conn tag namespace separately from the branch. Some historical tags point outside the pinned main history. The [source pins](import.json) identify the original product revisions. From the repository root, `python3 monorepo/check.py verify-import` checks the import tree and parentage. To inspect an older Conn revision, use its original SHA and path, for example `git show <public-conn-sha>:docs/index.mdx`. Product tags and release assets remain accessible through the original [Orbit releases](https://github.com/hardimpactdev/orbit/releases) and [Conn releases](https://github.com/nckrtl/conn/releases).
