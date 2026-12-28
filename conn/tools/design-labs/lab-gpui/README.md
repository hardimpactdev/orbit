# Conn desktop design lab

From `conn/` (`cd conn` at the monorepo root), run `npm ci` in `tools/design-labs`, then `npm run lab:gpui` and open http://127.0.0.1:5800/.
`npm run lab:ios` serves the iPhone lab on port 5801. Both use local fixtures and share helpers in `lab-shared/`.
The mock in `src/mock` renders the GPUI shell with local thread and task fixtures.
Its dark palette and 16px icons come from the native client. Composer messages
stay in the page and never start an agent run.

The default is the conversation with the right panel closed. Use `?panel=tasks`,
`?panel=files`, `?panel=pull-requests`, `?panel=devices`, `?panel=database`, `?panel=mcp`, `?panel=api`, or `?panel=mission-control` to open a panel. Use `?theme=light` for the light appearance. Select a
thread to update the link, or pass its fixture ID in `?thread=`.

## Panel references

- [Files walkthrough](http://127.0.0.1:5800/?thread=files-walkthrough&panel=files&file=app/Http/Controllers/OrderController.php&start=16&end=20). Command-click a PHP symbol or Laravel view, or focus it and press Enter. Select text in the editor, then choose Add selection. Right-click a tree row for its menu. The source link in chat reveals the Blade template.
- [Mission Control](http://127.0.0.1:5800/?panel=mission-control), the design to build from: [Mission Control pages](#mission-control-pages). In the URL `view` is the section (`tasks`, `pull-requests`), `item` what is open in it, `section` that item's tab and `file` the file of the Code tab. The State inspector's Mission Control section opens every state of a task, of its review and of a pull request; their fixtures are in `missionControlTasks.ts`, `tasksFixture.ts` and `pullRequestFixture.ts`. It opens maximized (`state.shell.panel=normal|maximized`). `state.mission-control.pages=current` shows the detail pages that ship today and `state.mission-control.propertyIcons=original|none` other property icons, to compare; nothing below describes those.
- [Pull requests](http://127.0.0.1:5800/?panel=pull-requests), its [Closed view](http://127.0.0.1:5800/?panel=pull-requests&section=closed) ([design](#overview)) and [PR #1931 changed files](http://127.0.0.1:5800/?panel=pull-requests&item=example-org%2Forbit%231931&section=code).
- [Thread details](http://127.0.0.1:5800/?thread=stalled-threads&details=1) and [task ORB-287 objectives](http://127.0.0.1:5800/?thread=stalled-threads&panel=tasks&item=476&section=objectives).

- [Tasks overview](http://127.0.0.1:5800/?panel=tasks). Open a statistic for its history or use board settings to change the period. Fixtures live in `tasksFixture.ts`: cards show the per-project ID (`ORB-287`), `?item=` takes the database ID (`476`), and search finds either. ORB-287 waits for its checks; `state.tasks.instance=awake|asleep|waking` (default `asleep`) switches its instance, which its card badge and the detail page's Instance row show. Hover ORB-294, ORB-295 or ORB-281 for the error callout; the rules are in [Board](#board).
- Slimmer thread: beside an open right panel the thread keeps at least 280px (`--thread-min` in `desktop.css`). The panel gives way first, also below its own 360px in a small window, and the resize handle stops at that limit and responds at once when dragged back.
- [Devices](http://127.0.0.1:5800/?panel=devices). Orbit per-node Devices (`devicesFixture.ts`). Each Mac node has two independent switches, **Screen** (Remote Control of its desktop) and **Simulators** (iOS simulators, connected iPhones, Android emulators); Orbit Mac VMs always have both on. Use `?devices-state=` to jump to a state: `list` (default: `node-2` with Screen and Simulators, `node-3` with Screen only, `node-4` off, then the Mac VMs; `&state.devices.node3Simulators=needs+Xcode` turns on node-3's Simulators without Xcode), `no-devices` ("Turn on a Mac" with both switches per Mac), `enabling` (Simulators installing on `node-2` while Screen is on), `needs-xcode` (`node-3` Simulators waiting for Xcode; Screen and Android still work), `node-offline` (`node-3` away with its last-seen time), `manage` (both switches per Mac, readiness per switch, tool versions and agent access under Simulators), plus workspace states `stream`, `stream-tools`, `vm-stream`, `loading`, `stream-error`. Legacy pre-Orbit states remain available for comparison under `legacy-list`, `legacy-list-warnings`, `legacy-empty`, `legacy-setup`, `legacy-error`, and `legacy-hosts`. Every state composes the shared layout primitives (toolbar, banner, section, card, row, status label, button group, segmented control) whose spacing, sizing and contrast rules head `DevicesPanel.css`.
- [Database](http://127.0.0.1:5800/?panel=database). Browse tables and run read-only SQL against the local fixture.
- [MCP inspector](http://127.0.0.1:5800/?panel=mcp). Call a fixture tool, read a resource, or get a prompt and inspect the protocol log.
- [API client](http://127.0.0.1:5800/?panel=api). Send a saved fixture request and inspect its response headers and Laravel Toolbar data.

## Mission Control pages

What the real Mission Control and the Mac app's shell are built from. All values are CSS pixels, sizes include the border, text is written size/line height. "Page width" is the width of the page beside the sidebar, "panel width" that of the whole panel. Dark values come before light ones.

### Shell

The thread list, the thread and the right panel are separate cards on the outer shell (`desktop.css`, top of `.desktop`).

| | |
| --- | --- |
| Window corner | 18px, the native macOS corner (`ShellGeometry` in `crates/conn-theme/src/lib.rs`) |
| Card corners | 24px at the top, 14px at the bottom, concentric with the window; the thread list 14px on all four |
| Thread list's tools | on the outer shell above the list's card: the search field and the pill with the filter and new thread, 32px high, from the card's left edge to its right one. They start level with the cards beside them, 8px under the top bar's buttons, 8px apart and 8px above the card |
| Gap | 4px between cards and 4px to the window's edge, without a line |
| Divider in the 44px top bar | 1×16px between the headers of two panels, in the middle of the gap under it and of the bar: `#393c40` / `#d4d4d5` (`shell_divider_header`) |
| Card edge | 0.5px, `#ffffff` at 8% / `#000000` at 8%, on every side |
| Outer shell | `#27292b` / `#eeeeee` (light: the sidebar colour with 5% of the text colour) |
| Cards | `#161a1e` / `#fbfbfb`; the thread list is `#1a1e21` in dark |
| Muted text and icons on the shell | `#8e9092` / `#64646d` (light: 8% darker than on a card), at least 4.5:1 |

- **Divider** (`ShellDivider`): between the thread list and the thread, and between the thread and the right panel. None while the list is hidden, the right panel is closed or fills the window, and below 760px of window width. It is decoration: the window is dragged and the panels are resized through it.
- **Resizing:** drag the gap or up to 4px of the card on either side. A stripe fills the gap on hover and keyboard focus.
- **Thread list's tools** (`ThreadTools.css`): they stay in place, the list scrolls in its card. The first row stands 8px from the card's top and sides, and rows that scroll out fade over those 8px, so a filled row never touches the card's edge.
- **Narrow window** (below 760px): the thread list and the right panel lie over the thread on their own piece of the outer shell, at a fixed width.
- **To compare:** `state.shell.panels=current` is what the Mac app draws today, `state.shell.panelGap=2px` a closer gap, `state.shell.bottomCorners=24px` equal corners, `state.shell.threadTools=inside` the list's tools in the top of its card, as in the Mac app.

### Colours

| Role | Dark | Light |
| --- | --- | --- |
| Page | `#161a1e` | `#fbfbfb` |
| Text, muted text | `#fbfcfd`, `#8e9092` | `#27272a`, `#71717b` |
| Line | `#ffffff` 8% | `#000000` 8% |
| Control fill | `#25292d` | `#ffffff` |
| Hover, selected (laid over what is there) | `#ffffff` 5%, 7.5% | `#000000` 3%, 5% |
| Fill without a border (labels, inline code) | `#25292d` | `#000000` 6% |
| Menu | `#323436` | `#ffffff` |
| Accent fill and its text | `#aabed3`, `#191b1e` | `#1b4ed8`, `#ffffff` |
| Destructive fill and its text | `#a4161a`, `#ffffff` | `#c10007`, `#ffffff` |
| Focus line, 1px | `#a0b3c8` | `#1b4ed8` |

### Parts

Every page is built from this list and nothing else, empty and error states included.

| Part | Values |
| --- | --- |
| **Button** (`Button`) | 32px pill, 1px line, control fill, 13/20 medium, 12px at the sides, optional 14px muted icon 6px before the words, a chevron after them when it opens a menu |
| **Icon button** (`IconButton`) | 32px circle, 1px line, control fill, 16px muted icon, tooltip. "⋯", filters, the file list, close |
| **Inline icon button** (`InlineIconButton`) | 24px circle, no line, no fill, 14px muted icon. Only beside a value: edit, copy, add a reaction |
| **Menu** (`Menu`) | 12px corners, 4px padding, 4px under its button, 184 to 320px wide (264px when it hangs from a button's left edge); items 28px with 8px corners and 8px at the sides, 13/20; hints and headings 12/20 muted; a check at the end of a chosen item; a line with 4px around it between groups; what cannot be undone comes last, in red |
| **Search field** (`SearchField`) | like a Button, with a 16px icon; Escape empties it |
| **Text area** (`TextArea`) | 12px corners, 1px line, control fill, 8px and 12px padding, 14/20 |
| **Checkbox** (`Checkbox`) | the icon of passed or waiting, 24px to click |
| **Prompt** (`usePrompt`) | under the title: 12px corners, 1px line, 12px padding and gap, at most 560px wide; the question 14/20, then what it does (primary or destructive) and "Not now". Its result replaces it on one line, with a passed icon |
| **Property** (`Property`) | see [Properties](#properties) |
| **Row** (`Row`) | 14/20, 12px above and below, so 44px with one line; icon in the property icons' column, words where the property labels start, second lines 13/20 muted, its end 13/20 muted on the right inset; a line from inset to inset above it, except above a first row without a toolbar |
| **Toolbar of a tab** (`TabToolbar`) | 56px high: what the tab holds, 13/20 muted, then its buttons. One row, never two |
| **Written text** (`Prose`) | 14/20 at most 760px wide, headings and bold medium, blocks 12px apart, code 12/20 in JetBrains Mono |

- **Variants change colours only:** default, primary (accent fill), destructive. A choice that is on has the selected fill, one that is off has muted text. A button that cannot be used now keeps its place, loses its variant's colour, has text at 75% of muted, and says why in its tooltip.
- **Hover** lays the hover fill over the control; a row gets it with 8px corners, 8px past the inset, a value that leads somewhere as a 24px pill. **Focus** is one 1px line around the control's own shape.
- **Text:** title 18/24 medium; property text, rows and written text 14/20; controls, tabs, breadcrumbs and secondary words 13/20; small print, counts and code 12/20. Regular and medium only.
- **Corners:** pills and circles for controls, 8px for rows and small boxes, 12px for cards, menus and text areas.
- **Spacing** goes in steps of 4. Buttons stand 8px apart. Two menu buttons never stand beside each other.
- **One right edge:** "⋯", toolbar buttons, times, durations and agents' states end on the page's inset. Pages draw no scrollbar, so nothing moves from one tab to the next.

### States

`StateIcon` takes a state and alone decides glyph, colour, size and motion.

| State | Glyph | Colour | Turns | Label |
| --- | --- | --- | --- | --- |
| passed | `check-circle` | green | no | Passed, Approved, Done, Deployed, Checked |
| running | `circle-dashed-dot` | blue | **yes** | Running, Working, In review, In progress |
| waiting | `circle` | muted | no | Queued check, Review required, Idle, Not started, Not checked |
| paused | `clock` | muted | no | Waiting for checks, Waiting to merge, Waiting to start |
| asleep | `theme-dark` | muted | no | Asleep (board only) |
| failed | `error-circle` | red | no | Failed, Failures, Changes requested, Stopped, Not solved yet |
| attention | `error-circle` | amber | no | Blocked, Unverified |
| question | `help` | amber | no | Waiting for your answer, Needs an answer |
| skipped | `remove` | muted | no | Skipped, or it never happened |
| open | `pull-request` | green | no | Open |
| draft | `pull-request-draft` | muted | no | Draft |
| queued | `merge-queue` | amber | no | In merge queue |
| merged | `merge` | purple | no | Merged |
| closed | `pull-request-closed` | red | no | Closed |

| Colour | Dark | Light |
| --- | --- | --- |
| green | `#77c997` | `#197447` |
| red | `#ff6467` | `#c10007` |
| amber | `#ffb900` | `#bb4d00` |
| blue | `#50a2ff` | `#1957d2` |
| purple | `#bb97e9` | `#8759bd` |

- **One word, one colour, on every page.** The word has the colour itself, or its icon has it and stands right before it. "Conflicts" and "Unresolved" are amber without an icon.
- **Blue and turning** means that something is being worked on right now, and nothing else. One turn takes 8 seconds, evenly (`working-turn`), and all icons on a page point the same way. With reduced motion they stand still.
- **Size is the drawn shape, not the box:** the longest side is 12px in a 16px slot, 9px in a 12px slot for badges and the board card's 12px line. The library's glyphs fill their 16 units differently, so each is scaled from the bounds of its path and centred (`Glyph`). The property icons and the timeline's signs follow the same rule. No SVG of the library is edited.
- **Badge** (`StateBadge`): on the top right corner of a 16px project mark, in a 13px disc of the colour behind it, its centre 1px inside the corner.
- **Status pill** of a pull request: 20px high, 12/20 medium, 8px at the sides, near-black text (`#0d0f12` / `#27272a`) on Open `#00bc7d`, Draft `#8e9092` / `#9999a1`, In merge queue `#ffb900`, Merged `#bb97e9`, Closed `#fb414a` / `#ff6761`. All are at least 4.5:1.
- **`merge-queue` is a draft.** The icon library has no such glyph, so the lab draws one, `src/mock/icons/merge-queue.svg`: a branch whose nodes wait in line at the target, on the grid of `pull-request` and `merge`. It still has to go into the library; until then it is not final.

### Navigation

- **Sections:** Dashboard; Infrastructure (Nodes, Routes, Firewall, Runners); Workloads (Tasks, Pull requests, Projects, Instances, Processes, Schedules, Databases); History (Operations, Activity); Extensions (AI router, while it is on). Only Tasks and Pull requests open in the lab.
- **Sidebar, from 720px of panel width:** 208px with a line at its right, 8px padding, its own scroll. Rows are 32px pills, 14px at the sides, 8px gap, 13/20, 14px icon; the first stands exactly 8px from the panel's top and left edge, so its 16px corner is concentric with the panel's 24px. The current row has a fill of 6% white / 4% black, a hovered one half of that. Headings 12/20 muted. Counts 12/20 muted at the row's end, with a 6px amber or red dot before them when the section has a problem.
- **Bar, below 720px:** 49px with its line, 8px padding and gap: an Icon button (`list`) that opens a 200px menu with the same sections, then the section's name, or the breadcrumbs on a detail page.
- **Breadcrumbs:** `Tasks / ORB-303`, `Pull requests / #4893`; 13/20, in a 49px bar on top of the page. The first word is a muted link back to the list, the second medium. No database ID.
- **Connection:** a live page says nothing. Only while it is not live, a Button with an amber `warning` icon stands at the right end of the top bar (on the wide board and overview, which have none, at the right of the toolbar): "Reconnecting", or "Offline · 2m old" with the age of what is shown. It opens a 280px box with what happened and "Try again now". `state.mission-control.connection=live|reconnecting|offline`.

### Detail pages

From top to bottom: breadcrumbs; title with its actions; what needs saying (a problem in red, a question in amber, a prompt or its result); properties; on a task the delivery line; tabs. One inset for everything, 20px, or 16px below 560px of page width. 16px above the title, then 20px from block to block. Breadcrumbs and tabs stay in sight while the page scrolls.

#### Header actions

At the right of the title's first line, 8px apart, in this order. Nothing stands in two places, and without anything left there is no "⋯".

| Pull request | Main action (primary) | In "⋯" |
| --- | --- | --- |
| Open | Merge | Convert to draft, Turn on or off auto-merge; Close pull request |
| Open, workflows wait for approval | Approve workflows | as open |
| Draft | Ready for review | Close pull request |
| In the merge queue | none | Remove from queue; Close pull request |
| Merged | none | Revert; Delete branch |
| Closed | Reopen | nothing |

- **Before them** always Open in browser, a default Button with the `external-link` icon.
- **Also in "⋯":** Request reviewers while the page has no Review row, Add labels while it has no Labels row (not when merged).
- **Merge** asks first: the method in a menu, with the project's usual one chosen, then Merge and Not now. While it is not possible the button is off and its tooltip has the first reason that applies: conflicts, failed checks, changes requested, a missing review, checks that still run ("Merges by itself: …" with auto-merge).

| Task | Main action (primary) | In "⋯" |
| --- | --- | --- |
| Backlog | none | Move to To do |
| To do | Start; off with "Waits for ORB-295" while another task blocks it | |
| Agent asks a question | Answer, which asks for the words | |
| Works, or is in review | none | |
| Waits for checks or for its merge | none | Request changes… |
| Stopped by a problem | Start | |
| Failed | Retry | Archive task |
| Done | none | Archive task |

- **In every task's "⋯":** Copy task ID, and Copy branch name when it has one; Cancel task, last and red, until the task has ended.
- **Without write access** (`state.mission-control.access=read only`): the main action is off and says so, nothing can be edited, no "⋯".

#### Properties

A list, not a grid: 12px icon, muted label, value, all 14/20 on one line at every width. Rows are 34px apart (28px and a 6px gap). The label column is 120px, or its longest label, then 12px. A property without a value has no row.

| Pull request | Icon | Value |
| --- | --- | --- |
| Status | `pull-request` | status pill; "2nd in line"; "Conflicts with main" in amber; "Auto-merge on" |
| Task | `checklist` | the task's state and ID, a link |
| Checks | `check-circle` | `9/9 passed`, `4/12 running`, `2 failed`, or "Workflows wait for approval"; opens the tab |
| Review | `users` | the review's state, then the reviewers; edit |
| Changes | `file-diff` | `+96 −21 · 2 files`; opens Code |
| Branch | `branch` | the branch, copy, `→ main`; `· 14 behind` and Update when it is behind |
| Author | `agent` | the author `· updated 55m ago` |
| Repository | `folder-git` | `owner/name` |
| Labels | `tag` | pills, 20px high; edit |

| Task | Icon | Value |
| --- | --- | --- |
| Status | `circle` | one state in plain words, such as "Working · fixing review findings"; To do and Backlog have no icon |
| Attention | `help` | who asks `· asked 18m ago`; opens Agents |
| Blocked by | `lock` | the task it waits for, a link |
| Instance | `server` | `node-2 · Awake`, an alarming state in red; not on a finished task |
| Pull request | `pull-request` | its state's icon, `#4893`, and the state in muted words, a link |
| Changes | `file-diff` | `+908 −1.5K` |
| Usage | `usage` | `4.1M tokens · $12.88` |

- **Too long:** the value ends in an ellipsis. Quiet words after it (`More`) give way first, and go when less than about six letters would be left. Labels that do not fit become `+3`. Tooltips have the rest.
- **Generated names** (`task-503-70fd…1f9d`) are shortened in the middle and copied in full.

#### Delivery line

One line of stages, 24px high, 13/20: Review, Checks, Preview, PR, Queue, Merge, Deploy, Verify. Icon, 6px, label, and between two stages a line of at most 28px with 8px around it, in muted at 35%.

- **Always there on the current revision:** every stage but Preview, Deploy and Verify, which a project may not have. A stage that never happened before the end keeps its place with a dash ("Merged without a review").
- **An earlier revision** has only its own Review and Checks, also with a dash when they never happened. The pull request, the queue, the merge, the deployment and its verification belong to the current revision.
- **Icons** are those of [the states](#states). The PR stage has the pull request's own, the Queue stage the queue's while it waits there. What is still to come is a hollow circle at 60%.
- **Words:** only a stage that is under way, failed or open has one after its label, in its colour, and its label is in the text colour: `Review In progress`, `Review Changes requested`, `Checks 4/12`, `PR Open`, `Queue 2nd in line`. All others are quiet.
- **Review** is waiting ("Not reviewed yet"), in progress while the reviewer works, approved, changes requested, or "Merged without a review". An approval on the pull request itself counts. The Status row reads the same source (`reviewState`), so the two cannot disagree. **Checks** wait ("Not started"), count while the pull request runs them, then passed or failed.
- **Tooltips** have the details, the time and the commit. Review opens Evidence; Checks and PR open the pull request.
- **When it does not fit** it takes the first step that does: 1. every label; 2. quiet labels go, and when no stage has a word the last one reached keeps its label; 3. "Changes requested" becomes "Changes"; 4. only one word is left: what failed, else what is under way.
- **More than one revision:** "Revision 2 · 31m ago" stands above the line, "1 earlier revision" below it opens the older ones.

#### Tabs

45px with their line, 13/20 medium, the words 24px apart; a 2px line under the open one, as wide as its words. A count is regular, muted in every state, 6px after the label, and left out when there is nothing to count.

| Tab | Count | Holds |
| --- | --- | --- |
| Description | | written text, reactions |
| Checks | `7/9`, passed of all that count; skipped ones do not | toolbar (`7 of 9 passed, 1 skipped`; Fix failing checks, filter); a row each with "Required" and its duration |
| Timeline | all comments, those in review threads included | toolbar (`4 comments · 1 unresolved · 2 commits`; Fix comments, filter, which also turns the order); a row each with its age; a field for a comment |
| Code | changed files | toolbar (`5 changed files · 0 of 5 viewed`; Mark as viewed, Open in Code, file list); a row per file; the open file's review threads. Without the list the toolbar names the open file |
| Brief | | written text |
| Objectives | `2/2`, checked of all | a row each: passed or waiting, its area and how to verify it |
| Agents | its rows | a row each: provider mark, role, model and usage; its state at the end |
| Evidence | its rows | Checks, Reviews, Findings and Deliveries, the newest first, then the Conversations; a row each, a heading per kind |

A reaction is its emoji and count, 24px high, muted, or in the text colour when it is your own; the Inline icon button after them adds one. Mission Control draws no patch: Open in Code opens the file in Conn's own Code view.

#### Editing in place

A click on the title or the description turns it into its source where it stands: same place, size and weight, nothing moves. Tab reaches both. On hover they have the hover fill and a text cursor; the fill reaches 8px (title) or 12px (description) past the words.

| | Title | Description |
| --- | --- | --- |
| Save | Enter, or a click outside | Save, or ⌘Enter; a click outside keeps the draft, another tab too |
| Go back | Escape | Escape, or Cancel |
| Empty | is not saved | "Add a description", muted |

Links, checkboxes and a text selection keep their own clicks. The new text shows while it is saved. When that fails it stays, as a draft, with "Not saved." in red under it. `state.mission-control.saving=works|slow|fails`.

### Narrow pages

| Below | Changes |
| --- | --- |
| 880px page | Code: review threads under the file list instead of beside it |
| 720px panel | the bar replaces the sidebar and the page's breadcrumbs |
| 720px page | delivery line: 4px instead of 8px around its lines |
| 640px page | delivery line: 12/20, 4px gaps |
| 560px page | the inset is 16px; Open in browser, Mark as viewed and Open in Code become Icon buttons |
| 480px page | the Branch row leaves out `→ main` |

The overview's own steps are in [Overview](#overview). The title keeps 140px beside its actions; when they need more they go under it, to the right. The tabs move closer together, to 8px, and fit down to 360px; below that they scroll sideways. In the breadcrumbs the list's name shortens before the item's.

### Board

- **Lanes:** Backlog, To do, In progress, Done. Review, checks and the wait to merge stay in In progress. Each lane is at least 220px wide, lanes share extra width equally, 8px gap and 8px padding around them (the same below the lanes as beside the last one). A lane fills the height under the statistics: 12px radius, 6px padding, a fixed 28px header with its name and count, and only its cards scroll. Cards fade out over 24px at an edge with more to show (a mask, never at an edge with nothing more). No scrollbars; the board scrolls sideways when lanes do not fit, and as a whole only when the panel is shorter than a 256px lane area.
- **Card:** 8px 10px padding, 6px gap, 8px radius, 6px between cards. Top line (12px, muted): project mark with its badge, project ID, and the lane time on the right, replaced by the machine name while the card is hovered or focused. Title (14/20). Bottom line (12px, muted): objectives, tokens, line diff, pull request (icon and number, opens the pull request). A value without data is left out with its separator.
- **Badge** (a [state icon](#states) in a 13px cut-out on the mark's top-right corner; first match wins): a question or approval (amber, "Needs you · …"); a real error (red, "Needs attention" while running, "Failed" once ended); waiting for checks (pending or failing) or for the merge (checks passed), by the instance: asleep (muted moon, "Asleep · waiting for checks" or "Asleep · waiting to merge"), awake (muted clock, "Waiting for checks" or "Waiting to merge"), waking (muted clock, "Waking"); an agent working or reviewing (blue turning circle, "Working"). Backlog, To do and completed tasks have none. Repairs Orbit handles itself (merge conflicts, a merge not ready, checks being repaired) only show Working or the moon.
- **Time:** Backlog since created, To do since it moved there, In progress since it started (review, checks and sleep do not reset it), Done from start to merge, or to completion for a task without code ("Completed in …", "Failed after …"). Format `12m`, `3h 20m`, `2d 4h`.
- **Numbers:** below 1,000 in full; then K or M with one decimal, rounded down, no `.0` (`1.1K`, `999.9K`, `2K`, `12.4M`). Line diff `+842 −113`. Tooltips and labels give exact values.
- **Fit rule** for the bottom line: tighten the gap between values from 4px to 3px, then hide the tokens, then the line diff. Objectives and the pull request always stay; nothing wraps and no number is cut. Hidden values stay in the accessible description and on the detail page.
- **Error callout:** on hover or keyboard focus on an error card, after 100ms (none when moving from another error card), only the short cause. Over the pull request number or another value with its own tooltip, that tooltip shows instead. White 12/20 medium text on the badge red deepened to 4.5:1 (`oklch(0.59 0.2 23.47)` dark, `oklch(0.59 0.205 25.33)` light). Width follows the text, at most 220px or the card's width, centred on the card and kept 8px inside the window. 26px body, 10px side padding, cap height centred (`text-box: trim-both cap alphabetic`), 8px radius, arrow 12×6px with a 1.5px tip at the card's centre, tip 3px above the card (below it, pointing up, when there is no room). Shadow `0 1px 2px rgb(0 0 0 / .35), 0 6px 16px -4px rgb(0 0 0 / .45)`. In over 140ms (`cubic-bezier(0.16, 1, 0.3, 1)`, fade, rise 4px, scale from 0.97 at the arrow tip), out over 90ms; a fade only with reduced motion. It never takes the pointer and closes on leave, scroll, pointer down and Escape. The detail page shows the cause, and the explanation when there is one.

### Overview

It follows its own page width.

- **Toolbar:** Buttons and a search field from [the parts](#parts), 8px padding and gap, a hairline below. The choice in use is filled, the others are muted. In order: the open choices with their count (a menu), 6px, Closed, the search field (the remaining width, at least 140px), Project, Author, and Clear once two of project, author and search are set. Below 640px the search takes its own line above the rest, which never wraps. Below 400px an unused filter is an Icon button. `section` holds the view: `closed`, `draft`, `queued`, `in-progress`, `checks-passed`, `checks-failed`, or nothing for all open.
- **List:** flat, edge to edge, one hairline between rows, no groups; only the list scrolls. Hover and keyboard focus tint the row with 5% of the foreground.
- **Row from 600px:** `16px | 1fr | auto`, gaps 12px and 2px, padding 10px 8px. The project's letter with its state badge; title (14/20) and age; then `owner/repo · #number · author · checks · Conflicts · review` (12/20) and the line diff. When that line does not fit, the owner shortens first, then the author, which then goes.
- **Row below 600px:** a title of up to two lines beside the age; repository, number and author with the diff; checks, Conflicts and review on a line of their own when there are any. Column gap 10px.
- **Values:** checks read `4/12`, muted, or `Failures` with its icon in red once one fails. A queued pull request reads `In merge queue · 2nd`, muted, in place of the review. Words have the colours of [their state](#states). A missing value leaves no gap.

### The check

`npm run check:mission-control` proves this section. It starts the lab, opens every page, tab, menu, prompt and state, wide and narrow, dark and light, edits with real clicks and keys, reads what the browser drew, and fails on anything else. Its few exceptions stand on top of `scripts/check-mission-control.mjs` with their reasons. It takes about a minute. Add a word such as `board` or `318` to check only what has it in its name (one that matches nothing fails and lists the names), or the address of a lab that already runs. It needs Chrome (`CHROME_PATH`).

## Live GPUI states

These fixtures mirror states in the live GPUI app (`apps/gpui`). Their values come from its
Rust code; each file names its GPUI source.

- [Queue tray](http://127.0.0.1:5800/?thread=queued-follow-ups). `?queue=N` sets the number of
  queued rows (default 2 on this thread; 4.5 rows show before it scrolls). `?queue-hover=2`
  hovers the second row, `?queue-hover=2:steer`, `:remove` or `:more` hovers its button, and
  `?queue-hover=1:menu` opens the first row's ⋯ menu. `?pending=sending` or `?pending=offline`
  adds a send the server has not taken yet. While rows wait, the composer shows Stop, and a new
  message queues unless the model picker's Follow-up messages is set to Steer.
- [Background commands](http://127.0.0.1:5800/?thread=background-commands). `?work=multi` shows
  the several-commands cards, `?work=pills` the info notice pills, `?work=notices` warning rows,
  a compaction notice and a thread link chip. `?expanded=1` opens the cards GPUI's screenshots
  open. Add `&details=1` for thread details with automations, agent wakeups and child agents.
- [New General thread](http://127.0.0.1:5800/?thread=agent-smoke&stage=general): the
  "What should we work on?" draft.
- The Database connection menu has a search field: type to filter, arrows and Enter to pick.

The labs use [superheroicons](../../../apps/gpui/crates/conn-assets/assets/icons/superhero/PROVENANCE.md). The 24px checklist and file labels are copies of the solid set.
