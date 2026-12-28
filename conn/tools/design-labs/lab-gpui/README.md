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
- **Badge** (a [state icon](#mission-control-parts) in a 13px cut-out on the mark's top-right corner; first match wins): a question or approval (amber, "Needs you · …"); a real error (red, "Needs attention" while running, "Failed" once ended); waiting for checks (pending or failing) or for the merge (checks passed), by the instance: asleep (muted moon, "Asleep · waiting for checks" or "Asleep · waiting to merge"), awake (muted clock, "Waiting for checks" or "Waiting to merge"), waking (muted clock, "Waking"); an agent working or reviewing (blue turning circle, "Working"). Backlog, To do and completed tasks have none. Repairs Orbit handles itself (merge conflicts, a merge not ready, checks being repaired) only show Working or the moon.
- **Time:** Backlog since created, To do since it moved there, In progress since it started (review, checks and sleep do not reset it), Done from start to merge, or to completion for a task without code ("Completed in …", "Failed after …"). Format `12m`, `3h 20m`, `2d 4h`.
- **Numbers:** below 1,000 in full; then K or M with one decimal, rounded down, no `.0` (`1.1K`, `999.9K`, `2K`, `12.4M`). Line diff `+842 −113`. Tooltips and labels give exact values.
- **Fit rule** for the bottom line: tighten the gap between values from 4px to 3px, then hide the tokens, then the line diff. Objectives and the pull request always stay; nothing wraps and no number is cut. Hidden values stay in the accessible description and on the detail page.
- **Error callout:** on hover or keyboard focus on an error card, after 100ms (none when moving from another error card), only the short cause. Over the pull request number or another value with its own tooltip, that tooltip shows instead. White 12px/20px medium text on the badge red deepened to 4.5:1 (`oklch(0.59 0.2 23.47)` dark, `oklch(0.59 0.205 25.33)` light). Width follows the text, at most 220px or the card's width, centred on the card and kept 8px inside the window. 26px body, 10px side padding, cap height centred (`text-box: trim-both cap alphabetic`), 8px radius, arrow 12×6px with a 1.5px tip at the card's centre, tip 3px above the card (below it, pointing up, when there is no room). Shadow `0 1px 2px rgb(0 0 0 / .35), 0 6px 16px -4px rgb(0 0 0 / .45)`. In over 140ms (`cubic-bezier(0.16, 1, 0.3, 1)`, fade, rise 4px, scale from 0.97 at the arrow tip), out over 90ms; a fade only with reduced motion. It never takes the pointer and closes on leave, scroll, pointer down and Escape. The detail page shows the cause, and the explanation when there is one.

## Pull request overview design

The reference for the shipped overview, in `?panel=pull-requests` and in Mission Control. It follows its own page width. Values are CSS pixels.

- **Toolbar:** Buttons and a search field from [the parts](#mission-control-parts), 8px padding and gap, a hairline below. The choice in use is filled, the others are muted. In order: the open choices with their count (a menu), 6px, Closed, the search field (the remaining width, at least 140px), Project, Author, and Clear once two of project, author and search are set. Below 640px the search takes its own line above the rest, which never wraps. Below 400px an unused filter is an Icon button. `section` holds the view: `closed`, `draft`, `in-progress`, `checks-passed`, `checks-failed`, or nothing for all open.
- **List:** flat, edge to edge, one hairline between rows, no groups; only the list scrolls. Hover and keyboard focus tint the row with 5% of the foreground.
- **Row from 600px:** `16px | 1fr | auto`, gaps 12px and 2px, padding 10px 8px. The project's letter with its state badge; title (14px/20px) and age; then `owner/repo · #number · author · checks · Conflicts · review` (12px/20px) and the line diff. When that line does not fit, the owner shortens first, then the author, which then goes.
- **Row below 600px:** a title of up to two lines beside the age; repository, number and author with the diff; checks, Conflicts and review on a line of their own when there are any. Column gap 10px.
- **Values:** checks read `4/12`, or `Failures` once one fails, always muted. Changes requested is red, Conflicts is amber, Approved is green, Review required is muted: the colours these words have on every page (`REVIEWS`, `toneOf`). A missing value leaves no gap.

## Mission Control navigation

Measured on the running app (`MissionControlNav.tsx`). Values are CSS pixels; "panel width" is the panel's own.

- **Groups:** Dashboard, then Infrastructure (Nodes, Routes, Firewall, Runners), Workloads (Tasks, Pull requests, Projects, Instances, Processes, Schedules, Databases), History (Operations, Activity) and Extensions (AI router, while it is on). Only Tasks and Pull requests open in the lab; the others look the same.
- **Sidebar, from 720px of panel width:** 208px with its 1px hairline, 8px padding, the panel's full height, its own scroll, no background. Rows are 32px, padding 0 14px, 8px gap, 13px/20px, 14px icon, icon and label in the foreground colour, without a gap inside a group. Only a background marks the current row: 6% white, 4% black in light. Headings are 12px/20px, muted, padding 8px 14px 0, with 2px around them. Nothing stands above the content.
- **Bar, below 720px:** 49px with its hairline, 8px padding and gap: an Icon button with the `list` icon and the section's name. The list button opens a 200px menu with the same groups, a hairline and a heading between them. It closes on Escape, on a press outside and after a choice.
- **Pills** (the lab's change; the app has an 8px radius): a sidebar row is fully rounded while it is active, hovered or focused. The first row stands exactly 8px from the panel's top and left edge, so its 16px corner is concentric with the panel's 24px corner.
- **Counts:** 12px/20px, muted, at the row's end. A 6px amber or red dot before the total marks a section with a problem. Pull requests shows the overview's Open count.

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

## Mission Control parts

Every page of Mission Control is built from this list and nothing else: the board, the overview, both detail pages and what they show when they are empty. Values are CSS pixels, sizes include the border.

1. **Button** (`Button`): a 32px pill, 1px border, control fill, 13/20 medium, an optional 14px icon, a chevron when it opens a menu. A variant changes its colours only: default, primary (accent), destructive (red). A choice that is on is filled, one that is off is muted. One that cannot be used now keeps its place, loses its variant's colour, and says why in its tooltip.
2. **Icon button** (`IconButton`): a 32px circle, 1px border, control fill, 16px icon. "⋯", every filter, the file list, and any other action with only an icon.
3. **Inline icon button** (`InlineIconButton`): a 24px circle without a border or a fill, 14px muted icon, a fill on hover. Only directly beside a value: edit, copy, add a reaction.
4. **Menu** (`Menu`), 12px corners and 28px items with 8px corners; **prompt** (`usePrompt`), a question under the title with what it does first and "Not now" second; **fields** (`SearchField`: a 32px pill like a Button; `TextArea`: 12px corners); **checkbox** (`Checkbox`), drawn as the state it is, with 24px to click. Two menu buttons never stand beside each other.
5. **Row** (`Rows`, `Row`): checks, files, agents, evidence, objectives and the timeline. 12px above and below, so 44px with one line. Its icon stands under the property icons, its words start where their labels do, a line from inset to inset divides it from the row above, and what belongs to its end stands on the right inset. A row that opens something gets an 8px corner fill that reaches 8px past both insets.
6. **Text:** the title 18/24 medium; property text, rows and written text 14/20; controls, tabs, breadcrumbs and secondary words 13/20; small print, counts and code 12/20. Regular and medium only, in Markdown too (`Prose`).
7. **Spacing** goes in steps of 4. A tab that has a toolbar (`TabToolbar`) has it 56px high: what the tab holds on the left, buttons on the right. A tab has no second row of buttons. The buttons, times, durations, agents' states and "⋯" end on one line, the page's inset, letter for letter. Pages draw no scrollbar, so nothing moves from one tab to the next.
8. **Corners:** pills and circles for controls, 8px for a row's fill and small boxes, 12px for cards, menus and text areas.
9. **State** (`StateIcon`): a state goes in, and the component alone decides glyph, colour, size and motion. Passed is a green check-circle; running a blue dashed circle that turns, and means that something works on it right now; waiting a hollow circle; paused a clock; failed a red error-circle; a question an amber one; skipped a dash. A state's words have its colour, or stand behind its icon, and the same word has the same colour on every page. A pull request has its own icon: green while open, amber in the merge queue, purple when merged, red when closed. A badge (`StateBadge`) is the same at a smaller size.
10. **Icon size** is the drawn shape, not the box (`Glyph`). The library's glyphs fill their 16 units differently, so each one is measured from its SVG at its first use and scaled until its longest side is exactly 12px in a 16px slot, or 9px in a badge. This holds for the states, the property icons and the timeline's signs. There is no size to choose, and no SVG of the library is edited.
11. **Edit in place** (`EditableTitle`, `EditableProse`): a click turns text into its source where it stands, and nothing moves. A light fill and the text cursor show it on hover; Tab reaches it. The title is saved by Enter or a click outside; the description by Save or ⌘Enter, and a click outside keeps its draft. Escape goes back. Links, checkboxes and a selection keep their own clicks. The new text shows while it is saved, and stays as a draft with an error when it could not be. `state.mission-control.saving=works|slow|fails` shows each.
12. **Connection** (`ConnectionStatus`): being live is normal, so nothing says it. Only while a page is not live, "Reconnecting" or "Offline · 2m old" stands at the right end of its top bar; it opens what happened and "Try again now". `state.mission-control.connection=live|reconnecting|offline`.

**`merge-queue` is a draft.** The icon library has no glyph for the merge queue, so the lab draws one: `src/mock/icons/merge-queue.svg`, a branch whose nodes wait in line at the target, on the grid of `pull-request` and `merge` (2-unit nodes, 1.5-unit lines, round ends). It still has to go into the library, and leaves the lab then.

`npm run check:mission-control` proves this list. It starts the lab, opens every page, tab, menu, prompt and state, wide and narrow, dark and light, reads what the browser drew, and fails on anything else. Its few exceptions stand on top of the script (`scripts/check-mission-control.mjs`) with their reasons. It takes about a minute; add a word such as `board` or `318` to check only what has it in its name, or the address of a lab that already runs. It needs Chrome (`CHROME_PATH`).

## Mission Control detail pages

The redesign of the task and the pull request page. Both answer "what is happening?" first, and are built from [the parts](#mission-control-parts). The standalone `?panel=tasks` and `?panel=pull-requests` pages keep the shipped look.

- **Order:** breadcrumbs, title with its actions, what needs saying (an error, a question, a prompt or its result), properties, tabs. Everything starts on one inset, 20px, or 16px below 560px of page width. The title, the properties, the delivery line and the tabs stand 20px apart. The breadcrumbs and the tabs stay in sight while the page scrolls.
- **Breadcrumbs:** plain text, `Tasks / ORB-303` and `Pull requests / #1931`. The first word is a link to the list: muted, foreground on hover, 28px high to click. The current item is medium weight. No database ID. Below 720px of panel width the section bar holds them in place of the section's name, beside its list button, so there is one bar; when it gets tight the list's name is cut first. The board and the overview keep the section's name.
- **Actions** stand at the right of the title, in this order, and nothing is in two places. A pull request: **Open in browser** (an Icon button below 560px of page width), then **the one thing to do** as the primary Button (Merge while open, Ready for review on a draft, Approve workflows while they wait for it, Reopen when closed, nothing when merged or queued), then "⋯" with what is left: Remove from queue, Convert to draft, auto-merge, a first reviewer or label, and Close in red; Revert and Delete branch once merged. Without anything left there is no "⋯". Merge asks first, with the project's usual method chosen; while it is not possible it says why, in the order a person would solve it. A task: Start, Retry or Answer when it needs that from a person, and nothing while it simply runs; the rest in "⋯", Cancel task in red.
- **Without permission** (`state.mission-control.access=read only`) nothing can be edited, the main action is off, and there is no "⋯".
- **Properties:** icon, muted label and value on one line, at every width, 34px from row to row (28px and a 6px gap). The label column is 120px, or its longest label. A property without a value has no row. A long value ends in an ellipsis; quiet words after it (`More`) give way first, and go when less than a word would be left; labels that do not fit become `+3`, and tooltips have the rest. A value that leads somewhere gets a fill on hover. `state.mission-control.propertyIcons=balanced|original|none` compares the icons with the shipped ones and with labels alone.
- **Tabs** (`DetailTabs`) say how much they hold, always muted: `Objectives 2/2`, `Agents 2`, `Evidence 4`; `Checks 4/12` as the Checks property counts (skipped ones left out), `Timeline 4` (all comments, those in review threads included), `Code 2`. Nothing to count, no counter. The words of two tabs stand 24px apart and the line under the open one is as wide as its words. The tabs move together down to 360px, then the row scrolls.
- **Task properties:** Status (one state in plain words, such as "Working · fixing review findings"), Attention (who asks, and since when; the question itself is under the title), Blocked by (another task it waits for), Instance (`node-2 · Awake`), Pull request, Changes, Usage (`4.1M tokens · $12.88`). Generated names such as `task-1325-<32 digits>` are only in tooltips and copies.
- **Delivery** is one line of stages joined by hairlines, each with its state's icon; the PR stage has the pull request's. Only a stage under way, failed or open adds a word. Details, times and commits are in tooltips; Review opens Evidence, Checks and PR open the pull request. A second revision adds "Revision 2 · 31m ago" and folds the older ones under "1 earlier revision".
- **Review and Checks are always in the line**, Review first. Only Preview, Deploy and Verify are left out where a project has none. Review is waiting ("Not reviewed yet"), "Review In progress" while the reviewer works, approved ("Approved" in the tooltip), "Review Changes requested" in red, or a dash when the revision merged without one ("Merged without a review"). An approval on the pull request itself counts too. Checks wait ("Not started") until something is recorded, and show `4/12` while the pull request still runs them. The Status row reads the same `reviewState` (`missionControlStatus.ts`), so the two cannot disagree. "Task review" in the State inspector has all five.
- **When the line does not fit** it takes the first step that does: every label; only the stages with a word keep theirs, or the last one reached when none has a word; "Changes requested" becomes "Changes"; only the word that matters most stays. The hairlines stand closer below 720px of page width and the text is 12px below 640px. "Changes requested" is whole from 434px.
- **Pull request properties:** Status, Task, Checks, Review, Changes, Branch, Author, Repository, Labels. Conflicts stand in amber beside the status; a branch that is behind says how far, with Update beside it (`fix/late-receivers → main · 3 behind`). Task and Pull request link the two pages to each other.
- **Merge queue:** a queued pull request is still open. It has the queue's icon wherever it shows: the overview's badge (with `In merge queue · 2nd` in place of the review), the board's card, the task's Pull request row, the Status pill with "2nd in line", and the Queue stage. The overview's Open menu lists them under In merge queue.
- **Code:** the files, and the review threads of the open one beside them from 880px of page width, under them below that. Mark as viewed and Open in Code stand in the tab's toolbar, as icons below 560px. The open file is named once: by its row, or by the toolbar while the list is closed. The lab draws no patch; the file opens in Conn's own Code view.
- **Status pill** (`StatePill`, 20px high like a label, 12px medium): the theme's near-black (`#0d0f12` dark, `#27272a` light) on the solid state colour. Fills and contrast, dark then light: Open `#00bc7d` 7.8 and 6.0, Draft `#8e9092` 6.0 and `#9999a1` 5.3, In merge queue `#ffb900` 11.1 and 8.6, Merged `#bb97e9` 8.0 and 6.2, Closed `#fb414a` 5.4 and `#ff6761` 5.2. In light, Draft, Merged and Closed are lighter than their tokens to stay above 4.5:1.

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
