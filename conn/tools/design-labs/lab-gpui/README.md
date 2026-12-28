# Conn desktop design lab

From `conn/` (`cd conn` at the monorepo root), run `npm ci` in `tools/design-labs`, then `npm run lab:gpui` and open http://127.0.0.1:5800/.
`npm run lab:ios` serves the iPhone lab on port 5801. Both use local fixtures and share helpers in `lab-shared/`.
The mock in `src/mock` renders the GPUI shell with local thread and task fixtures.
Its dark palette and 16px icons come from the native client. Composer messages
stay in the page and never start an agent run.

The default is the conversation with the right panel closed. Use `?panel=tasks`,
`?panel=files`, `?panel=pull-requests`, `?panel=devices`, `?panel=database`, `?panel=mcp`, `?panel=api`, or `?panel=mission-control` to open a panel. Use `?theme=light` for the light appearance. Select a
thread to update the link, or pass its fixture ID in `?thread=`.

## Shell

The thread list, the thread and the right panel are separate cards on the outer shell. Values are CSS pixels; the variables sit at the top of `.desktop` in `desktop.css`.

- **Spacing:** 4px from the window's edge (`--shell-inset`), and the same 4px between cards (`--panel-gap`). The gap is the outer shell itself, without a line, also in the 44px header band.
- **Corners:** 24px at the top of every card (`--shell-radius`), 14px at the bottom (`--shell-bottom-radius`), concentric with the 18px window corner. That is the native macOS corner (`ShellGeometry` in `crates/conn-theme/src/lib.rs`), which the framed window draws too. Every side has the same 0.5px edge.
- **Resizing:** drag the gap or up to 4px of the card on either side. A stripe fills the gap on hover and keyboard focus.
- **Narrow window** (below 760px): the thread list and the right panel lie over the thread on their own piece of the outer shell, at a fixed width.
- **Compare** in the State inspector: `state.shell.panels=current` shows what the Mac app draws today, joined columns with 1px dividers and corners on exposed sides only. `state.shell.panelGap=2px` brings the separate cards closer together, and `state.shell.bottomCorners=24px` gives them equal corners.

## Panel references

- [Files walkthrough](http://127.0.0.1:5800/?thread=files-walkthrough&panel=files&file=app/Http/Controllers/OrderController.php&start=16&end=20). Command-click a PHP symbol or Laravel view, or focus it and press Enter. Select text in the editor, then choose Add selection. Right-click a tree row for its menu. The source link in chat reveals the Blade template.
- [Mission Control](http://127.0.0.1:5800/?panel=mission-control). Tasks and Pull requests work, the other sections are only listed. The detail pages show the [redesign](#mission-control-detail-pages); `state.mission-control.pages=current` shows the shipped ones. `view` is the section (`tasks`, `pull-requests`), `item` what is open in it, `section` that item's tab, `file` the file of the Code tab. The State inspector's Mission Control section opens each state: a task that [contradicts itself](http://127.0.0.1:5800/?panel=mission-control&view=tasks&item=503), waits for checks (`476`), asks a question (`459`), is deployed (`465`) or failed (`468`), is still to do (`474`) or blocked by another task (`478`), and pull requests with checks running, ready, failing, with conflicts, draft, merged and with a very long title. `missionControlTasks.ts` and `pullRequestFixture.ts` hold them. The shipped pull request page is a port of `apps/gpui/panels/pull-request`; it lays out for a phone up to 640px of page width, as that panel does. Mission Control opens maximized; `state.shell.panel=normal|maximized` holds the right panel's size, for every panel ([navigation](#mission-control-navigation)). The task page's values and what is still a guess are in [Mission Control task page](#mission-control-task-page).
- [Pull requests](http://127.0.0.1:5800/?panel=pull-requests), its [Closed view](http://127.0.0.1:5800/?panel=pull-requests&section=closed) ([design](#pull-request-overview-design)) and [PR #1931 changed files](http://127.0.0.1:5800/?panel=pull-requests&item=hardimpactdev%2Forbit%231931&section=code).
- [Thread details](http://127.0.0.1:5800/?thread=stalled-threads&details=1) and [task ORB-287 objectives](http://127.0.0.1:5800/?thread=stalled-threads&panel=tasks&item=476&section=objectives).

- [Tasks overview](http://127.0.0.1:5800/?panel=tasks). Open a statistic for its history or use board settings to change the period. Fixtures live in `tasksFixture.ts`: cards show the per-project ID (`ORB-287`), `?item=` takes the database ID (`476`), and search finds either. ORB-287 waits for its checks; `state.tasks.instance=awake|asleep|waking` (default `asleep`) switches its instance, which its card badge and the detail page's Instance row show. Hover ORB-294, ORB-295 or ORB-281 for the error callout; the rules are in [Tasks board design](#tasks-board-design).
- Slimmer thread: beside an open right panel the thread keeps at least 280px (`--thread-min` in `desktop.css`). The panel gives way first, also below its own 360px in a small window, and the resize handle stops at that limit and responds at once when dragged back.
- [Devices](http://127.0.0.1:5800/?panel=devices). Orbit per-node Devices (`devicesFixture.ts`). Each Mac node has two independent switches, **Screen** (Remote Control of its desktop) and **Simulators** (iOS simulators, connected iPhones, Android emulators); Orbit Mac VMs always have both on. Use `?devices-state=` to jump to a state: `list` (default: `node-2` with Screen and Simulators, `node-3` with Screen only, `node-4` off, then the Mac VMs; `&state.devices.node3Simulators=needs+Xcode` turns on node-3's Simulators without Xcode), `no-devices` ("Turn on a Mac" with both switches per Mac), `enabling` (Simulators installing on `node-2` while Screen is on), `needs-xcode` (`node-3` Simulators waiting for Xcode; Screen and Android still work), `node-offline` (`node-3` away with its last-seen time), `manage` (both switches per Mac, readiness per switch, tool versions and agent access under Simulators), plus workspace states `stream`, `stream-tools`, `vm-stream`, `loading`, `stream-error`. Legacy pre-Orbit states remain available for comparison under `legacy-list`, `legacy-list-warnings`, `legacy-empty`, `legacy-setup`, `legacy-error`, and `legacy-hosts`. Every state composes the shared layout primitives (toolbar, banner, section, card, row, status label, button group, segmented control) whose spacing, sizing and contrast rules head `DevicesPanel.css`.
- [Database](http://127.0.0.1:5800/?panel=database). Browse tables and run read-only SQL against the local fixture.
- [MCP inspector](http://127.0.0.1:5800/?panel=mcp). Call a fixture tool, read a resource, or get a prompt and inspect the protocol log.
- [API client](http://127.0.0.1:5800/?panel=api). Send a saved fixture request and inspect its response headers and Laravel Toolbar data.

## Tasks board design

The reference for the real board. Values are CSS pixels.

- **Lanes:** Backlog, To do, In progress, Done. Review, checks and the wait to merge stay in In progress. Each lane is at least 220px wide, lanes share extra width equally, 8px gap and 8px padding around them (the same below the lanes as beside the last one). A lane fills the height under the statistics: 12px radius, 6px padding, a fixed 28px header with its name and count, and only its cards scroll. Cards fade out over 24px at an edge with more to show (a mask, never at an edge with nothing more). No scrollbars; the board scrolls sideways when lanes do not fit, and as a whole only when the panel is shorter than a 256px lane area.
- **Card:** 8px 10px padding, 6px gap, 8px radius, 6px between cards. Top line (12px, muted): project mark with its badge, project ID, and the lane time on the right, replaced by the machine name while the card is hovered or focused. Title (14px/20px). Bottom line (12px, muted): objectives, tokens, line diff, pull request (icon and number, opens the pull request). A value without data is left out with its separator.
- **Badge** (the sidebar's, 10px in a 1.5px cut-out on the mark's top-right corner; first match wins): a question or approval (amber, "Needs you · …"); a real error (red, "Needs attention" while running, "Failed" once ended); waiting for checks (pending or failing) or for the merge (checks passed), by the instance: asleep (muted moon, "Asleep · waiting for checks" or "Asleep · waiting to merge"), awake (muted clock, "Waiting for checks" or "Waiting to merge"), waking (muted clock, "Waking"); an agent working or reviewing (blue turning circle, "Working"). Backlog, To do and completed tasks have none. Repairs Orbit handles itself (merge conflicts, a merge not ready, checks being repaired) only show Working or the moon.
- **Time:** Backlog since created, To do since it moved there, In progress since it started (review, checks and sleep do not reset it), Done from start to merge, or to completion for a task without code ("Completed in …", "Failed after …"). Format `12m`, `3h 20m`, `2d 4h`.
- **Numbers:** below 1,000 in full; then K or M with one decimal, rounded down, no `.0` (`1.1K`, `999.9K`, `2K`, `12.4M`). Line diff `+842 −113`. Tooltips and labels give exact values.
- **Fit rule** for the bottom line: tighten the gap between values from 4px to 3px, then hide the tokens, then the line diff. Objectives and the pull request always stay; nothing wraps and no number is cut. Hidden values stay in the accessible description and on the detail page.
- **Error callout:** on hover or keyboard focus on an error card, after 100ms (none when moving from another error card), only the short cause. Over the pull request number or another value with its own tooltip, that tooltip shows instead. White 12px/16px semibold text on the badge red deepened to 4.5:1 (`oklch(0.59 0.2 23.47)` dark, `oklch(0.59 0.205 25.33)` light). Width follows the text, at most 220px or the card's width, centred on the card and kept 8px inside the window. 26px body, 10px side padding, cap height centred (`text-box: trim-both cap alphabetic`), 7px radius, arrow 12×6px with a 1.5px tip at the card's centre, tip 3px above the card (below it, pointing up, when there is no room). Shadow `0 1px 2px rgb(0 0 0 / .35), 0 6px 16px -4px rgb(0 0 0 / .45)`. In over 140ms (`cubic-bezier(0.16, 1, 0.3, 1)`, fade, rise 4px, scale from 0.97 at the arrow tip), out over 90ms; a fade only with reduced motion. It never takes the pointer and closes on leave, scroll, pointer down and Escape. The detail page shows the cause, and the explanation when there is one.

## Pull request overview design

The reference for the shipped overview, in `?panel=pull-requests` and in Mission Control. It follows its own page width. Values are CSS pixels.

- **Toolbar:** 32px pills, 8px padding and gap, a hairline below. In order: the open choices with their count (a menu), 6px, Closed, the search field (the remaining width, at least 140px), Project, Author, and Clear once two of project, author and search are set. Below 640px the search takes its own line above the rest, which never wraps. Below 400px an unused filter is a round icon. `section` holds the view: `closed`, `draft`, `in-progress`, `checks-passed`, `checks-failed`, or nothing for all open.
- **List:** flat, edge to edge, one hairline between rows, no groups; only the list scrolls. Hover and keyboard focus tint the row with 5% of the foreground.
- **Row from 600px:** `16px | 1fr | auto`, gaps 12px and 2px, padding 10px 8px. The project's letter with its state badge; title (14px/20px) and age; then `owner/repo · #number · author · checks · Conflicts · review` (12px/20px) and the line diff. When that line does not fit, the owner shortens first, then the author, which then goes.
- **Row below 600px:** a title of up to two lines beside the age; repository, number and author with the diff; checks, Conflicts and review on a line of their own when there are any. Column gap 10px.
- **Values:** checks read `4/12`, or `Failures` once one fails, always muted. Conflicts and Changes requested are amber, Approved is green, Review required is muted. A missing value leaves no gap.

## Mission Control navigation

Measured on the running app (`MissionControlNav.tsx`). Values are CSS pixels; "panel width" is the panel's own.

- **Groups:** Dashboard, then Infrastructure (Nodes, Routes, Firewall, Runners), Workloads (Tasks, Pull requests, Projects, Instances, Processes, Schedules, Databases), History (Operations, Activity) and Extensions (AI router, while it is on). Only Tasks and Pull requests open in the lab; the others look the same.
- **Sidebar, from 720px of panel width:** 208px with its 1px hairline, 8px padding, the panel's full height, its own scroll, no background. Rows are 32px, padding 0 14px, 8px gap, 13px/20px, 14px icon, icon and label in the foreground colour, without a gap inside a group. Only a background marks the current row: 6% white, 4% black in light. Headings are 12px/16px, muted, padding 10px 14px 2px, with 2px around them. Nothing stands above the content.
- **Bar, below 720px:** 49px with its hairline, 8px padding and gap: a round 32px button with the `list` icon, the section's name, and a round 32px button with the live dot. The list button opens a 200px menu with the same groups: 28px items, 5px radius, a hairline and a 12px heading between groups. It closes on Escape, on a press outside and after a choice.
- **Pills** (the lab's change; the app has an 8px radius): a sidebar row is fully rounded while it is active, hovered or focused. The first row stands exactly 8px from the panel's top and left edge, so its 16px corner is concentric with the panel's 24px corner. The menu of a narrow panel keeps its 5px items.
- **Counts:** 11px, muted, at the row's end. A 6px amber or red dot before the total marks a section with a problem. Pull requests shows the overview's Open count.

## Mission Control task page

The shipped page, in the lab with `state.mission-control.pages=current`; its redesign is in [Mission Control detail pages](#mission-control-detail-pages). Mission Control's code is not in this repository. Values are CSS pixels.

- **Delivery heading:** 13px medium, muted, 14px above and 8px below.
- **Revision card:** 1px hairline, 8px radius, padding 8px 10px, 6px gap, 13px/18px text. Its header holds "Revision 1" (regular, foreground), the muted mono SHA, a pill (11px, padding 0 6px) and the muted age at the right. The pill is "Current" in info on 14% info, or a neutral "Superseded".
- **Order:** the newest revision comes first and is open. Older ones are collapsed at 80% opacity with their header and a short summary; a click shows their stages at full opacity (ATL-14, `?item=465`).
- **Stages:** one-line chips in `repeat(auto-fill, minmax(132px, 1fr))` with a 4px gap: a 12px icon, the label (foreground, never shortened) and the state (in the tone's colour, ends in an ellipsis). 5px gap, padding 2px 6px, 6px radius, no border.
- **Tones:** 12% of the success, info, warning or danger colour behind the chip, and that colour for icon and state. Pending is muted on the control background. Not applicable and Superseded are transparent with a 1px dashed hairline.
- **Icons:** passed tick, active dashed circle with a dot, warning question mark, failed error circle, pending and not applicable dashed circle. PR draws its pull request in its state's colour, green while open.
- **Instance row:** name, machine and state in the foreground colour; an alarming state is red (ORB-295, `?item=489`).

Still a guess:

- **Delivery:** the summary's words ("Review failed · Checks passed") and that it hides once the stages show, 8px between cards, the merge icon for a merged pull request, and the dashed circle for Superseded.
- **Agents, Evidence and the prompts under the actions** follow the Tasks panel this repository held until 20 December 2026 (`c1e5b5f82^:conn/apps/gpui/panels/tasks`).
- **Words of the task that waits for checks:** "Waiting for checks" and "Checks have not passed".

## Mission Control detail pages

The redesign of the task and the pull request page. Both answer "what is happening?" first and are built from the same parts (`MissionControlPage.tsx`, `MissionControlProperties.tsx`, `MissionControlMenu.tsx`, `MissionControlBreadcrumb.tsx`, `PillButton.tsx`). The standalone `?panel=tasks` and `?panel=pull-requests` pages keep the shipped look. Values are CSS pixels.

- **Order:** breadcrumbs with the live status, title with its actions, what needs saying (an error, a question, a confirmation or its result), properties, tabs. Everything starts on one inset, 20px or 16px below 560px of page width. The title, the properties, the delivery line and the tabs stand 20px apart. The breadcrumbs and the tabs stay in sight while the page scrolls.
- **Breadcrumbs:** plain text, `Tasks / ORB-303` and `Pull requests / #1931`. The first word is a link to the list: muted, foreground on hover, 28px high to click. The current item is medium weight. No database ID. Below 720px of panel width the section bar holds them in place of the section's name, between its list button and its live dot, so there is one bar; when it gets tight the list's name is cut first. The board and the overview keep the section's name.
- **Actions:** in a "⋯" menu at the end of the title's first line. On a task: what Orbit offers (never Start while it runs), then copying its ID and branch name, then Cancel task in red. A pull request has the Merge button with its methods before the menu; when it cannot be merged the button is off and its tooltip says why, in the order a person would solve it.
- **Buttons** are all one component, `PillButton`: the pill of the overview's toolbar, 32px high, 28px inside a tab or an edit form, 24px beside a value. A button with only an icon is a circle. Merge and its method menu are one pill split by a hairline (`PillGroup`): the outer ends are round, the inner edges straight. The "⋯" button is 32px as well and shows its circle on hover, focus and while its menu is open; its dots, not the circle, end on the page's inset. Hover, focus and disabled keep the shape. Menus and their items, text fields and cards keep their own radius.
- **Properties:** icon, muted label and value on one line, 14px/20px, at every width. Rows are 34px apart as on the shipped pages (28px and a 6px gap), whatever stands in them. The label column is 120px, or its longest label. A property without a value has no row. A long value ends in an ellipsis, labels that do not fit become `+3`, and tooltips have the rest. A value that leads somewhere gets a background on hover.
- **Property icons** (`PropertyIcon`): one optical size in one 16px slot. The glyphs that fill their box (such as agent, check-circle, clock, error-circle and users) are drawn at 14px, which makes their longest side 12px like the others'; the short map is in `MissionControlProperties.tsx`. A badly drawn glyph is fixed in the icon library, never here. The slot starts 2.5px left of the title, so the shapes stand on its edge, and its centre is on the middle of the label's lowercase letters. `state.mission-control.propertyIcons=balanced|original|none` compares this with the shipped look and with labels alone.
- **States** have one map from state to icon and colour (`STATES` in `MissionControlProperties.tsx`), used by the properties, the delivery line and every tab: passed is a green check-circle (a bare tick in the delivery line), running a blue dashed circle with a dot (it turns for an agent at work), waiting a muted hollow circle, failed a red error-circle, skipped a muted dash. Amber needs a look, purple is merged. All stand in the 16px slot at the property icons' size. A state that nothing happens in (To do, Backlog) has no icon.
- **Icons in the tabs** share the property list's columns: Checks, Timeline and Objectives draw them under the property icons, and their text starts where the property labels start. A check row is 14px/20px with 12px above and below; its divider starts on the page's inset. Provider marks keep their own size.
- **Task properties:** Status (one state in plain words, such as "Working · fixing review findings"), Attention (who asks, and since when; the question itself is under the title), Blocked by (another task it waits for), Instance (`node-2 · Awake`), Pull request, Changes, Usage (`4.1M tokens · $12.88`). Generated names such as `task-1325-<32 digits>` are only in tooltips and copies.
- **Delivery** is one line of stages joined by hairlines: a green tick for passed, blue for under way, red for failed, a hollow circle for what is still to come, a dash for what never happened. Only a stage under way or failed adds a word. Details, times and commits are in tooltips; Review opens Evidence, Checks and PR open the pull request. A second revision adds "Revision 2 · 31m ago" and folds the older ones under "1 earlier revision".
- **Review and Checks are always in the line**, Review first. Only Preview, Deploy and Verify are left out where a project has none. Review is waiting ("Not reviewed yet"), "Review In progress" while the reviewer works, approved (a tick, "Approved" in the tooltip), "Review Changes requested" in red, or a dash when the revision merged without one ("Merged without a review"). An approval on the pull request itself counts too. Checks wait ("Not started") until something is recorded, and show `4/12` while the pull request still runs them. The Status row reads the same `reviewState` (`missionControlStatus.ts`), so the two cannot disagree. "Task review" in the State inspector has all five.
- **When the line does not fit** it takes the first step that does: every label; only the stages with a word keep theirs, or the last one reached when none has a word; "Changes requested" becomes "Changes"; only the word that matters most stays. The hairlines stand closer below 720px of page width and the text is 12px below 640px. "Changes requested" is whole from 434px.
- **Pull request properties:** Status, Task, Checks, Review, Changes, Branch, Author, Repository, Labels. Conflicts stand in amber beside the status; how far the branch is behind stands at Update branch in the menu. Task and Pull request link the two pages to each other.
- **Status pill** (`StatePill`, 20px high like a label, 12px medium): the theme's near-black (`#0d0f12` dark, `#27272a` light) on the solid state colour. Fills and contrast, dark then light: Open `#00bc7d` 7.8 and 6.0, Draft `#8e9092` 6.0 and `#9999a1` 5.3, Merged `#bb97e9` 8.0 and 6.2, Closed `#fb414a` 5.4 and `#ff6761` 5.2. In light, Draft, Merged and Closed are lighter than their tokens to stay above 4.5:1.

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
