# Conn iPhone app

Run these commands from `conn/` in a [disposable Apple build guest](../../AGENTS.md#build-and-verification) with a dedicated simulator.

1. `apps/ios/scripts/ios-bindings.sh` builds the host `conn-ffi` library and generates the
   Swift bindings, C header and modulemap into `apps/ios/ConnCore/Generated/`.
2. `apps/ios/scripts/build-core.sh` builds `conn-ffi` (release) for `aarch64-apple-ios` and
   `aarch64-apple-ios-sim`, installing missing Rust targets, and packages
   `apps/ios/build/ConnCore.xcframework`. It needs step 1 first, and `rustup` and `xcodebuild`.
3. Build `apps/ios/Conn.xcodeproj` with the `Conn` scheme (`xcodebuild -project
   apps/ios/Conn.xcodeproj -scheme Conn`), passing your simulator's UDID as the destination.
   The scheme's tests are `ConnTests` and `ConnUITests`.

`Conn.xcodeproj` is generated from `apps/ios/project.yml` with XcodeGen
(`xcodegen generate --spec apps/ios/project.yml` from `conn/`);
commit both. The project also needs the private `DesignKit` package at
`../../../../design-kit/DesignKit` relative to `apps/ios`: a `design-kit` checkout beside the
monorepo checkout, never inside it. `scripts/check_project.py` checks that path without opening it.

### What CI proves, and what it does not

The root `CI` workflow runs `Conn iOS` (`.github/workflows/conn-ios-checks.yml`) for every change
under `conn/apps/ios/`, to the shared core that `conn-ffi` builds from, and to the CI definitions:

- on Linux, `scripts/ios-bindings.sh --check` regenerates the UniFFI bindings from `conn-ffi` into a
  temporary folder and fails when `ConnCore/Generated/` differs;
- on a GitHub-hosted macOS runner, without secrets: the project file references
  (`scripts/check_project.py`), a Swift parse of every app and test file, the Foundation-only
  thread link parser, Project icon style and icon editor state (`scripts/test_project_identity.py`,
  `scripts/test_project_icon_editor.py`), `scripts/build-core.sh`
  (the iOS device and simulator `conn-ffi` builds and `ConnCore.xcframework`), and an iOS SDK
  typecheck of the generated bindings with the files `scripts/designkit_free.py` selects.

DesignKit is private and never reaches pull request CI, so CI does not build the full app, link
it, or run `ConnTests` and `ConnUITests`. Before an iPhone release, build and test the `Conn`
scheme on the maintainer's Mac with DesignKit checked out, and keep that result with the release.

### Hub Project identity

Thread rows, thread links and the project picker draw a Project's name and icon from
`conn-ffi`. `CoreStore` gives each scope's `ConnSession` a Project identity cache directory and
calls `refreshProjectIdentity` at each new live connection and on foreground. A live
`GET /conn/me` confirms the Hub and account, that scope's cached identity shows until a live
`project-sync` read replaces it, and sign-out, an account or server switch, a replaced Hub and a
401/403 withdraw it. `FfiThreadSummary.orbitProjectLabel` and `orbitProjectIcon` carry the result.
`ProjectIdentity.swift` draws all three faces (Lucide, emoji, monogram). Monogram text and colors
always come from Rust (`orbitProjectIconFace`), never from Swift. `ProjectIconStyle.swift` holds
the palette and the Lucide-to-symbol map that mirrors Desktop's `project_lucide_concept`.

A Hub-covered Inbox row's context menu offers Edit Project Icon (`ProjectIconEditorSheet.swift`):
a Lucide symbol and color, an emoji or one or two letters and a color, with a live preview drawn
by the same shared face rules, or Use Default Icon to clear it. It is offered only for a Project
whose `icon_revision` a live `project-sync` read confirmed (`ConnSession.editableProjectIcons`),
never for a cached-only or Station-only filing. `CoreStore.writeProjectIcon` writes through
`ConnSession.writeProjectIcon` with that revision, then waits for `refreshProjectIdentity`, so
every `ProjectFaviconView` shows the Hub's answer; nothing is stored locally. A
`project.icon_revision_conflict` is never resent: the editor shows the Hub's latest icon and
revision and waits for the user to save again. Sign-out and an account or server switch close the
editor and drop any answer still in flight. The editor's state (`ProjectIconEditor.swift`) needs
only Foundation, so CI builds and runs it; `ConnTests/ProjectIconEditorTests.swift` runs on the
maintainer's Mac.

### Panels

The Panels tab lists the bound profile's enabled Orbit panels that opt in to `mobile` with a
numeric source Project (`conn-ffi` `mobile_panels`). A panel that needs a Project is listed only
when the tab's Project context is its source Project. `PanelWebView.swift` loads the
registered HTTPS route directly over WireGuard; iOS bundles no panel files and runs no local
server. The app's ATS allows arbitrary loads, so `PanelNavigationPolicy` refuses every non-HTTPS
URL, a top-level navigation or redirect off the registered origin, popups and downloads. Server
trust always gets WebKit's default evaluation, so the Fleet Root CA must be installed and fully
trusted on the iPhone.

Pages call `window.webkit.messageHandlers.connPanel.postMessage({method, url, headers, body})`
(`PanelBridge.swift`, a `WKScriptMessageHandlerWithReply`). Each message must come from the main
frame, at the registered origin, from the document that committed at the registered route. Rust
(`OrbitCore.panelBridgeSend`) then binds it again to the registration, the bound profile and the
committed origin under the shared `2P-2` guard. Navigation, a registration or profile change,
dismissal and teardown revoke the grant, and replies that arrive later are dropped. Nothing is
injected into the page.

A hosted pull request panel may hand its code to the native review with
`postMessage({action: "openPullRequestCode", repository, number, baseSha, headSha, ...})`, the same
action and payload as Desktop: a positive `number`, full 40/64-character lowercase `baseSha` and
`headSha`, optional `environmentId`, `host`, `expectedAccountId`, `path`, `oldPath`, `line`, `side`
and `scrollTop`, and no other key (`PullRequestCodeHandoff.swift`). It passes the same frame,
origin, committed-document and grant-generation checks, never reaches Rust's fetch relay, and the
page gets only `{opened: true}`. The native code is pushed above the panel, which keeps its
document and scroll position, so Back returns to it. It opens only on an environment the app is
already connected to and shows exactly the panel's comparison. `host` and `expectedAccountId`
(the `PullRequestRef` source-control account id) go into every Station read and the review write,
and Station refuses a different signed-in account.

Line comments are drafts (`PullRequestReviewDrafts.swift`), keyed by account, environment,
repository, pull request, base and head, placed only through the shared Rust coordinates and kept
across refreshes, failed submissions and relaunches. The review sheet sends the verdict, summary,
comments and both commits in one Station call. A moved base or head blocks it and leaves the
drafts where they were; they go only on a confirmed submission or an explicit discard.

The Tasks tab hosts the registered `tasks-addon` panel in place (`PanelHostView`, `embedded`),
with the same eligibility, HTTPS route, bridge and refresh as the Panels tab, which no longer lists
it. The navigation bar's button reloads it. A missing, disabled, non-HTTPS, out-of-context or unbound
registration shows why the tab cannot open it, and pulling down reads the profile again. The
panel's authorized `openTaskAgent` pushes the agent's native thread above the tab, so Back
returns to the board. iOS draws no native task board and reads no task list.

Every task agent link resolves Hub-first before anything connects: a Tasks panel `openTaskAgent`,
an `orbit://`, `conn://` or `t3-thread://` link opened from outside or from a message, with its
`taskId`, `agentId` and `attemptId` query when it names a task. `CoreStore.open` asks
`OrbitCore.resolveAgentLink` (passive Hub reads only) before it sets a pending link, registers a
linked store or connects. `Live` opens the conversation on the environment Hub confirmed.
`History` opens the hosted Tasks panel, which reads the kept history, and names its state
(available, incomplete, unavailable or archived). `Revoked` clears the pending link and shows
the refusal. A transport error offers Try again. A bare link without a task is `NotTaskAgent` and
opens as an ordinary thread link; iOS never looks a task up from an environment. A newer link, a
sign-out or an account switch drops an answer still on its way. The session opens only the
dispositions that may connect (`ConnSession.followAgentLink`, `connectAgentLink`), and a link
never wakes an Instance: one Orbit lists asleep fails with a message. While the Tasks or Panels
tab is on screen, `OrbitRealtimeFollower` (`SharedRows.swift`) follows Orbit's realtime notices
and reads the panels again on a profile change. The workspace's tab bar holds Threads, Tasks,
Panels and Search; the hosted `pull-request-addon` panel is the pull request inbox, and a thread's
linked pull request still opens the native record (`PullRequestRecordView.swift`).

`ConnTests/PanelBridgeTests` serves panels over real TLS from a test-only Fleet Root CA
(`ConnTests/Fixtures`). The `Conn` scheme's test pre-action
(`scripts/install-panel-test-root-ca.sh`) installs it in the destination simulator with
`xcrun simctl keychain <udid> add-root-cert`. Without it the tests fail; they never skip. The
leaf certificate is valid for 820 days. Regenerate the fixtures with
`apps/ios/scripts/make-panel-test-certs.sh`.

### Brief proposal Save draft and Save and start

The brief proposal sheet (`BriefProposalSheet.swift`) offers Save draft and Save and start on
the live open thread only. `CoreStore.submitBrief` calls `OrbitCore.saveTaskDraft` or
`saveAndStartTask` with a draft built from the fields the Rust editor accepted
(`BriefProposalEditor.submissionFields`, `nil` while any field error stands): the Project, title,
Rust's rendered brief, Backlog status, repository, paired base ref and commit, excluded changes,
one stable `submissionId` and always `sourceLink: nil`. The submission state
(`BriefSubmission.swift`) lives in memory on `CoreStore`, keyed by identity epoch, environment,
thread and proposal. It survives closing and reopening the sheet but not a relaunch, and
sign-out or an account or server switch drops it with any answer still in flight.

A request in flight disables both actions. No answer (`Unreachable`) keeps the exact snapshot and
locks the fields until Retry resends it with the same `submissionId`. Discard and start over is
the only way to mint a new one, after a warning that the first request may have saved a task. A
confirmed save locks the fields and shows `#<id>`, Hub's todo readiness and Start requested. A
saved draft may still Save and start with the same snapshot, so Hub replays onto the same task. A
`SubmissionConflict` names its task and is never resent. Validation, repository mismatch,
forbidden and rejected answers leave the fields open. Open Tasks opens the hosted Tasks panel
after it rechecks that the sheet's session and thread are still current. The decisions need only
Foundation, so `scripts/test_brief_submission.py` builds and runs them with stand-ins for the
UniFFI types and holds those stand-ins to the generated bindings.

### Thread inventory fixture

`scripts/thread-inventory-fixture.mjs` runs the inventory UI tests (`testAtomicThreadInventory`,
`testChildArtifactFollowUpProject`, `testSavedSleepingMachineInventory`) against local synthetic Conn
Servers and a mock Orbit Gateway. Run it with Bun from `conn/` in the Apple build guest:
`bun apps/ios/scripts/thread-inventory-fixture.mjs <simulator UDID> [inventory|child-project|archived-child-project|sleeping|session-open]`.

`session-open` runs `testHeldSessionOpensLinkedThread`, the focused proof that the app opens a linked Instance
thread through the shared client's held session. It needs no cached history. The Gateway first refuses the session
(403 `node_access.required`), then cancels its hold (`operation.cancelled`), then answers 409 `conn.session_pending`
once, 202 with a running hold and 200 with the held bearer. The linked server accepts only that bearer. The test reads
the fixture's redacted proof: the session reads, the holds, the Instance wakes, any retired calls, and which threads
were subscribed with the held bearer.

The Gateway mock is `scripts/thread-inventory-gateway.mjs`. By default it serves the current held-session
contract (`dev/conn-client.md` at the monorepo root): the core node, Instance and Project lists,
`GET /api/v1/conn/environments/{environment}/session` with its `conn.session_hold` Operation, `operation:show`,
`operation:cancel` and `instance:wake`. Its Operations carry the producer's public fields: a v4 UUID, the Instance's
node, and the input `{held_id, instance_id, consumer}` with `held_id` from the held row. Retired discovery and pairing routes answer 404, and the run fails if the app calls them.
`CONN_FIXTURE_GATEWAY=legacy-pairing-v0` replays the retired pairing Gateway for old builds only. Held bearers
are random per run and never printed. Check the mock on Linux with
`node --test apps/ios/scripts/thread-inventory-gateway.test.mjs`; the iOS script tests
(`scripts/test_scripts.py`) run it in CI, and it also compares the held-session answers with
`contracts/conn-session.json` at the monorepo root.

The app's custom symbols (`Conn/ConnSymbols.xcassets`, `Conn/ConnSymbolNames.swift`) are hand-owned.
To add one, add its `.symbolset` and list its SF name in `ConnSymbolNames.swift`.

The feature inventory, ported from the legacy mobile app: [docs/features.md](docs/features.md).

Automated signing on `nick`, disposable `nick-vm` unsigned builds, and in-place Polar updates: [docs/polar-release.md](docs/polar-release.md) (`scripts/ios_release.py`, `scripts/ios_guest_build.py`).

Conn’s superheroicons are distributed under their [MIT license](../gpui/crates/conn-assets/assets/icons/superhero/LICENSE).
