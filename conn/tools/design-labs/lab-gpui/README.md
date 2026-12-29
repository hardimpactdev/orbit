# Conn desktop design lab

From `conn/` (`cd conn` at the monorepo root), run `npm ci` in `tools/design-labs`, then `npm run lab:gpui` and open http://127.0.0.1:5800/.
`npm run lab:ios` serves the iPhone lab on port 5801. Both use local fixtures and share helpers in `lab-shared/`.
The mock in `src/mock` renders the GPUI shell with local thread and task fixtures.
Its dark palette and 16px icons come from the native client. Composer messages
stay in the page and never start an agent run.

The default is the conversation with the right panel closed. Use `?panel=browser`, `?panel=database`,
`?panel=terminal`, `?panel=files`, `?panel=diff`, `?panel=pull-requests`, `?panel=devices`, `?panel=tasks`, `?panel=mcp`, `?panel=api`, or `?panel=mission-control` to open a panel. Use `?theme=light` for the light appearance. Select a
thread to update the link, or pass its fixture ID in `?thread=`.

## Panel references

- [Files walkthrough](http://127.0.0.1:5800/?thread=files-walkthrough&panel=files&file=app/Http/Controllers/OrderController.php&start=16&end=20). Command-click a PHP symbol or Laravel view, or focus it and press Enter. Select text in the editor, then choose Add selection. Right-click a tree row for its menu. The source link in chat reveals the Blade template.
- [Mission Control](http://127.0.0.1:5800/?panel=mission-control), the design to build from: [Mission Control pages](#mission-control-pages). In the URL `view` is the section (`tasks`, `pull-requests`), `item` what is open in it, `section` that item's tab and `file` the file of the Code tab. The State inspector's Mission Control section opens every state of a task, of its review and of a pull request; their fixtures are in `missionControlTasks.ts`, `tasksFixture.ts` and `pullRequestFixture.ts`. It opens maximized (`state.shell.panel=normal|maximized`). `state.mission-control.pages=current` shows the detail pages that ship today and `state.mission-control.propertyIcons=original|none` other property icons, to compare; nothing below describes those.
- [Pull requests](http://127.0.0.1:5800/?panel=pull-requests), its [Closed view](http://127.0.0.1:5800/?panel=pull-requests&section=closed) ([design](#overview)) and [PR #1931 changed files](http://127.0.0.1:5800/?panel=pull-requests&item=example-org%2Forbit%231931&section=code).
- [Thread details](http://127.0.0.1:5800/?thread=stalled-threads&details=1) and [task ORB-287 objectives](http://127.0.0.1:5800/?thread=stalled-threads&panel=tasks&item=476&section=objectives).

- [Tasks overview](http://127.0.0.1:5800/?panel=tasks). Open a statistic for its history or change the period in the bar. Fixtures live in `tasksFixture.ts`: cards show the per-project ID (`ORB-287`), `?item=` takes the database ID (`476`), and search finds either. ORB-287 waits for its checks; `state.tasks.instance=awake|asleep|waking` (default `asleep`) switches its instance, which its card badge and the detail page's Instance row show. Hover ORB-294, ORB-295 or ORB-281 for the error callout; the rules are in [Board](#board).
- Slimmer thread: beside an open right panel the thread keeps at least 280px (`--thread-min` in `desktop.css`). The panel gives way first, also below its own 360px in a small window, and the resize handle stops at that limit and responds at once when dragged back.
- [Devices](http://127.0.0.1:5800/?panel=devices). Orbit per-node Devices (`devicesFixture.ts`). Each Mac node has two independent switches, **Screen** (Remote Control of its desktop) and **Simulators** (iOS simulators, connected iPhones, Android emulators); Orbit Mac VMs always have both on. Use `?devices-state=` to jump to a state: `list` (default: `node-2` with Screen and Simulators, `node-3` with Screen only, `node-4` off and so not listed, then the Mac VMs; a Mac is turned on only on the manage page, and with all off the list is "Turn on a Mac"; `&state.devices.node3Simulators=needs+Xcode` turns on node-3's Simulators without Xcode), `no-devices` ("Turn on a Mac" with both switches per Mac), `enabling` (Simulators installing on `node-2` while Screen is on), `needs-xcode` (`node-3` Simulators waiting for Xcode; Screen and Android still work), `node-offline` (`node-3` away with its last-seen time), `manage` (both switches per Mac, readiness per switch, tool versions and agent access under Simulators), plus workspace states `stream`, `stream-tools`, `vm-stream`, `loading`, `stream-error`. Legacy pre-Orbit states remain available for comparison under `legacy-list`, `legacy-list-warnings`, `legacy-empty`, `legacy-setup`, `legacy-error`, and `legacy-hosts`. Every state composes the shared layout primitives (toolbar, banner, section, card, row, status label, button group, segmented control) whose spacing, sizing and contrast rules head `DevicesPanel.css`.
- [Browser](http://127.0.0.1:5800/?panel=browser). An invented page (`browserFixture.ts`) under the address bar, with the Orbit toolbar below it: click a measurement for its flyout. The API client shows the same toolbar after a request.
- [Database](http://127.0.0.1:5800/?panel=database). Browse tables and run read-only SQL against the local fixture.
- [Diff](http://127.0.0.1:5800/?panel=diff). An invented change (`diffFixture.ts`) by branch, commit or turn, unified or split. `state.diff.content` holds the states without files.
- [Terminal](http://127.0.0.1:5800/?panel=terminal). Invented output (`terminalFixture.ts`); nothing can be typed. `state.terminal.machine=this+Mac` is a local shell, `state.terminal.session` the connection's states.
- [MCP inspector](http://127.0.0.1:5800/?panel=mcp). Call a fixture tool, read a resource, or get a prompt and inspect the protocol log.
- [API client](http://127.0.0.1:5800/?panel=api). Send a saved fixture request and inspect its response headers and Laravel Toolbar data.

## Mission Control pages

What the real Mission Control and the Mac app's shell are built from. All values are CSS pixels, sizes include the border, text is written size/line height. "Page width" is the width of the page beside the sidebar, "panel width" that of the whole panel. Dark values come before light ones.

Tasks and Pull requests are described here. Every other page is a folder in
[`src/mock/mission-control/`](src/mock/mission-control/README.md), which says how to build one.

### Shell

The thread list, the thread and the right panel are separate cards on the outer shell (`desktop.css`, top of `.desktop`).

| | |
| --- | --- |
| Window corner | 18px, the native macOS corner (`ShellGeometry` in `crates/conn-theme/src/lib.rs`) |
| Card corners | 14px on all four, concentric with the window (18px less the 4px gap) |
| Thread list's tools | the search and a container with the filter and new thread, in a [bar](#panel-bars) on top of the list's card |
| Gap | 4px between cards and 4px to the window's edge, without a line |
| Divider in the 44px top bar | 1×16px between the headers of two panels, in the middle of the gap under it and of the bar: `#393c40` / `#d4d4d5` (`shell_divider_header`) |
| Outer shell | `#27292b` / `#eeeeee` (light: the sidebar colour with 5% of the text colour) |
| Cards | `#1a1e21` / `#fbfbfb` (`--side`), without a line around them: the thread list, the thread, the right panel and every bar |
| Lanes and cards of the board | `#202327` / `#f0f0f0` and `#292c30` / `#ffffff` (`--board-lane`, `--board-card`): in dark a lane is lighter than the page, in light darker, about as far from it; its title is as dark as muted text on the shell |
| Muted text and icons on the shell | `#8e9092` / `#64646d` (light: 8% darker than on a card), at least 4.5:1 |

- **Divider** (`ShellDivider`): between the thread list and the thread, and between the thread and the right panel. None while the list is hidden, the right panel is closed or fills the window, and below 760px of window width. It is decoration: the window is dragged and the panels are resized through it.
- **Resizing:** drag the gap or up to 4px of the card on either side. Keyboard focus shows a 2px line in the gap.
- **Thread list** (`ThreadTools.css`): the bar stays, the list scrolls under it. Rows are 36px with 10px corners, 4px from the card's edges. The first one starts 16px under the containers, as far as a row stands from the line between pinned and active threads; that space scrolls with the list. A mark has its centre under that of the search's icon, and a title starts under the search's text (`--row-pad`, `--row-gap`, from `--field-pad`, `--field-icon` and `--field-gap`). What stands at a row's end, such as the pin, is centred under the last button of the bar.
- **Narrow window** (below 760px): the thread list and the right panel lie over the thread on their own piece of the outer shell, at a fixed width.
- **To compare:** `state.shell.panels=current` is what the Mac app draws today, `state.shell.panelGap=2px` a closer gap, `state.shell.panelCorners=24px` rounder cards, `state.shell.threadTools=inside` the list's tools in the top of its card, as in the Mac app.

### Colours

| Role | Dark | Light |
| --- | --- | --- |
| Page | `#1a1e21` | `#fbfbfb` |
| Text, muted text | `#fbfcfd`, `#8e9092` | `#27272a`, `#71717b` |
| Border of a container, a card or a field (`--line`) | `#ffffff` 8% | `#000000` 13% |
| Line between the parts of a panel (`--list-line`) | `#272b2e` | `#e9e9eb` |
| Control fill | `#25292d` | `#ffffff` |
| Hover, selected (laid over what is there) | `#ffffff` 5%, 7.5% | `#000000` 6%, 9% |
| Fill without a border (labels, inline code) | `#25292d` | `#000000` 6% |
| Menu | `#323436` | `#ffffff` |
| Accent fill and its text | `#aabed3`, `#191b1e` | `#1b4ed8`, `#ffffff` |
| Destructive fill and its text | `#a4161a`, `#ffffff` | `#c10007`, `#ffffff` |
| Focus line, 1px | `#a0b3c8` | `#1b4ed8` |

The light values of lines, hover and selected are set so that they stand out about as much as the dark ones.

### Panel bars

Every panel's controls stand in the same bar (`PanelBar`): 28px containers with 10px corners, 4px from the card's edges and from each other, so their corners run parallel to the card's 14px. Rows, tabs and buttons without a container have those corners too, in every state that draws a shape. Only what reacts inside a container is 2px further in: 24px with 8px corners (`--control-inner`, `--control-inner-corner`). The values are at the top of `desktop.css` (`--control-inset`, `--bar-control`, `--control-corner`, `--list-space`, `--side-list-space`).

- **In a container:** a group of icon buttons, a selector, a search, an address, a path. Between a selector and the text it shares one with stands a line (`PanelBarDivider`): 14px high, 8px from the chevron and from the text. **Loose on the bar,** 28px high: tabs, and the main action as its own filled button. Titles, breadcrumbs, counts and states are plain text.
- **Line:** none where a bar and its content are one part (thread list, file tree, opened file). A panel of several parts has 1px `--list-line` lines between them (`<PanelBar line>`), each running through to an edge or another line. Browser has it between its bars and its content, and Devices under the bar of a screen, a device and the manage page; the content runs from edge to edge and, without a bar below, to the panel's own corners. The Devices list has none: its bar is a search over a list.
- **An opened file's actions** (rendered or source, word wrap, copy, and what its type adds) are a container in the bar as long as the path keeps enough room beside it: all of its text, or 200px if that is less, enough for the file's name and its folder. Below that they are the first items of ⋯, with their names and a check at what is on, and they come back 12px later. The width is the bar's own. The path is counted with all the actions the file type has, so another view does not move them; "Add selection" takes its 26px from the path. Nothing moves while the menu is open.
- **Actions on content** stand at the end of the row of tabs over it (API, MCP). Only where there is none they float (`PanelBarFloat`), 4px from the content's edges, opaque, and stay while it scrolls: the order of a pull request's timeline, a diagram's zoom, and Terminal's buttons over the first row.
- **Side lists:** a search in a bar of its own, then the rows, with exactly the search's shape: 28px, 10px corners, 4px from the edges, the first 8px under the search, or under the bar's line (`--side-list-space`), but 4px under it in a list of changed files, which has no search, and 2px from one to the next (`--side-list-gap`), so a row every 30px. The gap has no fill but reacts as the row it is nearer to (class `side-list`). Names without an icon start under the search's icon; the file tree's icons and names stand as the thread list's do. In the thread list the space is 16px, as around its divider, and pages under a bar start there too (`--list-space`). A chosen row has the selected fill, a hovered one the hover fill, in every list.
- **A file's head** over its diff (Diff, and a pull request's Code tab): 34px with its line (`--file-head`), 18px from its top to the middle of its words, so they are level with the first row of the list beside it, also while it sticks. In Diff the checkbox at its end is centred under the last button of the bar and reacts in the 28px around it.
- **Page bars:** in Mission Control, Tasks and Pull requests every page has the same bar on top, as any panel's: 37px with its line (`--page-bar-height`), its containers 4px from the edges and from each other, so its line stays in place from one page to the next. The board has its search and three filters; the page's name is on the tab and in the sidebar, and a heading for screen readers. A breadcrumb starts 12px from the edge, as a tab's word does.

| Panel | Bar, from left to right |
| --- | --- |
| Browser | back, forward, reload; address; device, DevTools, open outside. Below the page the Orbit toolbar: request, measurements, Orbit |
| Files | tree: search; refresh, expand. Opened file: path; rendered or source, word wrap, copy, on a diagram also annotations; more, file tree. In a narrow bar the second group is in more. A diagram's zoom floats at its bottom right |
| Database | connection, as wide as fits; refresh, disconnect; play (Run query). Tables: search. The query in a text box level with the tables' search; Results: Rows, Structure, with the duration at the row's end |
| Diff | scope and base; files and lines as text; refresh, whitespace, split, wrap, file list |
| Terminal | no bar: clear and restart float over the first row, which is centred on them |
| MCP | servers; transport and address; reload, connect. No line under it. Then the sections, with the server's name at the end; the list's search beside Overview and Playground, with form or JSON and play (Call tool) at the end; Result, with an error after it, and JSON, with time and copy at the end. Overview has a line from edge to edge between its parts and one as wide as the text between arguments, and none at its end: the item with its hints as pills, then its arguments and its example inputs (open until they are closed), each under a 38px row with the part's name and count; a name has 14px above it, a required one a red asterisk, its type is a pill. In Playground an argument is a label, its name and quiet type at the x of the tabs' words, 6px over a text line, a text box or a choice that looks like one; yes or no is a checkbox before its label. 14px between arguments, which scroll from half the height on and fade out at the bottom while there are more. A type without room goes before the name is shortened, and is in the label's tooltip |
| API | saved requests; method and address; play (Send request). Then the request's tabs, and at the end what adds a row, or the body's size and format; the response's tabs, with the status after Response, and on that tab time, size, raw and copy at the end |
| Devices | search; refresh, Manage (its icon alone when narrow). The search finds by name, type, state and Mac, keeps while a device is open, and is off where there is nothing to search. A row's actions are icon buttons in the bar's containers, named after the device, in one column with ⋯ and Refresh over it; Fix keeps its word. Nothing in Devices is fully rounded but its switches. The cards run from the search's left edge to Manage's right edge at any width, 12px apart, with 44px rows, and a heading's icon and name stand under the search's icon and text; the manage page has the same edges and gaps. Under a name stands only the state; the type and the Mac are in the row's tooltip and name, and the search finds them. A normal state is grey, only a problem has a colour. A tile is filled and has no border, its colour saying what it shows: a Mac or a screen white (dark ink in light), iPhone and iPad the lab's blue, Android `#1fa862` (3.1:1 to its white robot), a problem its own colour. A screen: what is open; its controls |
| Tasks, Pull requests | [Board](#board), [Overview](#overview) |

The buttons in Mission Control's content (Approve, Open) are still pills, and the Orbit toolbar's flyouts keep the tabs and pills of the real one.

### Parts

Every page is built from this list and nothing else, empty and error states included.

| Part | Values |
| --- | --- |
| **Bar** (`PanelBar`) | a row of controls, see [Panel bars](#panel-bars) |
| **Container** (`PanelBarGroup`, `PanelBarField`) | 28px, 10px corners, 1px line, control fill: a group of controls, a selector or a search |
| **Wide selector** (`PanelBarSelector`) | a container that takes the width that is left: icon, name and muted detail at the start, chevron at the end. The detail shortens before the name, and all of it opens the menu, from its left edge |
| **Bar button** (`PanelBarButton`) | 24px with 8px corners in a container, 28px with 10px corners on the bar itself, 16px icon, 13/20 medium; a fill only while hovered, pressed, open or on |
| **Main action** (`PanelBarButton primary`) | its own 28px button with 10px corners, accent fill, never in a container |
| **Play button** (`PanelBarPlay`) | the main action of a panel that runs something: only a 16px play icon in a 28px square, 1px right of its middle so it looks centred. Its tooltip has its name and shortcut. While it runs, a spinner in the same square and what it is doing in the tooltip; off, 35% |
| **Tabs** (`PanelBarTabs`) | 28px, 10px corners, 8px at the sides of the word, 4px apart, the chosen one filled; a count 11px muted. In API, MCP, Database and the task and pull request details `underline`: 13px as in a field, 8px apart, a 2px line as wide as the tab on the bar's line, no fill, and the row is 4px higher, above the words. That space is for a panel's primary tabs, the first row under its top bar, and for a row that follows fields (API's Response, MCP's Result): both stand 12px under the controls above them, as fields end 4px before the row, like a bar. A nested row right under a line sits tight, its containers 4px under that line (`underLine` on the bar). A state after the word is a pill |
| **Pill** (`Pill`) | a state, a hint or a type behind a name: 18px, 6px at the sides, 11px monospace, a 12% tint of its colour with that colour as text, at least 4.5:1 in both themes. States semibold: success, info, warning, error, or neutral grey. Types medium, in the colour such a value has in highlighted JSON: string, number and boolean, and for a choice that of keywords, for an object or list that of its names |
| **Figures** (`PanelBarFigures`) | a time, a size: 13/20 muted, 8px apart, 8px before the containers at the end of a row of tabs. In a narrow panel the last one goes first |
| **Button** (`Button`) | outside a bar. On a detail page 28px with 10px corners, elsewhere a 32px pill; 1px line, control fill, 13/20 medium, 12px at the sides, optional 14px muted icon 6px before the words, a chevron after them when it opens a menu |
| **Icon button** (`IconButton`) | a Button's height and corners, 1px line, control fill, 16px muted icon, tooltip. "⋯", filters, the file list, close |
| **Inline icon button** (`InlineIconButton`) | 24px circle, no line, no fill, 14px muted icon. Only beside a value: edit, copy, add a reaction |
| **Menu** (`Menu`) | 12px corners, 4px padding, 4px under its button, 184 to 320px wide (264px when it hangs from a button's left edge); items 28px with 8px corners and 8px at the sides, 13/20; hints and headings 12/20 muted; a check at the end of a chosen item; a line with 4px around it between groups; what cannot be undone comes last, in red |
| **Filter** (`PanelBarFilter`) | a bar button that opens a menu: icon, words, a count (11px muted) and a chevron. All filters of a bar share one container, a 14px line between two of them. Something left out tints it blue. In a narrow bar the words go before the icon, and its name is in the tooltip then |
| **Search** (`PanelBarSearch`) | a container with a 15px icon, 13/20; Escape empties it and leaves it. In a menu it is a 32px pill (`SearchField`) |
| **Names with values** (`NameValueRows`) | every row is a container, 4px from the sides and from the next: checkbox, name (40%), value, with a line between them, and a button that removes the row while it is hovered or has the focus. The button that adds one is on the bar over it |
| **Text box** (`TextBox`), **text line** (`TextLine`) | text of more than one line in a container, 12px monospace, 10px from its edge: 3 to 12 rows high with its text, then it scrolls; its first line stands as the text in a 28px field. JSON, XML and SQL are coloured with every key, over 8,000 characters when the typing pauses, API's body not at all over 250,000: API's body, MCP's JSON, Database's query. Or one line of 28px in the same text, under its label |
| **Checkbox** (`Checkbox`) | 14px, 5px corners: a 1px line halfway between muted text and a container's (`--checkbox-line`), in the text colour while hovered, or filled with the text colour and a 12px check. In a list or a form; a setting has a switch, and a task in written text shows its state icon |
| **Text area** (`TextArea`) | 12px corners, 1px line, control fill, 8px and 12px padding, 14/20 |
| **Task box** (`StateToggle`) | the icon of passed or waiting, 24px to click |
| **Prompt** (`usePrompt`) | under the title: 12px corners, 1px line, 12px padding and gap, at most 560px wide; the question 14/20, then what it does (primary or destructive) and "Not now". Its result replaces it on one line, with a passed icon |
| **Property** (`Property`) | see [Properties](#properties) |
| **Row** (`Row`) | 14/20, 12px above and below, so 44px with one line; icon in the property icons' column, words where the property labels start, second lines 13/20 muted, its end 13/20 muted on the right inset; a line from inset to inset above it, except above a first row without a toolbar |
| **Toolbar of a tab** | a Bar with its line: what the tab holds, 13/20 muted, then its buttons in one container. One row, never two |
| **Written text** (`Prose`) | 14/20 at most 760px wide, headings and bold medium, blocks 12px apart, code 12/20 in JetBrains Mono |

- **Variants change colours only:** default, primary (accent fill), destructive. A choice that is on has the selected fill, one that is off has muted text. A button that cannot be used now keeps its place, loses its variant's colour, has text at 75% of muted, and says why in its tooltip.
- **Hover** lays the hover fill over the control; a row gets it with 10px corners, 8px past the inset, a value that leads somewhere 24px high with the same corners. **Focus** is one 1px line around the control's own shape.
- **Text:** title 18/24 medium; property text, rows and written text 14/20; controls, tabs, breadcrumbs and secondary words 13/20; small print, counts and code 12/20. Regular and medium only.
- **Corners:** pills and circles for badges and controls outside bars, except the buttons in Devices, which have the corners of a bar's; 10px for containers, rows, tabs, buttons on a bar and a detail page's buttons; 8px for what is inside a container or a menu, and for small boxes; 12px for cards, menus and text areas.
- **Spacing** goes in steps of 4. Controls in a bar stand 4px apart, a form's buttons 8px. Two menu buttons never stand beside each other.
- **One edge on each side:** words start and end 12px from the page's edge, as in every bar: breadcrumbs, title, properties' icons, tabs, rows, times, durations and agents' states. Containers ("⋯", the title's and the toolbars' buttons) and the shapes around words end 4px from it. Pages draw no scrollbar, so nothing moves from one tab to the next.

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
- **Sidebar, from 720px of panel width:** 208px with a line at its right, its own scroll. Rows are 32px with 10px corners, 2px apart, 4px from the panel's edge and from the line, 13/20, with a 14px icon on the middle of the thread list's marks and the label at the x of its titles. Headings start and counts end as far from a row's edge as the icon does, 10.5px. The sections menu of a narrow panel has the same positions in its 28px items. The current row has the selected fill, a hovered one the hover fill, as in the thread list. Headings 12/20 muted. Counts 12/20 muted at the row's end, with a 6px amber or red dot before them when the section has a problem.
- **Bar, below 720px:** the 37px [page bar](#panel-bars), 8px gap: a button (`list`) in a container that opens a 200px menu with the same sections, then the section's name, or the breadcrumbs on a detail page.
- **Breadcrumbs:** `Tasks / ORB-303`, `Pull requests / #4893`; 13/20, 12px from the edge in the 37px bar on top of the page. The first word is a muted link back to the list, the second medium. No database ID.
- **Connection:** a live page says nothing. Only while it is not live, a 28px button with 10px corners and an amber `warning` icon stands at the right end of the top bar: "Reconnecting", or "Offline · 2m old" with the age of what is shown. It opens a 280px box with what happened and "Try again now". `state.mission-control.connection=live|reconnecting|offline`.

### Detail pages

From top to bottom: breadcrumbs; title with its actions; what needs saying (a problem in red, a question in amber, a prompt or its result); properties; on a task the delivery line; tabs. One inset for everything, 12px at every width. 16px above the title, then 20px from block to block. Breadcrumbs and tabs stay in sight while the page scrolls.

#### Header actions

At the right of the title's first line, 4px apart, in this order. Nothing stands in two places, and without anything left there is no "⋯".

| Pull request | Main action (primary) | In "⋯" |
| --- | --- | --- |
| Open | Merge | Convert to draft, Turn on or off auto-merge; Close pull request |
| Open, workflows wait for approval | Approve workflows | as open |
| Draft | Ready for review | Close pull request |
| In the merge queue | none | Remove from queue; Close pull request |
| Merged | none | Revert; Delete branch |
| Closed | Reopen | nothing |

- **Before them** always Open in browser, a bar button with the `external-link` icon in a container; the main action follows as its own button, then "⋯" in a container, 4px apart.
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

The [bar's tabs](#panel-bars) with a line under them, the first word on the page's inset. A count is 11px, muted in every state, and left out when there is nothing to count.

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

A click on the title or the description turns it into its source where it stands: same place, size and weight, nothing moves. Tab reaches both. On hover they have the hover fill and a text cursor; the fill reaches 8px past the words, so it ends where a bar's containers do.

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
| 560px page | Open in browser, Mark as viewed and Open in Code become Icon buttons |
| 480px page | the Branch row leaves out `→ main` |

The overview's own steps are in [Overview](#overview). The title keeps 140px beside its actions; when they need more they go under it, to the right. Tabs that do not fit scroll sideways, with the open one in view. In the breadcrumbs the list's name shortens before the item's.

### Board

- **Bar:** the search, then three filters: Lanes and Insights with how many are shown, and the insights' period. Each has its own menu; those of lanes and insights stay open while several are ticked, and one lane always stays. Only Lanes is tinted, when tasks are missing because of it. All of it is remembered. Below 540px of page width the words go (`4`, `8`, `30d`); where the search would be less than 160px wide, the filters stand under it.
- **Names** on the board, an insight's, a lane's and a task's, are as large as the words in its search (`--field-text`, 13px).
- **Insights:** cells with a line between them. One left line per column: the words of a cell, a lane's title, its cards' marks and words. In the first column it is the drawn edge of the magnifier in the bar, 16px from the board's edge. Letters stand on it by their drawn edge (`--letter-start`). A column is as wide as a lane with its gap, so with as many cells in a row as there are lanes, and room for all of those, each divider stands in the middle of the gap under it; otherwise only the first column lines up. The chart runs from 4px after the cell's left line to 4px before its right one, and ends 4px over the line below. A cell opens its history, a larger chart with a scale and dates.
- **Lanes:** Backlog, To do, In progress, Done. Review, checks and the wait to merge stay in In progress. Each lane is at least 220px wide, lanes share extra width equally, 4px between them and around them, as the bar's containers, so the outer ones line up with those. A lane fills the height under the statistics: 10px radius, parallel to the panel's corners, no space beside or under its cards, which run from edge to edge and end at its corners, a fixed header with its name and count, as far from the lane's top to a capital as from a descender to the first card, and only its cards scroll. Cards fade out over 24px at an edge with more to show (a mask, never at an edge with nothing more). No scrollbars; the board scrolls sideways when lanes do not fit, and as a whole only when the panel is shorter than a 256px lane area.
- **Card:** 8px 12px padding, 6px gap, the lane's 10px radius, 4px between cards. Top line (12px, muted): project mark with its badge, project ID, and the lane time on the right, replaced by the machine name while the card is hovered or focused. Title (13/19). Bottom line (12px, muted): objectives, tokens, line diff, pull request (icon and number, opens the pull request). A value without data is left out with its separator.
- **Badge** (a [state icon](#states) in a 13px cut-out on the mark's top-right corner; first match wins): a question or approval (amber, "Needs you · …"); a real error (red, "Needs attention" while running, "Failed" once ended); waiting for checks (pending or failing) or for the merge (checks passed), by the instance: asleep (muted moon, "Asleep · waiting for checks" or "Asleep · waiting to merge"), awake (muted clock, "Waiting for checks" or "Waiting to merge"), waking (muted clock, "Waking"); an agent working or reviewing (blue turning circle, "Working"). Backlog, To do and completed tasks have none. Repairs Orbit handles itself (merge conflicts, a merge not ready, checks being repaired) only show Working or the moon.
- **Time:** Backlog since created, To do since it moved there, In progress since it started (review, checks and sleep do not reset it), Done from start to merge, or to completion for a task without code ("Completed in …", "Failed after …"). Format `12m`, `3h 20m`, `2d 4h`.
- **Numbers:** below 1,000 in full; then K or M with one decimal, rounded down, no `.0` (`1.1K`, `999.9K`, `2K`, `12.4M`). Line diff `+842 −113`. Tooltips and labels give exact values.
- **Fit rule** for the bottom line: tighten the gap between values from 4px to 3px, then hide the tokens, then the line diff. Objectives and the pull request always stay; nothing wraps and no number is cut. Hidden values stay in the accessible description and on the detail page.
- **Error callout:** on hover or keyboard focus on an error card, after 100ms (none when moving from another error card), only the short cause. Over the pull request number or another value with its own tooltip, that tooltip shows instead. White 12/20 medium text on the badge red deepened to 4.5:1 (`oklch(0.59 0.2 23.47)` dark, `oklch(0.59 0.205 25.33)` light). Width follows the text, at most 220px or the card's width, centred on the card and kept 8px inside the window. 26px body, 10px side padding, cap height centred (`text-box: trim-both cap alphabetic`), 8px radius, arrow 12×6px with a 1.5px tip at the card's centre, tip 3px above the card (below it, pointing up, when there is no room). Shadow `0 1px 2px rgb(0 0 0 / .35), 0 6px 16px -4px rgb(0 0 0 / .45)`. In over 140ms (`cubic-bezier(0.16, 1, 0.3, 1)`, fade, rise 4px, scale from 0.97 at the arrow tip), out over 90ms; a fade only with reduced motion. It never takes the pointer and closes on leave, scroll, pointer down and Escape. The detail page shows the cause, and the explanation when there is one.

### Overview

It follows its own page width.

- **Toolbar:** the 37px [page bar](#panel-bars). In order: Open and Closed as a switch, the shared search (the remaining width, at least 92px), Project and Author in one container, and Clear once two of project, author and search are set. A used filter is tinted; each filter's menu ends at its button's right edge. Below 520px the search takes its own line above the rest, which never wraps, and the bar is 69px. The switch is a container with two bar buttons, each with its icon, the chosen one pressed: not tabs, but two states of one list. Open has the count and the menu of the open choices; while Closed is chosen a press only switches back to the last of them, and its chevron opens the menu, so the switch keeps its width. Below 400px an unused filter and the state that is not chosen are their icons alone, below 300px the chosen one too, each with its name in a tooltip. `section` holds the view: `closed`, `draft`, `queued`, `in-progress`, `checks-passed`, `checks-failed`, or nothing for all open.
- **List:** flat, edge to edge, one hairline between rows, no groups; only the list scrolls. Hover and keyboard focus tint the row with 5% of the foreground.
- **Row from 600px:** `16px | 1fr | auto`, gaps 12px and 2px, padding 10px 8px. The project's letter with its state badge; title (14/20) and age; then `owner/repo · #number · author · checks · Conflicts · review` (12/20) and the line diff. When that line does not fit, the owner shortens first, then the author, which then goes.
- **Row below 600px:** a title of up to two lines beside the age; repository, number and author with the diff; checks, Conflicts and review on a line of their own when there are any. Column gap 10px.
- **Values:** checks read `4/12`, muted, or `Failures` with its icon in red once one fails. A queued pull request reads `In merge queue · 2nd`, muted, in place of the review. Words have the colours of [their state](#states). A missing value leaves no gap.

### The check

`npm run check:mission-control` proves this section. It builds the lab and serves that build, so nothing reloads under it, opens every page, tab, menu, prompt and state, wide and narrow, dark and light, edits with real clicks and keys, reads what the browser drew, and fails on anything else. Its few exceptions stand on top of `scripts/check-mission-control.mjs` with their reasons. It takes about a minute. Add a word such as `board` or `318` to check only what has it in its name (one that matches nothing fails and lists the names), or the address of a lab that already runs. It needs Chrome (`CHROME_PATH`).

The other pages' views are in `scripts/check-mission-control-pages.mjs` (`page nodes` and so on). They are held to what those pages share: no errors, nothing sideways, the bar's measures, one left line, one colour for a state's word, a sidebar dot that matches its page, and one spelling for a column or property.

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
