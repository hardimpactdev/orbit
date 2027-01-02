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
commit both. The app is self-contained (`Conn/DesignTokens.swift` inlines the minimal design tokens
and MIT-licensed Heroicons used by the app) and has no external `DesignKit` package dependency.
`scripts/check_project.py` verifies the project references and ensures no `DesignKit` reference
is reintroduced.

### What CI proves

The root `CI` workflow runs `Conn iOS` (`.github/workflows/conn-ios-checks.yml`) for every change
under `conn/apps/ios/`, to the shared core that `conn-ffi` builds from, and to the CI definitions:

- on Linux: `scripts/check_project.py`, iOS script tests, and `scripts/ios-bindings.sh --check`
  (regenerates the UniFFI bindings from `conn-ffi` into a temporary folder and fails on any diff);
- on macOS (GitHub-hosted `xcode-27` or opted-in `orbit-nick`, without secrets): Swift 6 parse of
  every app and test file, the Foundation-only thread link parser (`scripts/thread_link_check`),
  `scripts/build-core.sh` (`ConnCore.xcframework`), a full unsigned iOS device build of the `Conn`
  scheme (`CODE_SIGNING_ALLOWED=NO`), and `xcodebuild test` (`ConnTests`) on a disposable headless
  iOS simulator.

### Workspace

The app is the Conn iPhone app as of 17 December 2026 (`4ef2eef13`), kept as a stable app while
its successor is redesigned. The workspace's bottom toolbar holds Settings, a segmented switcher
(Threads, Tasks, Pull requests and Search) and New chat (`WorkspaceRootView.swift`). Tasks is the
native board and task record (`TasksTab.swift`, `OrbitCore.phoneTasks` and `taskDetail`), and Pull
requests the native list and record (`PullRequestsTabView.swift`). Pull requests come from Hub only
(`OrbitCore.listPullRequestsJson`, `showPullRequestViewJson`, `postPullRequestWriteJson`), never from
the connected Conn Server: the list follows `nextCursor` to the last page and reloads on Hub's pull
request notices, and a review is sent for the head commit whose diff was read. There is no push registration
and no manual pairing: the app connects only through Orbit.

### Live updates

The root `CoreStore` owns the app's one Hub client and its one follower of Hub's change notices
(`OrbitRealtime.swift`). Rust hears them over `orbit-bus`, asks for a full read on each new connection and polls only
without one. The app starts the follower with the workspace, stops it in the background, and starts it anew on the return and on
each usable network path. Tasks and Pull requests subscribe while they are visible and read over HTTP when told; neither
starts or stops it. A hidden screen reads when it appears. When Hub refuses the device, both show that and nothing asks
again until the user pulls to refresh, the app comes back or the network changes. The
[profile sync chart](../../docs/flows/profile-sync.mmd) has the whole contract.

### Links

`conn://thread/<environment>/<thread>` and the older `orbit://thread/...` open a thread (`ThreadLink.swift`). A bare link opens as an ordinary thread link. A task agent's
link (`?taskId=…`) asks Hub first (`OrbitCore.resolveAgentLink`): `Live` opens the conversation on
the environment Hub confirmed, `History` opens the task's record in the Tasks tab with a notice,
`Revoked` shows the refusal, and a transport error offers Try again (`AgentLinkNotice.swift`).

An `http://` or `https://` address in a message is a link (`WebLink.swift`): bare text, inline code
that is nothing else, and the user's own messages. A host without a scheme stays text. In an open
thread a web link opens in Safari's in-app page over the thread, a thread link opens in Conn and any
other scheme goes to iOS (`MessageActions`). Links in a saved conversation do nothing.

A row in a task record's Agents tab asks Hub the same way (`TaskAgentPeek.swift`). `Live` opens the
agent's current conversation in a temporary session. `History` opens the saved copy of that
conversation read only, with no composer or live actions (`SavedConversationView.swift`). It holds
only the user and assistant text and proposed plans that Hub's export kept, never tool activity or
attachments. A saved copy exists only when the export succeeded before the Instance went away, so a
conversation may have none. Archived, missing, empty and failed copies each show their own notice
under the row. A saved copy opens only for the conversation the row shows: when the agent has moved
to another one, the row asks for a refresh. Back returns to the Agents tab.

### Thread header

Back and, right beside it, the title pill, each in its own glass (`ThreadHeader.swift`). The pill shows the
Orbit Project's icon, the title, and project · branch. It opens the thread details. What it says comes from
the thread's own machine, and what is missing stays out. `ProjectIdentityReader` reads the Hub's Project names
and icons for each machine when it connects and when the app comes back.

### Voice calls

A Codex thread has a phone in its header: the server's provider list decides, not the instance's name. It is off
while a turn, an active goal or an outgoing message is under way. The [server's contract](../server/docs/voice-calls.md)
is the whole protocol.

- `CoreStore.startVoiceCall` calls on the connection the thread's machine has now. `VoiceCallController` owns the
  call from the tap to the released microphone. Every end goes through its `finish`: hang-up, leaving the thread,
  the background, an interruption, another connection, the server or the peer.
- `VoiceCallPeer.swift` is the media: one audio track each way and the `oai-events` channel, no video. It says
  connected only once audio can flow both ways and the channel is open. No SDP goes into a log or an error.
- `MicrophoneAccess` keeps a call and a dictation from having the microphone at the same time.
- During a call the composer keeps its text and asks to hang up before it sends. After the hang-up the microphone is
  free at once, but the server may need some seconds for the last words and refuses messages until it reports `ended`.
  Until then the header says "Ending call…" and the text stays (`VoiceCallController.isEnding`).
- A message the server refuses for a call, such as after a lost connection, waits in the device outbox and goes again
  with the same command (`conn-cache` `Delivery::Held`). It never turns into "Not sent".

WebRTC is the Swift package `stasel/WebRTC`, pinned in `project.yml`. It is a dynamic framework, so the app embeds
`Frameworks/WebRTC.framework`: the signing host must list it in the app's `allowed_embedded_frameworks`
(`ios-delivery.toml`) before it takes such a build.

`VoiceCallTests` runs real WebRTC against a synthetic peer in the test process, over loopback alone, and needs no audio
hardware or network. The UI
proofs run against `scripts/queued-messages-fixture.mjs`: `testThreadTitlePill`, `testVoicePhoneOwnership` and
`VoiceCallUITests`, where the test itself is Codex's peer. None of them proves what a person hears: that takes an
iPhone. A Debug simulator build uses synthetic audio with `CONN_TEST_VOICE_AUDIO=synthetic`.

### Reconnecting a saved session

A saved Orbit session reconnects with the held session the Hub confirms. When the Hub can't
confirm for a reason that may pass (the Hub is unreachable, a TLS failure, a hold that ran out
of time, a `5xx` or an answer Conn can't use), the saved bearer reconnects over WireGuard if its
server still answers as that environment (`conn-orbit` `HubFailure`, `conn-ffi`
`OrbitCore::connect_environment_or_saved`). A Hub that refuses (not an Orbit Node, no access, an
unknown environment) is never bypassed. A launch that still can't reconnect shows the real cause
(the TLS error, the HTTP status, a hold or a refusal) in the saved-workspace alert, not only
"Check that https://hub.orbit is available".

### Thread inventory fixture

`scripts/thread-inventory-fixture.mjs` runs the inventory UI tests (`testAtomicThreadInventory`,
`testChildArtifactFollowUpProject`, `testSavedSleepingMachineInventory`) against local synthetic Conn
Servers and a mock Orbit Hub. Run it with Bun from `conn/` in the Apple build guest:
`bun apps/ios/scripts/thread-inventory-fixture.mjs <simulator UDID> [inventory|child-project|archived-child-project|sleeping|session-open]`.

`session-open` runs `testHeldSessionOpensLinkedThread`, the focused proof that the app opens a linked Instance
thread through the shared client's held session. It needs no cached history. The Hub first refuses the session
(403 `node_access.required`), then cancels its hold (`operation.cancelled`), then answers 409 `conn.session_pending`
once, 202 with a running hold and 200 with the held bearer. The linked server accepts only that bearer. The test reads
the fixture's redacted proof: the session reads, the holds, the Instance wakes, any retired calls, and which threads
were subscribed with the held bearer.

The Hub mock is `scripts/thread-inventory-hub.mjs`. By default it serves the current held-session
contract: the core node, Instance and Project lists,
`GET /api/v1/conn/environments/{environment}/session` with its `conn.session_hold` Operation, `operation:show`,
`operation:cancel` and `instance:wake`. Its Operations carry the producer's public fields: a v4 UUID, the Instance's
node, and the input `{held_id, instance_id, consumer}` with `held_id` from the held row. Retired discovery and pairing routes answer 404, and the run fails if the app calls them.
`CONN_FIXTURE_HUB=legacy-pairing-v0` replays the retired pairing Hub for old builds only. Held bearers
are random per run and never printed. Check the mock on Linux with
`node --test apps/ios/scripts/thread-inventory-hub.test.mjs`; the iOS script tests
(`scripts/test_scripts.py`) run it in CI, and it also compares the held-session answers with
`contracts/conn-session.json` at the monorepo root.

The app's custom symbols (`Conn/ConnSymbols.xcassets`, `Conn/ConnSymbolNames.swift`) are hand-owned.
To add one, add its `.symbolset` and list its SF name in `ConnSymbolNames.swift`.

The feature inventory, ported from the legacy mobile app: [docs/features.md](docs/features.md).

Automated CI unsigned iOS builds, signing on `nick`, and in-place Polar updates: [docs/polar-release.md](docs/polar-release.md) (`scripts/ios_release.py`).

Conn’s superheroicons are distributed under their [MIT license](../gpui/crates/conn-assets/assets/icons/superhero/LICENSE).
