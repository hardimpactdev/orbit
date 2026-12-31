# Conn desktop design lab

From `conn/` (`cd conn` at the monorepo root), run `npm ci` in `tools/design-labs`, then `npm run lab:gpui` and open http://127.0.0.1:5800/.
`npm run lab:ios` serves the iPhone lab on port 5801. Both use local fixtures and share helpers in `lab-shared/`.
The mock in `src/mock` renders the GPUI shell with local thread and task fixtures.
Its dark palette and 16px icons come from the native client. Composer messages
stay in the page and never start an agent run.

The default is the conversation with the right panel closed. Use `?panel=browser`, `?panel=database`,
`?panel=terminal`, `?panel=files`, `?panel=diff`, `?panel=pull-requests`, `?panel=devices`, `?panel=tasks`, `?panel=mcp`, `?panel=api`, or `?panel=mission-control` to open a panel. `?panel-group=<panel>` shows a [panel group](#panel-groups) in its own window on a bare desktop. Use `?theme=light` for the light appearance. Select a
thread to update the link, or pass its fixture ID in `?thread=`.

## Approved for building

These designs are approved for the Mac app:

- **Conn's own window:** [Window](#window), [Thread list](#thread-list), [Composer](#composer), [Thread details](#thread-details), [Thread hover card](#thread-hover-card) and [Settings](#settings).
- **Panels:** [Browser](#browser), [Database](#database), [Files](#files), [Devices](#devices), [MCP](#mcp), [API](#api), [Terminal](#terminal) and [Diff](#diff).
- **[Panel groups](#panel-groups):** besides the one that every thread has, more of them in windows of their own, without a thread.

Still being designed, so not to be built from the lab yet: Mission Control's pages, Tasks and Pull requests.

- **What they share** is under [Shared design](#shared-design): the measures, the colours, the bar and the parts. What is particular to one of them is in its own section, with a link to its states.
- **How they work stays as it is in the app** unless a section says otherwise: what a control does, its shortcuts, its words for screen readers, what is saved. What the app has and the lab does not draw stays too, in the shared measures and parts.
- **Where this file and the lab differ,** the lab is right.

## Panel references

What is approved has its links in its own section. The others:

- [Files walkthrough](http://127.0.0.1:5800/?thread=files-walkthrough&panel=files&file=app/Http/Controllers/OrderController.php&start=16&end=20). ⌘click a PHP symbol or Laravel view, or focus it and press Enter. Select text in the editor, then choose Add selection. Right-click a tree row for its menu. The source link in chat reveals the Blade template.
- [Mission Control](http://127.0.0.1:5800/?panel=mission-control), still being designed: [Mission Control pages](#mission-control-pages). In the URL `view` is the section (`tasks`, `pull-requests`), `item` what is open in it, `section` that item's tab and `file` the file of the Code tab. The State inspector's Mission Control section opens every state of a task, of its review and of a pull request; their fixtures are in `missionControlTasks.ts`, `tasksFixture.ts` and `pullRequestFixture.ts`. It opens maximized (`state.shell.panel=normal|maximized`). `state.mission-control.pages=current` shows the detail pages that ship today and `state.mission-control.propertyIcons=original|none` other property icons, to compare; nothing below describes those.
- [Task ORB-287 objectives](http://127.0.0.1:5800/?thread=stalled-threads&panel=tasks&item=476&section=objectives).
- [Pull requests](http://127.0.0.1:5800/?panel=pull-requests), its [Closed view](http://127.0.0.1:5800/?panel=pull-requests&section=closed) ([design](#overview)) and [PR #1931 changed files](http://127.0.0.1:5800/?panel=pull-requests&item=example-org%2Forbit%231931&section=code).

- [Tasks overview](http://127.0.0.1:5800/?panel=tasks). Open a statistic for its history or change the period in the bar. Fixtures live in `tasksFixture.ts`: cards show the per-project ID (`ORB-287`), `?item=` takes the database ID (`476`), and search finds either. ORB-287 waits for its checks; `state.tasks.instance=awake|asleep|waking` (default `asleep`) switches its instance, which its card badge and the detail page's Instance row show. Hover ORB-294, ORB-295 or ORB-281 for the error callout; the rules are in [Board](#board).

## Shared design

The measures, the colours, the bar and the parts of the window and of every page and panel. All values are CSS pixels, sizes include the border, text is written size/line height. "Page width" is the width of the page beside Mission Control's sidebar, "panel width" that of the whole panel. Dark values come before light ones.

What is only in Mission Control is still being designed.

### Measures

The values are at the top of `desktop.css`; everything that lines up is calculated from them.

| Name | Value | What it is |
| --- | --- | --- |
| `--shell-inset`, `--panel-gap` | 4px | from the window's edge to a card, and from one card to the next |
| `--shell-radius` | 14px | a card's four corners: the window's 18px less the 4px. A card is the thread list, the thread or the right panel, and has no line around it |
| `--control-inset` | 4px | from a card's edge to what stands in it: a container, a row, the composer, the thread details; and from one container to the next |
| `--bar-control`, `--control-corner` | 28px, 10px | a container's height and corners. The corners, parallel to the card's, are also those of a row, a loose button, the composer and the two thread cards |
| `--control-inner`, `--control-inner-corner` | 24px, 8px | what reacts inside a container; the 8px also for buttons in the composer and rows in the thread details |
| `--field-pad`, `--field-icon`, `--field-gap`, `--field-text` | 10, 15, 6, 13px | a search: from its edge to the icon, the icon, from there to the text, the text |
| `--row-mark`, `--row-pad`, `--row-title` | 16, 9.5, 31px | a row with a mark under a search: the mark has its centre under that of the search's icon, the title starts under the search's text |
| `--list-space` | 16px | in the thread list: from the containers to the first row, and from a row to the line between two groups |
| `--side-list-space`, `--side-list-gap` | 8px, 2px | in a panel's side list: from the search to the first row, and from one row to the next |
| `--thread-column`, `--composer-text` | 736px, 16px | the composer at its widest, and from its edge to its text and that of the messages |
| `--file-head` | 34px | a file's head over its diff, its line included |

### Colours

| Role | Dark | Light |
| --- | --- | --- |
| Card, page, bar (`--side`) | `#1a1e21` | `#fbfbfb` |
| Outer shell: behind the cards and in the top bar (`--chrome`) | `#27292b` | `#eeeeee` |
| Muted text and icons on the shell, at least 4.5:1 | `#8e9092` | `#64646d` |
| Short divider on the shell | `#393c40` | `#d4d4d5` |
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

The light values of lines, hover and selected are set so that they stand out about as much as the dark ones. In light the shell is the sidebar's colour with 5% of the text colour, opaque. In dark the app keeps its translucent shell and cards over the window's own material: `#27292b` and `#1a1e21` are what they come to on a neutral grey, and only the difference between the two is the design.

### Panel bars

Every panel's controls stand in the same bar (`PanelBar`): 28px containers with 10px corners, 4px from the card's edges and from each other, so their corners run parallel to the card's 14px. Rows, tabs and buttons without a container have those corners too, in every state that draws a shape. Only what reacts inside a container is 2px further in: 24px with 8px corners (`--control-inner`, `--control-inner-corner`). The values are under [Measures](#measures).

- **In a container:** a group of icon buttons, a selector, a search, an address, a path. Between a selector and the text it shares one with stands a line (`PanelBarDivider`): 14px high, 8px from the chevron and from the text. **Loose on the bar,** 28px high: tabs, and the main action as its own filled button. Titles, breadcrumbs, counts and states are plain text.
- **Line:** none where a bar and its content are one part (thread list, file tree, opened file). A panel of several parts has 1px `--list-line` lines between them (`<PanelBar line>`), each running through to an edge or another line. Browser has it between its bars and its content, and Devices under the bar of a screen, a device and the manage page; the content runs from edge to edge and, without a bar below, to the panel's own corners. The Devices list has none: its bar is a search over a list.
- **An opened file's actions** (rendered or source, word wrap, copy, and what its type adds) are a container in the bar as long as the path keeps enough room beside it: all of its text, or 200px if that is less, enough for the file's name and its folder. Below that they are the first items of ⋯, with their names and a check at what is on, and they come back 12px later. The width is the bar's own. The path is counted with all the actions the file type has, so another view does not move them; "Add selection" takes its 26px from the path. Nothing moves while the menu is open.
- **Actions on content** stand at the end of the row of tabs over it (API, MCP). Only where there is none they float (`PanelBarFloat`), 4px from the content's edges, opaque, and stay while it scrolls: the order of a pull request's timeline, a diagram's zoom, and Terminal's buttons over the first row.
- **Side lists** (in a panel, and Settings' pages): a search in a bar of its own, then the rows, with exactly the search's shape: 28px, 10px corners, 4px from the edges, the first 8px under the search, or under the bar's line (`--side-list-space`), but 4px under it in a list of changed files, which has no search, and 2px from one to the next (`--side-list-gap`), so a row every 30px. The gap has no fill but reacts as the row it is nearer to (class `side-list`). Names without an icon start under the search's icon; the icons and names of the file tree and of Settings' pages stand as the thread list's do. In the thread list the space is 16px, as around its divider, and pages under a bar start there too (`--list-space`). A chosen row has the selected fill, a hovered one the hover fill, in every list.
- **A file's head** over its diff (Diff, and a pull request's Code tab): 34px with its line (`--file-head`), 18px from its top to the middle of its words, so they are level with the first row of the list beside it, also while it sticks. In Diff the checkbox at its end is centred under the last button of the bar and reacts in the 28px around it.
- **Page bars:** in Mission Control, Tasks and Pull requests every page has the same bar on top, as any panel's: 37px with its line (`--page-bar-height`), its containers 4px from the edges and from each other, so its line stays in place from one page to the next. The board has its search and three filters; the page's name is on the tab and in the sidebar, and a heading for screen readers. A breadcrumb starts 12px from the edge, as a tab's word does.

| Panel | Bar, from left to right |
| --- | --- |
| Browser | back, forward, reload; address; appearance, DevTools, open in the system browser. Below the page the Orbit toolbar |
| Files | tree: search; refresh, expand. Opened file: path; what its type offers; more, file tree |
| Database | connection; refresh, disconnect; play (Run query). Then the tables' search, and the results' tabs |
| Diff | scope and base; files and lines as text; refresh, whitespace, split, wrap, file list. Then the list of files and a head over each file |
| Terminal | no bar: clear and restart float over the first row, which is centred on them |
| MCP | servers; transport and address; reload, connect. Then the sections, the item's tabs and the result's |
| API | saved requests; method and address; play (Send request). Then the request's tabs and the response's |
| Devices | search; refresh, Manage. A device or a screen: what is open, its controls |
| Tasks, Pull requests | [Board](#board), [Overview](#overview) |

The buttons in Mission Control's content (Approve, Open) are still pills, and the Orbit toolbar's flyouts keep the tabs and pills of the app's.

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
| **Names with values** (`NameValueRows`) | every row is a container, 4px from the sides and from the next: checkbox, name (40%), value, with a line between them, and a button that removes the row while it is hovered or has the focus. The button that adds one is on the bar over it. Only in MCP's Server tab, which has no bar over them, it stands under the rows, with its words |
| **Text box** (`TextBox`), **text line** (`TextLine`) | text of more than one line in a container, 12/18 monospace, 10px from its sides and 6px from its top: 3 to 12 rows high with its text (66 to 228px), then it scrolls; its first line stands as the text in a 28px field. JSON, XML and SQL are coloured with every key, over 8,000 characters when the typing pauses, API's body not at all over 250,000: API's body, MCP's JSON, Database's query. Or one line of 28px in the same text, under its label |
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

## Conn's own window

The links open in the dark; add `&theme=light` for the light one. The State inspector at the right of the lab has the same states; close it for a wider window. Its other choices under Shell (`panels`, `panelGap`, `panelCorners`, `threadTools`, `rail`) show earlier variants and are not the design.

### Window

[Three cards](http://127.0.0.1:5800/?thread=orbit-task-receipt&panel=diff): the thread list, the thread and the right panel, on the outer shell.

- **Cards:** 14px corners on all four, 4px from the window's edge and from each other, no line around them, all three with the same background. The gap is bare shell.
- **Top bar:** 44px of bare shell over the cards, without a line. Everything in it is centred on its height. Its buttons are 28px with 10px corners and a 16px muted icon, 4px apart; hovered they have the hover fill, pressed the selected one, with the icon in the text colour.
  - **Over the list:** the window's three buttons, then hide list at x 90px, and Settings, which ends 10px before the card's end.
  - **Over the thread:** 20px from the card's start a 14px folder, the project, a slash, and the thread's title (14/20, the title medium, the rest muted); a subagent has its parent's title before its own. At the end thread details, then terminal and right panel while the right panel is closed. When it opens, only thread details stays over the thread, as in the app; the lab keeps all three. The last one shown ends 11px before the card's end.
  - **Over the panel:** its tabs, then add; at the end maximize and close, also 11px before the card's end, so that the last button stays in place when the panel opens. A tab is 28px, 10px corners, 8px at the sides, 4px apart, at most 160px wide, 14/20, its icon in a 20px slot that shows a cross while the tab is hovered. The open one has the selected fill and the text colour. Dragged along the row a tab takes another place; without room the row scrolls, the open one in sight. When it closes, the one that takes its place shows. The menu of add hangs from its button.
- **Short divider:** 1 by 16px, in the middle of the gap and of the top bar, between two cards that stand side by side. It is decoration: the window is dragged through it.
- **Widths:** the right panel 600px, at least 360px, at most 1000px and 70% of the window; the thread keeps at least 280px beside it. The panel gives way first, in a small window also below its 360px. The list's limits are the app's.
- **Resizing:** drag the gap or up to 4px of the card on either side; only the pointer's shape says so. The handle stops at the limits and responds at once when it is dragged back.

| State | |
| --- | --- |
| Only the thread and the list | [without a panel](http://127.0.0.1:5800/?thread=orbit-task-receipt), the thread's card runs to the window's edge less 4px |
| List hidden | [without it](http://127.0.0.1:5800/?thread=orbit-task-receipt&state.shell.threadList=hidden), and [beside a panel](http://127.0.0.1:5800/?thread=orbit-task-receipt&panel=diff&state.shell.threadList=hidden): show list and Settings stand at x 90px in the thread's part of the top bar, and there is no divider before it |
| Panel fills the window | [maximized](http://127.0.0.1:5800/?thread=orbit-task-receipt&panel=diff&state.shell.panel=maximized), 4px from every edge under the top bar; its tabs start after the window's buttons, and there is no divider |
| Subagent open | [its breadcrumb](http://127.0.0.1:5800/?thread=server-cache-schema) |

**Narrow:** below 760px the thread takes the whole width. The list (233px) and the panel (310px, at most 82%) lie over it, each on its own opaque piece of the shell with 18px corners on its open side and a shadow of 16px, 20% black, thrown 6px that way; the list from the window's top, the panel from under the top bar. Neither can be resized, and there are no dividers. Make the browser narrower than 760px and open [the list](http://127.0.0.1:5800/?thread=orbit-task-receipt&state.shell.threadList=shown) or [a panel](http://127.0.0.1:5800/?thread=orbit-task-receipt&panel=diff). A thread of 360px or less leaves out the folder and the project's name.

**Keyboard:** ⌘B list, ⌘J terminal, ⌘⌥B panel, ⌘, Settings. The gap takes the focus and moves 8px with ← and →; focus shows a 2px line in it.

**Unlike the app:** the cards, their gaps and the short dividers are the app's too. Still different: the app's buttons and tabs in the top bar have 8px corners, and "add" is 24px.

### Thread list

[The list](http://127.0.0.1:5800/?thread=storage) with one thread open.

- **Tools:** a [bar](#panel-bars) on top of the card, without a line, which stays while the list scrolls under it: the search, as wide as fits, and one container with the filter and new thread.
- **Rows:** 36px high, 10px corners, 4px from the card's edges. The mark is 16px, its centre under that of the search's icon; the title (14/20) starts under the word "Search". The first row stands 16px under the containers, and that space scrolls with the list. At rest a title has 68% of the text colour; hovered the row has the hover fill; the open one has the selected fill and a medium title in the text colour.
- **Pin:** 12px, at the row's end, its centre under that of the new thread button, 65% of muted. Hovered it is the unpin icon in the text colour. The title ends 6px before it. The list's scrollbar lies over the rows and takes no width, so the pin stays there when it shows.
- **Between groups:** the line between pinned and active threads has 16px above and below it and is as wide as what is in the rows. Threads stand 6px apart.
- **Subagents** that work or wait stand under their thread, 2px apart: the same row, its 16px mark at the x of the thread's title, its title 8px after it, muted. A 1px line leads from the middle of the thread's mark to each, with 6px corners, 35% muted.
- **Badge** on the mark's top right corner: a 10px glyph in a 1.5px ring of the row's own colour, also while it is hovered or open. The states, glyphs and colours are the app's.

| State | |
| --- | --- |
| Badges | [the list](http://127.0.0.1:5800/?thread=storage) has working, waiting, question, failed, disconnected and goal. For the open thread's goal add `&state.goal.strip-storage=` with `active`, `checking`, `paused`, `met`, `blocked`, `usage+limit` or `error`, [for example](http://127.0.0.1:5800/?thread=storage&state.goal.strip-storage=met) |
| Server lost | [every row](http://127.0.0.1:5800/?thread=storage&state.sidebar.server=disconnected) has the red bolt |
| Subagent open | [its own row is chosen](http://127.0.0.1:5800/?thread=server-cache-schema), not its thread's |
| Filter | press it: the menu hangs 4px under the container, from the right edge of its button |
| Nothing found | type in the search: "No matching threads", muted |

**Narrow:** titles end in an ellipsis; the tools, the marks and the pin keep their place. See [Window](#window) for a narrow window.

**Light and dark:** the values are under [Colours](#colours); nothing else differs.

**Keyboard:** as in the app, its focus ring in the row's new shape.

**Unlike the app:** what the lab does not draw stays there: drafts, the Settled shelf, "show more", a match's excerpt, renaming, the settle button on hover, the jump numbers, picking and dragging rows, the update button, the thread's menu. As far as they are rows they have this shape, these edges and these columns; what stands at a row's end is centred where the pin is. In a pinned row the settle button stands before the pin, and the title gives way to it. Escape empties the app's search and keeps the keyboard there.

### Composer

[The composer](http://127.0.0.1:5800/?thread=orbit-task-receipt) and the messages above it.

- **Column:** one for both, centred in the card. The box is at most 736px wide, and always 4px from the card's sides and bottom. Its text starts 16px from its edge, and the messages' text at the same x; a message of your own ends as far from the other edge.
- **Box:** 10px corners, 1px line, control fill, a shadow of 64px, 4px upwards, 22% black (8% in light). 93px high with its two lines: 10px above the text (14/22), 4px between the text and the tools, 5px under them. It grows as in the app.
- **Tools:** 28px high with 8px corners, 4px apart: attach, its icon at the x of the text; then at the end the model (13/20 medium, its effort regular and muted), dictation and send. The last one ends 6px from the box's edge.
- **Send:** a 28px square with 8px corners, accent fill, 14px arrow. With nothing to send the fill is at 40% (35% in light) and the arrow at 60%. While a turn runs, there is nothing to send (no text and no attachment) and no queued message is being edited, it is Stop: the destructive colour at 90%. Its icon says what it does: send, queue, steer, or update a queued message.
- **Around the box** is the card's own surface, so messages show only above it.
- **What is attached to it** has its 10px corners: queued messages above, and the goal below, both 20px in from its sides and 16px behind it, in the app's rows and piles; and a request that waits for an answer, as wide as the box and 8px above it.

| State | |
| --- | --- |
| Queued messages | [two](http://127.0.0.1:5800/?thread=queued-follow-ups), [one of them hovered](http://127.0.0.1:5800/?thread=queued-follow-ups&queue-hover=2), [its menu](http://127.0.0.1:5800/?thread=queued-follow-ups&queue-hover=1:menu), [six](http://127.0.0.1:5800/?thread=queued-follow-ups&queue=6), [not sent yet](http://127.0.0.1:5800/?thread=orbit-task-receipt&pending=sending), [offline](http://127.0.0.1:5800/?thread=orbit-task-receipt&pending=offline). Hover the pile to unfold it |
| Annotations | [in the same pile](http://127.0.0.1:5800/?thread=orbit-task-receipt&state.annotations.count=2) |
| Goal | [checking](http://127.0.0.1:5800/?thread=orbit-task-receipt&state.goal.strip-orbit-task-receipt=checking), [paused](http://127.0.0.1:5800/?thread=orbit-task-receipt&state.goal.strip-orbit-task-receipt=paused&state.goal.provider=codex), [met](http://127.0.0.1:5800/?thread=orbit-task-receipt&state.goal.strip-orbit-task-receipt=met), [blocked](http://127.0.0.1:5800/?thread=orbit-task-receipt&state.goal.strip-orbit-task-receipt=blocked) |
| A request | [an approval](http://127.0.0.1:5800/?thread=stalled-threads) |
| Attached images | [staged](http://127.0.0.1:5800/?thread=twelve-images&stage=composer), [uploading and failed](http://127.0.0.1:5800/?thread=twelve-images&stage=composer&uploads=demo): 64px, 8px corners, 6px apart |
| New thread | [the question over the box](http://127.0.0.1:5800/?thread=agent-smoke&stage=general): 30/36, 16px above it, the pair in the middle of the card |
| Model picker | press the model: 4px above the box, at its right edge, as in the app |

**Narrow:** [beside a panel](http://127.0.0.1:5800/?thread=orbit-task-receipt&panel=diff) the box keeps its 4px. A thread of 360px or less leaves out the effort.

**Light and dark:** in light the box is white on the card's `#fbfbfb`; the rest is under [Colours](#colours).

**Keyboard:** as in the app.

**Unlike the app:** what the lab does not draw stays there: the prompt minimap (compact beside the messages' text, whole where a wide thread leaves 48px beside the box), the context meter, the chips for permissions, plan mode and machine, the strip with branch and worktree under the box, the stash, the menus for files, skills and commands, dictation's states, what is said about the provider. A chip or button of these in the tools is 28px with 8px corners.

**Not part of this:** the messages themselves, their cards and the space between them stay as they are in the app, also where the lab spaces them differently. Only their column changes.

### Thread details

[The card](http://127.0.0.1:5800/?thread=stalled-threads&details=1), over the thread.

- **Place:** 4px from the top and the right edge of the thread's card, [also beside a panel](http://127.0.0.1:5800/?thread=stalled-threads&details=1&panel=diff). 280px wide, in a narrow thread the thread's width less 24px. It ends 16px before the card's bottom at the latest, then it scrolls.
- **Look,** shared with the [hover card](#thread-hover-card): 10px corners, 1px line, control fill, a shadow of 24px, 8px down, 20% black.
- **Sections:** 8px at the top and the sides, 10px at the bottom, a line between two of them. A heading is a row in muted text, 4px above the first row.
- **Rows:** 32px with 8px corners, 10px at the sides, a 16px muted icon, 10px, then 13/20 medium at 80% of the text colour. What stands at the end is muted. A row that does something has the hover fill. Automations and wakeups have two lines (14/20 over 11/16) and are 48px, subagents two (13/20 over 12/16) and 44px.
- **Switch:** 34 by 20px, fully round.

| State | |
| --- | --- |
| Everything | [automations, wakeups and subagents](http://127.0.0.1:5800/?thread=background-commands&details=1), with [eight running](http://127.0.0.1:5800/?thread=background-commands&details=1&state.thread-details.running=8) |
| No project | [the machine, and the folder with "No project"; the folder keeps the app's actions](http://127.0.0.1:5800/?thread=delegation-smoke&details=1) |
| Branch | hover it: a copy icon at its end |

**Light and dark:** white on the card in light, with the darker line; the shadow is the same.

**Keyboard:** the card takes the focus when it opens. Escape closes it and gives the focus back to its button. A click outside closes it too.

**Unlike the app:** in the app Escape gives the focus back to what had it before the card, and a click outside leaves the card open. What the lab does not draw stays, as rows: the project's scripts, copying a path, initializing Git, changes, more pull requests, older messages.

### Thread hover card

[The card](http://127.0.0.1:5800/?thread=server-cache&state.shell.pinHoverCard=on), kept open. Without `state.shell.pinHoverCard` it opens on hover.

- **Place:** 4px right of the row's shape, level with its top; it moves up only as far as it must to stay 5px inside the window. As wide as its text, at most 320px.
- **Look:** that of the [thread details](#thread-details), its shadow included.
- **Inside:** 13px from its edges the title, 14/17.5 medium on one line. 8px under it the rows, 15px from the edge: 13/20, 6px apart, a 12px icon, 8px, the text at 75% of the text colour: project, machine, branch (shortened in the middle), issues, model, subagents, where it came from, and an error in amber or red. Then a line and the pull requests with their state's icon and number; those without room under the row are left out.
- **Timing:** it opens after 150ms, at once when another one was open less than 400ms ago, and closes as soon as the pointer leaves.

| State | |
| --- | --- |
| Pull requests, an issue | [server-cache](http://127.0.0.1:5800/?thread=server-cache&state.shell.pinHoverCard=on) |
| Failed, out of usage | [red](http://127.0.0.1:5800/?thread=free-space&state.shell.pinHoverCard=on), [amber](http://127.0.0.1:5800/?thread=performance&state.shell.pinHoverCard=on) |
| Handed over from another provider | [node](http://127.0.0.1:5800/?thread=node&state.shell.pinHoverCard=on) |

**Narrow:** it never leaves the window; what is too long ends in an ellipsis.

**Keyboard:** Escape closes it. It never takes the focus, and does not open while a menu, a dialog or the thread details are open, or while something is dragged.

**Unlike the app:** the app's card also opens while the thread details are open, and Escape does not close it.

### Settings

[The window](http://127.0.0.1:5800/?thread=orbit-task-receipt&state.shell.settings=Appearance), over a scrim of 50% `#0a0c10`.

- **Frame:** a window like the [main one](#window): at most 1040 by 720px, 24px from the window's edges, 18px corners, the outer shell's fill, a 1px line around its outside, a shadow of 48px, 16px down, 33% black.
- **Top bar:** 44px of bare shell, without a line. "Settings / Appearance" 14/20 medium, 20px from the first card's start, what follows the first word muted and regular. Close is a 28px button with 10px corners, 11px before the second card's end.
- **Two cards,** the pages at the left (208px, at most 34%) and the page at the right: 14px corners, 4px from the frame's edge and from each other, no line around or between them, the same background.
- **Pages:** a [side list](#panel-bars) as in any panel, its search in a bar that stays while the rows scroll. A page's 16px icon has its centre under that of the search's icon, its name starts under the search's text. While something is searched none is chosen.
- **A page:** a column of at most 720px, 28px at the sides, 20px above, 32px below. Groups stand 20px apart, each with its name over it (13/20 medium, 8px above it) in a container with 12px corners, a 1px line and the control fill, a line between two rows. A row has 12px above and below and 14px at the sides: its name over an explanation in muted text, and its control or value at the end.
- **Themes:** a row each, its colours in a pill, its name, and "Active" with a check at the chosen one, which has the selected fill.

| Page | |
| --- | --- |
| Drawn | [Appearance](http://127.0.0.1:5800/?thread=orbit-task-receipt&state.shell.settings=Appearance), in the [light](http://127.0.0.1:5800/?thread=orbit-task-receipt&theme=light&state.shell.settings=Appearance) |
| Only as rows with a value | [General](http://127.0.0.1:5800/?thread=orbit-task-receipt&state.shell.settings=General), [Terminal](http://127.0.0.1:5800/?thread=orbit-task-receipt&state.shell.settings=Terminal), [Connections](http://127.0.0.1:5800/?thread=orbit-task-receipt&state.shell.settings=Connections), [Providers](http://127.0.0.1:5800/?thread=orbit-task-receipt&state.shell.settings=Providers), [Scheduled tasks](http://127.0.0.1:5800/?thread=orbit-task-receipt&state.shell.settings=Scheduled+tasks), [Keyboard](http://127.0.0.1:5800/?thread=orbit-task-receipt&state.shell.settings=Keyboard) |
| Search | type in it: the rows of all pages that match, under their page's name. The app's search finds every setting and stays so; the lab's leaves out the Window settings, such as transparency |

**Narrow:** it keeps 24px around it; the pages get at most 34% of the width, and explanations wrap.

**Light and dark:** the values are under [Colours](#colours); nothing else differs.

**Keyboard:** as in the app: ⌘, opens and closes it, Escape and a click beside it close it, and the focus goes back to where it was. While the search has the focus its container has the focus line.

**Unlike the app:** the list of pages stays the app's, with Editor and Passwords; the lab's "Projects" is only a sample.

**Not part of this:** the controls on the pages (switches, fields, choices, forms, tables). They stay as they are in the app, in the groups and rows described here; its switch is 34 by 20px, larger than the one the lab draws here.

## The approved panels

All of them stand on the panel's own surface, with its 14px corners. All but Terminal have a [bar](#panel-bars) on top. The links open in the dark; add `&theme=light` for the light one, and `&state.shell.panel=maximized` for a wide panel. The State inspector at the right of the lab has the same states.

### Browser

[The panel](http://127.0.0.1:5800/?panel=browser), with an invented page.

- **Bar,** with its line: back, forward and reload; the address, with a globe, as wide as fits; appearance, DevTools and open in the system browser. Appearance goes from System to Dark to Light, its icon shows the one that is on, and it is tinted while that is not System.
- **Page:** from edge to edge between the lines of the two bars, without a margin or a border.
- **Orbit toolbar:** a bar at the bottom, its line above it, words 12/16 and icons 14px. In containers: how many requests there were, then the current one with status, method and route, which takes the free width; time, memory, queries and models; Orbit; the versions of Laravel and PHP. An amber 6px dot on an icon marks duplicate or slow queries, or a stopped process.
- **Flyout** of a part of that toolbar: on top of the bar, 4px from the panel's sides, 12px corners, 384px high. Its 44px header is dragged to resize it, from 192px to 4px below the page's top. It opens 75ms after the pointer comes and closes 120ms after it leaves; a click keeps it open, and its button stays filled. While one is kept open, hovering another part shows that one, and it comes back 120ms after the pointer leaves. What is in it, with its own tabs and labels, is as in the app.

| State | |
| --- | --- |
| The page's app has no Orbit bridge | [no toolbar](http://127.0.0.1:5800/?panel=browser&state.browser.bridge=off), and the page ends at the panel's corners |
| A flyout | `state.browser.toolbar=`[`requests`](http://127.0.0.1:5800/?panel=browser&state.browser.toolbar=requests), [`request`](http://127.0.0.1:5800/?panel=browser&state.browser.toolbar=request), [`timings`](http://127.0.0.1:5800/?panel=browser&state.browser.toolbar=timings), [`memory`](http://127.0.0.1:5800/?panel=browser&state.browser.toolbar=memory), [`database`](http://127.0.0.1:5800/?panel=browser&state.browser.toolbar=database), [`models`](http://127.0.0.1:5800/?panel=browser&state.browser.toolbar=models), [`orbit`](http://127.0.0.1:5800/?panel=browser&state.browser.toolbar=orbit), [`environment`](http://127.0.0.1:5800/?panel=browser&state.browser.toolbar=environment) |
| Orbit's controls | [loaded](http://127.0.0.1:5800/?panel=browser&state.browser.toolbar=orbit&state.browser.orbit=loaded); before, only the button that loads them |

**Narrow:** the address gives way. In the toolbar the versions go below 672px and the route is shortened to 12 characters below 400px; measurements without room go whole, the last one first.

**Unlike the app:** the app's Vault login button and "Waiting for Vault…" are not in the lab: they stay at the end of the address, the button 24px as in any container.

### Database

[The panel](http://127.0.0.1:5800/?panel=database), on an invented database. Its queries really run.

- **Bar,** with its line: the connection, as wide as fits, with a database or Vault icon, its name and, muted, its address (none for one from Vault); refresh and disconnect; play (Run query, ⌘↵), off while there is no query.
- **Connection menu:** from the left edge of the connection, 4px under it, 340px wide and at most 420px high. A search on top, then Connections, each with its address, and Vault, without; a check at the open one. Arrows, Enter and Escape work from the search. At the bottom, always in sight, what can be done, which depends on where the open connection comes from: Add connection always; for the project's own (`.env`) also Copy to a new connection; for one that was added by hand also Edit connection and Delete connection; for one from Vault nothing else.
- **Tables,** at the left: 29% of the panel, 100 to 208px, a line at their right. A search, then a [side list](#panel-bars) of names without icons.
- **Query:** a [text box](#parts) level with the tables' search, 4px from the edges, at most 45% of the panel's height. JetBrains Mono, a tab is 4 wide.
- **Results:** underlined tabs, Rows and Structure, each with its count, and at the end of the row the duration. When rows were cut off, "First 500 rows" stands before it, and Rows has no count. The first column starts under the tab's word. Rows are 12/17 JetBrains Mono, 10px above and below and 12px beside a value, at most 288px a column, with a line under each; the header stays while they scroll; NULL is muted and in italics. Structure lists one column per row: its name, a key at a primary one, then type, nullable and default.

| State | |
| --- | --- |
| Nothing connected, but known | [Choose a connection](http://127.0.0.1:5800/?panel=database&state.database.env=off): the bar has no line, only the connection and Add connection, and the known ones are listed below |
| Nothing known | [No database connected](http://127.0.0.1:5800/?panel=database&state.database.env=off&state.database.vault=none), why, and Add connection |
| Only the project's own | [without Vault](http://127.0.0.1:5800/?panel=database&state.database.vault=none) |
| Add or edit | Add connection opens the form in the panel, at most 420px wide: name, driver, host and port (for SQLite a file), database, username, password, then Cancel and Save connection. "Forget saved connections" in the inspector undoes it |
| Running, failed | press play; a wrong query shows its error in place of the rows |
| No table chosen | "Pick a table, or write a query and press ⌘↵." and "Pick a table to see its columns.", muted, under the first tab's word |

**Narrow:** the address is shortened before the name. The tables keep at least 100px, tabs and results scroll sideways.

**Unlike the app:** the app keeps the last rows until a running query answers, and colours the query with its editor's theme.

### Files

[The tree](http://127.0.0.1:5800/?thread=files-walkthrough&panel=files) and [an opened file](http://127.0.0.1:5800/?thread=files-walkthrough&panel=files&file=app/Http/Controllers/OrderController.php&start=16&end=20), with `file`, and `start` and `end` for the lines to show.

- **Tree:** a bar without a line: search; refresh, and expand or collapse all. Then the rows: 28px, 2px apart, 19px further in for every level, the icon under the search's.
- **Opened file:** one bar over the file and the tree beside it. The path in a container, each folder at most 160px, a chevron after it that opens a 260px menu of that folder, and a fade where it is cut off; then what the file's type offers; then ⋯ and the file tree. The path starts with the project.
- **What a type offers:** open in the browser (HTML, PDF), add selection (while text is selected), annotations (a rendered diagram), rendered or source (Markdown, tables, diagrams), word wrap (source), copy.
- **Tree beside a file:** at the right, with a line before it, 256px wide. Its edge is dragged from 160 to 560px, at most 45% of the panel, and that is remembered.
- **⋯ and a right click on a row:** a 220px menu: Open and Reveal in Finder (both only for files on this Mac), Copy relative path, full path or mention, Add to chat. A row can also be dragged to the composer.

| File | |
| --- | --- |
| Source | [PHP](http://127.0.0.1:5800/?thread=files-walkthrough&panel=files&file=app/Models/Order.php): line numbers, a symbol opens on ⌘click |
| Markdown, a table | [rendered](http://127.0.0.1:5800/?thread=files-walkthrough&panel=files&file=README.md), [as cells](http://127.0.0.1:5800/?thread=files-walkthrough&panel=files&file=database/orders.csv) of 160px, the first 1,000 rows |
| Diagram | [Mermaid](http://127.0.0.1:5800/?thread=files-walkthrough&panel=files&file=docs/flows/order/place.mmd): its source, or rendered with the button in the bar, which is remembered. Then its title, kind and status stand in the path, and the zoom floats at the bottom right |
| Image, PDF, HTML | [image](http://127.0.0.1:5800/?thread=files-walkthrough&panel=files&file=public/images/logo.png), [PDF](http://127.0.0.1:5800/?thread=files-walkthrough&panel=files&file=docs/invoice.pdf) (opens in Browser), [HTML](http://127.0.0.1:5800/?thread=files-walkthrough&panel=files&file=public/welcome.html) |
| Orbit document | [a tab of its own](http://127.0.0.1:5800/?thread=files-walkthrough&panel=files&file=orbit-document://orders/341): project, path and revision, "Read-only", refresh, and no tree. [Loading](http://127.0.0.1:5800/?thread=files-walkthrough&panel=files&file=orbit-document://orders/341&state.files.orbit=loading), [refreshing](http://127.0.0.1:5800/?thread=files-walkthrough&panel=files&file=orbit-document://orders/341&state.files.orbit=refreshing), [not found](http://127.0.0.1:5800/?thread=files-walkthrough&panel=files&file=orbit-document://orders/341&state.files.orbit=not+found), [unreachable](http://127.0.0.1:5800/?thread=files-walkthrough&panel=files&file=orbit-document://orders/341&state.files.orbit=unreachable) |

| State | |
| --- | --- |
| Tree | [loading](http://127.0.0.1:5800/?thread=files-walkthrough&panel=files&state.files.tree=loading), [error](http://127.0.0.1:5800/?thread=files-walkthrough&panel=files&state.files.tree=error), [empty folder](http://127.0.0.1:5800/?thread=files-walkthrough&panel=files&state.files.tree=empty+folder), [connecting](http://127.0.0.1:5800/?thread=files-walkthrough&panel=files&state.files.tree=connecting), [waiting for the folder](http://127.0.0.1:5800/?thread=files-walkthrough&panel=files&state.files.tree=waiting+for+the+folder), [no thread](http://127.0.0.1:5800/?thread=files-walkthrough&panel=files&state.files.tree=no+thread), [folder refused](http://127.0.0.1:5800/?thread=files-walkthrough&panel=files&state.files.tree=folder+refused) |
| File | [loading](http://127.0.0.1:5800/?thread=files-walkthrough&panel=files&file=app/Models/Order.php&state.files.preview=loading), [error](http://127.0.0.1:5800/?thread=files-walkthrough&panel=files&file=app/Models/Order.php&state.files.preview=error), [missing](http://127.0.0.1:5800/?thread=files-walkthrough&panel=files&file=app/Models/Invoice.php), [cut off](http://127.0.0.1:5800/?thread=files-walkthrough&panel=files&file=app/Models/Order.php&state.files.preview=truncated), [the lines have changed](http://127.0.0.1:5800/?thread=files-walkthrough&panel=files&file=app/Models/Order.php&state.files.preview=lines+changed) |
| A folder's menu | open a chevron, with `state.files.folder=loading` or `error` |
| Files on another machine | [node-2](http://127.0.0.1:5800/?thread=files-walkthrough&panel=files&state.files.machine=node-2), without Open and Reveal in Finder |

**Narrow:** what the type offers moves into ⋯ and comes back, as described under [Panel bars](#panel-bars). Below 540px "Read-only" is its lock alone.

### Devices

[The list](http://127.0.0.1:5800/?panel=devices), with invented Macs, simulators and virtual machines (`devicesFixture.ts`). A Mac has two switches: **Screen**, its desktop, and **Simulators**, its iOS simulators, connected iPhones and Android emulators. Orbit's Mac VMs always have both.

- **Bar,** without a line: a search; refresh and Manage. It searches by name, type, state and Mac, keeps its text while a device is open, and is off where there is nothing to search.
- **Groups:** one per Mac that is on, then Virtual Machines. A heading with the Mac's icon, name and state, and ⋯ (Allow agents to use devices, then Screen and Simulators) or refresh; then its card. A Mac that is off is not listed: it is turned on under Manage.
- **Card:** from the search's left edge to Manage's right one, at any width: 16px corners, 12px between groups. A row is 44px: a 32px tile 6px from the edge, the name (13px, medium) over its state (12px, muted), and its actions at the end.
- **Tile:** filled, without a border, its colour saying what it is: a Mac or a screen white (dark in light), iPhone and iPad `#346bf1` (`#1b4ed8`), Android `#1fa862`, a problem in its own colour.
- **Words:** only the state stands under a name; the type and the Mac are in the tooltip. A normal state is grey, only a problem has a colour.
- **Actions** are icons in a container, in one column with ⋯ and refresh: power off and open, or start. While one runs, a spinner. Only "Fix" keeps its word. Nothing in Devices is fully round but its switches.
- **[A device](http://127.0.0.1:5800/?panel=devices&devices-state=stream):** a bar with its line. Home and rotate (on Android home, back and recents); tools, save a screenshot, switch device, power off; at the end annotate and the queue with its count. Below, the screen, as large as fits.
- **[Its tools](http://127.0.0.1:5800/?panel=devices&devices-state=stream-tools):** at the right, 288px, under a bar with their name and close: the app in front, launch another, the event log.
- **[A Mac's screen](http://127.0.0.1:5800/?panel=devices&devices-state=vm-stream):** a bar with its line: what is open, as a selector of all screens, parked ones marked; its controls. Below, the desktop.
- **[Manage](http://127.0.0.1:5800/?panel=devices&devices-state=manage):** a bar with its line, back to Devices and the title. A card per Mac with both switches, whether each is ready, the tools' versions, and agents' access under Simulators.

| State | |
| --- | --- |
| Every Mac is off | [Turn on a Mac](http://127.0.0.1:5800/?panel=devices&devices-state=no-devices), with both switches per Mac |
| Simulators are being set up | [installing](http://127.0.0.1:5800/?panel=devices&devices-state=enabling), [starting](http://127.0.0.1:5800/?panel=devices&devices-state=enabling&state.devices.enablingStage=starting); Screen works already |
| Xcode is missing | [in the list](http://127.0.0.1:5800/?panel=devices&state.devices.node3Simulators=needs+Xcode), and [what to do](http://127.0.0.1:5800/?panel=devices&devices-state=needs-xcode); Screen and Android work |
| A Mac is offline | [last seen, and what resumes](http://127.0.0.1:5800/?panel=devices&devices-state=node-offline) |
| Device | [connecting](http://127.0.0.1:5800/?panel=devices&devices-state=loading), `state.devices.loadingKind=`[`starting device`](http://127.0.0.1:5800/?panel=devices&devices-state=loading&state.devices.loadingKind=starting+device) or [`finding devices`](http://127.0.0.1:5800/?panel=devices&devices-state=loading&state.devices.loadingKind=finding+devices), [no input](http://127.0.0.1:5800/?panel=devices&devices-state=stream&state.devices.input=disconnected), [video lost](http://127.0.0.1:5800/?panel=devices&devices-state=stream-error) |
| A Mac's screen | [connecting](http://127.0.0.1:5800/?panel=devices&devices-state=vm-stream&state.devices.vmConnection=connecting), [disconnected](http://127.0.0.1:5800/?panel=devices&devices-state=vm-stream&state.devices.vmConnection=disconnected), [not allowed](http://127.0.0.1:5800/?panel=devices&devices-state=vm-stream&state.devices.vmConnection=TCC+required), [locked](http://127.0.0.1:5800/?panel=devices&devices-state=vm-stream&state.devices.vmNotice=screen+locked), [a secure text field](http://127.0.0.1:5800/?panel=devices&devices-state=vm-stream&state.devices.vmNotice=secure+text+field), [no keyboard access](http://127.0.0.1:5800/?panel=devices&devices-state=vm-stream&state.devices.vmKeyboard=missing) |

**Narrow:** at 480px and less Manage is its icon alone. Below 540px the tools lie over the screen, under the controls.

**Unlike the app:** the app names what a platform needs on a page with a bar and its line, back to Devices, as Manage has; every normal state is grey words, "Ready" in a Mac's heading too; a refused switch and an error stay in sight, whatever is searched. A Mac whose display cannot be resized is fitted, and a notice under the bar says so.

### MCP

[The panel](http://127.0.0.1:5800/?panel=mcp), on an invented server that answers.

- **Bar,** without a line: the servers' menu; transport and address in one container; reload (while connected) and connect, whose icon is green while it is connected.
- **Sections:** underlined tabs 12px under the bar's containers, with their line: Tools, Resources, Prompts, Log, Server, with counts. The server's name is at the end, with a green dot. In [Log](http://127.0.0.1:5800/?panel=mcp&state.mcp.section=Log) the button that clears it.
- **List,** at the left of [Tools](http://127.0.0.1:5800/?panel=mcp), [Resources](http://127.0.0.1:5800/?panel=mcp&state.mcp.section=Resources) and [Prompts](http://127.0.0.1:5800/?panel=mcp&state.mcp.section=Prompts): 35% of the panel, 116 to 208px, a line at its right. A search, then a [side list](#panel-bars). Resources with an argument stand under "Templates".
- **Item:** underlined tabs right under the line, level with the search: Overview and Playground. In Playground, form or JSON (tools) and play (Call tool, Read resource, Get prompt, ⌘↵) at the end.
- **[Overview](http://127.0.0.1:5800/?panel=mcp):** what the item is (its name 14/20 semibold, its hints as [pills](#parts), its text 13/20 muted), then Arguments, then Example inputs, open until they are closed. Each of these two under a 38px row with its name and count. A line from edge to edge between the parts, one as wide as the text between arguments, none at the end. An argument has 14px above and below it: its name, a red asterisk when it is required, its type as a pill; then its text, its choices and its examples.
- **[Playground](http://127.0.0.1:5800/?panel=mcp&state.mcp.detail=Playground):** an argument is a label over its field, 6px between them, 14px from one to the next. The label has the name in the text colour, the asterisk and the type, 12px and muted, at the x of the tabs' words. The field is a text line, a text box for an object or a list, or a choice that looks like a text line and opens a menu. Yes or no is a checkbox before its label. The arguments take at most half the height, then scroll and fade out at the bottom while there are more. What is wrong with one stands in red under it.
- **As JSON:** all arguments in one text box, and the schema below. A value that is not finished is kept aside, and has to be fixed or discarded.
- **Result:** underlined tabs 12px under the last field: Result, with a red "Error" pill after an error, and JSON; at the end the time, formatted or raw, and copy.
- **[Server](http://127.0.0.1:5800/?panel=mcp&state.mcp.section=Server):** what it says of itself, then its name, and for STDIO the folder and environment variables, else headers, as [names with values](#parts), with "Add variable" or "Add header" under the rows, and below that "Show typed values" once there is a row. A saved secret is never shown, only that there is one.

| State | |
| --- | --- |
| Connection | [not connected](http://127.0.0.1:5800/?panel=mcp&state.mcp.connection=not+connected), [connecting](http://127.0.0.1:5800/?panel=mcp&state.mcp.connection=connecting), [failed](http://127.0.0.1:5800/?panel=mcp&state.mcp.connection=error), [replaced by another](http://127.0.0.1:5800/?panel=mcp&state.mcp.connection=session+replaced), [not in Conn](http://127.0.0.1:5800/?panel=mcp&state.mcp.connection=no+host). What is wrong stands between the bar and the sections |
| Lists | [loading](http://127.0.0.1:5800/?panel=mcp&state.mcp.lists=loading), [empty](http://127.0.0.1:5800/?panel=mcp&state.mcp.lists=empty), [failed](http://127.0.0.1:5800/?panel=mcp&state.mcp.lists=error), [a server with tools only](http://127.0.0.1:5800/?panel=mcp&state.mcp.lists=tools+only), which has no Resources and Prompts |
| Call | [running](http://127.0.0.1:5800/?panel=mcp&state.mcp.detail=Playground&state.mcp.call=running), [refused](http://127.0.0.1:5800/?panel=mcp&state.mcp.detail=Playground&state.mcp.call=refused), [the tool's own error](http://127.0.0.1:5800/?panel=mcp&state.mcp.detail=Playground&state.mcp.call=tool+error) |

**Narrow:** at 440px and less the server's name at the end goes. Sections and tabs scroll sideways. A type without room goes before its argument's name is shortened.

**Unlike the app:** the row with the tool's name and "Call" is gone, its two buttons stand at the end of the item's tabs; a choice is Conn's menu, not the system's; a boolean's checkbox stands before its label; types and hints are pills; example inputs are open; formatted or raw and copy are in the row of Result, not over the text, and Error follows the tab's word. What the app shows and the lab's server never returns stays: several blocks, images, structured content, exact numbers.

### API

[The panel](http://127.0.0.1:5800/?panel=api), with invented requests that are answered.

- **Bar,** without a line: the menu of saved requests; method and address in one container; play (Send request, ⌘↵), off without an address. The menu also has New request, Duplicate, Delete, and opens Query parameters and Authentication.
- **Request:** underlined tabs 12px under the bar's containers, with their line: Headers, with the count of those that are on, and Body. Params and Auth are there while they are open. At the end what the tab needs: a button that adds a header, a parameter or a field; for the body its size and its format (JSON, Raw, Form, None, and Format JSON); for Auth its type.
- **Headers, parameters, form fields:** [names with values](#parts). The parameters and the address follow each other: the rows show a value as it is, the address has it encoded (`R&D`, `R%26D`), and one that is off is kept.
- **Body:** a [text box](#parts), 4px from the line and the edges, coloured by its format or its content type. No body for GET and HEAD, which says so.
- **Response:** underlined tabs 12px under the last field: Response, with the status as a pill (green, blue from 300, amber from 400, red from 500), and Headers with their count. On Response at the end: time, size, formatted or raw, and copy. The text is 12/18, coloured, 12px from the edges. Every request keeps its own response, also while another is sent.
- **Height:** the request takes what it needs, at most 45% of the panel, then scrolls; the response has the rest. No line between them, the space sets them apart.
- **Orbit toolbar:** [Browser's](#browser), at the bottom, once a response has brought its data.

| State | |
| --- | --- |
| Not sent yet | ["Send the request to see the response."](http://127.0.0.1:5800/?panel=api&state.api.state=empty) |
| Under way | [Sending…](http://127.0.0.1:5800/?panel=api&state.api.state=sending); play is a spinner |
| No answer | [the error](http://127.0.0.1:5800/?panel=api&state.api.state=error) in amber under the tabs, no status |

**Narrow:** the address gives way, tabs scroll sideways, and of time and size the size goes first.

**Unlike the app:** the round paper plane is the play button; what adds a row is in the tabs' row instead of under the list; a row is a container instead of a line; the body has a box; a form has fields instead of one text; the status follows the word Response; formatted or raw and copy are always there, not only on hover.

### Terminal

[The panel](http://127.0.0.1:5800/?panel=terminal), with invented output; nothing can be typed. It is the exception among the panels: it has no bar, and its actions float over its content.

- **Actions:** clear and restart in one container, 4px from the card's top and right edge. They stay while the output scrolls under them.
- **Text:** 13/18 JetBrains Mono on the card's own surface, 16px from the left, 12px from the right. The first row is centred on the two buttons, so it starts 9px under the card's top. Only whole rows show, at least 12px stay free under the last, and there is no scrollbar. The 16 colours are the app's.
- **Cursor:** an outline of one character, filled while the terminal has the focus.
- **Message:** under the output, 13/20 muted, 16px from the sides and 8px above and below, with a line over it. None while the shell simply runs.
- **The machine** is not named; a screen reader hears "Terminal on node-2".
- **[Under the thread](http://127.0.0.1:5800/?thread=orbit-task-receipt&state.shell.terminalDrawer=open)** (⌘J) it is the same panel, inside the thread's card: 280px high, a 1px line over it, and the card's own corners at the bottom. The composer keeps its 4px, now from that line. The line is dragged for the height, from 180px to three quarters of the window's height (the lab takes the card's), a double click sets it back; only the pointer's shape says so, 3px on either side. It has no tabs and no close button: ⌘J closes it, and so does its button in the top bar while the right panel is closed. In the app the two are one view of one shell, so while the right panel shows Terminal it is not under the thread; the lab shows both.

| State | |
| --- | --- |
| On another machine | [connecting](http://127.0.0.1:5800/?panel=terminal&state.terminal.session=connecting), [reconnecting](http://127.0.0.1:5800/?panel=terminal&state.terminal.session=reconnecting), [keys may be lost](http://127.0.0.1:5800/?panel=terminal&state.terminal.session=input+lost), [exited](http://127.0.0.1:5800/?panel=terminal&state.terminal.session=exited), [failed](http://127.0.0.1:5800/?panel=terminal&state.terminal.session=failed), [not running](http://127.0.0.1:5800/?panel=terminal&state.terminal.session=not+running) |
| On this Mac | [running](http://127.0.0.1:5800/?panel=terminal&state.terminal.machine=this+Mac), [checking the folder](http://127.0.0.1:5800/?panel=terminal&state.terminal.machine=this+Mac&state.terminal.session=checking+folder), [exited](http://127.0.0.1:5800/?panel=terminal&state.terminal.machine=this+Mac&state.terminal.session=exited), [failed](http://127.0.0.1:5800/?panel=terminal&state.terminal.machine=this+Mac&state.terminal.session=failed) |

**Narrow:** lines wrap as in any terminal, and the actions keep their corner, over the first rows.

**Light and dark:** the background is the card's in both, [light](http://127.0.0.1:5800/?panel=terminal&theme=light).

**Keyboard:** as in the app, unchanged: copy, paste, select all and scrolling back are the panel's own, the other keys go to the shell while the terminal has the focus.

**Unlike the app:** under the thread the app's composer keeps its own distance from the line. In the app a cell's height follows the terminal's settings; the first row stays centred on the actions, but starts at least 4px under the card's top.

### Diff

[The panel](http://127.0.0.1:5800/?panel=diff), with an invented change.

- **Bar,** with its line: in one container what is compared (scope, and with a branch its base and head, a divider between the two); files and lines as text; at the end refresh, ignore whitespace, split or unified, wrap lines and the file list. What is on is pressed.
- **List,** at the left, 216px, dragged from 140 to 420px at the 1px line beside it, a double click sets it back: a [side list](#panel-bars) without a search, so its first row stands 4px under the bar's line. A 14px icon of the file's type, 6px, the path, and its lines in green and red. It follows the file at the top of the diff.
- **A file's head:** 34px with its line. Icon, path (medium), lines and checkbox are centred 18px under its top: level with the first row of the list, 4 and half of 28px under the same line. It stays at the top while its file scrolls, and the next one pushes it out; nothing in it moves then.
- **Viewed:** the [checkbox](#parts) at the head's end, its centre exactly under that of the file list's button in the bar. It reacts in the 28px around it. The scrollbar lies over the diff and takes no width, so the checkbox stays there when it shows.
- **Lines:** 20px, 13px JetBrains Mono. A hunk's header is 27px with its line, muted, on a slightly lighter ground. Unified: two columns of numbers (36 and 37px), the sign in 18px, the code. Split: one column of numbers (38px) on each side, a line between the two. Added and removed lines are tinted, their numbers more strongly. 12px stay free under every file, and another 24px under the last, so 36px in all.

| State | |
| --- | --- |
| Split, wrapped, whitespace ignored, list closed | press their buttons |
| Without files | [no changes](http://127.0.0.1:5800/?panel=diff&state.diff.content=no+changes), [loading](http://127.0.0.1:5800/?panel=diff&state.diff.content=loading), [error](http://127.0.0.1:5800/?panel=diff&state.diff.content=error), [no thread](http://127.0.0.1:5800/?panel=diff&state.diff.content=no+thread): one muted line in the middle, the bar stays |
| What can be compared | [Git and turns](http://127.0.0.1:5800/?panel=diff), [Git only](http://127.0.0.1:5800/?panel=diff&state.diff.scopes=git), [turns only](http://127.0.0.1:5800/?panel=diff&state.diff.scopes=turns), [nothing](http://127.0.0.1:5800/?panel=diff&state.diff.scopes=none) |

**Narrow:** the base and head are shortened first. Below 560px the number of files goes, below 440px the number of lines, and the list gets at most 45% of the width.

**Light and dark:** the tints of changed lines are the app's in both; the rest is under [Colours](#colours).

**Keyboard:** as in the app.

**Unlike the app:** in a narrow bar the app shortens the head first and then the base, where the lab cuts a long base off; its scrollbar starts under the pinned head, so it takes no press from the checkbox. What the lab does not draw stays: the review of a pull request's file (threads, drafts, the verdict), and opening a definition from the code.

## Panel groups

A panel group in a window of its own: [with three panels](http://127.0.0.1:5800/?panel-group=mission-control.devices.browser), and [with one](http://127.0.0.1:5800/?panel-group=browser). The links open in the dark; add `&theme=light` for the light one. What only the mock does is under [What the mock fakes](#what-the-mock-fakes); all else is the design.

### The model

- **A panel group** is a bar of tabs that shows one panel at a time.
- **Every thread has exactly one,** which can be shown or hidden: its right panel. It stands in Conn's own window, and its measures are under [Window](#window).
- **More of them** can be opened, each in a window of its own, made to stand on another display. Only these belong to no thread: such a window has no thread list, no composer and no thread's title, and stays as it is when another thread is opened. This section is about them.
- **Can be in such a window:** Mission Control, Browser, Database, MCP, API and Devices, each as often as one likes, also twice in one window.
- **Can not:** Terminal, Files and Diff. They are only in a thread's own group, and nothing offers to open them in a window.
- **Always a new one:** opening a panel in a window makes a new one, that starts as a new panel does. The thread's own tab stays, with what is in it. Nothing is moved or shared between the two, not even drafts.
- **Each panel keeps its state** while another tab shows, while tabs change places and while the bar is hidden: what was typed, how far it was scrolled, what was open.
- **The rule:** the window covers none of a panel's controls, and nothing comes or moves because the pointer is somewhere. Only a tab's icon turns into its cross.

### The window

From top to bottom: the bar, and right under it the panel's card, with 2px of the shell at its other three sides.

| Measure | Value | Token |
| --- | --- | --- |
| Bar | 36px: 4px, the tabs' 28px, 4px. From the window's top edge to the card, over the window's whole width | `--bar-control`, `--control-inset` |
| Window's corners | 16px, all four: those that macOS (27.2) gives every normal window. The native window has the system's own shape | `--group-window-radius` |
| Around the card | 2px of the shell at the left, the right and the bottom, so that all curves are parallel: the window's 16px less 2 are the card's 14px, and less the 4px in it the 10px of a container | `--group-window-inset` |
| Card | 14px on all four corners, as every card. Behind them is the shell | `--shell-radius` |
| Line along the card | 1px at the left, the right and the bottom, on the card's outermost pixel, none at the top | `--list-line` |
| Window buttons | the centre of the red one 20px from the left and 18px from the top. In the mock dots of 14px, 9px apart, so the first starts 13px from the left and 11px from the top, and the others have their centres at 43px and 66px | |
| First tab | starts at 82px. Its icon has its centre at 100px, its name starts at 114px | |
| "+" | 28px square, 4px after the last tab, 10px corners, a 16px icon | `--bar-control`, `--control-corner` |
| Bare at the bar's end | at least 28px, however many tabs there are | |
| Smallest window | 360 by 280px | |

| Colour | Token | Dark | Light |
| --- | --- | --- | --- |
| Shell: the bar and around the card | `--shell-fill` over the window's material in dark, `--chrome` in light | `#25292d` at 60%; `#27292b` on a neutral grey | `#eeeeee`, opaque |
| Card, opaque | `--side` | `#1a1e21` | `#fbfbfb` |
| Line along the card | `--list-line` | `#272b2e` | `#e9e9eb` |
| Open tab, hovered tab | `--selected` on the bar | `#ffffff` 7.5% | `#000000` 9%, so `#d8d8d8` |
| A tab while it is dragged, opaque | the bar with 12% of the text colour | `#3c3e41` | `#d3d3d4` |
| Hovered "+" | `--hover` on the bar | `#ffffff` 5% | `#000000` 6%, so `#e0e0e0` |
| Icon and name of an open or hovered tab and of a single panel; a hovered "+" | `--ink` | `#fbfcfd` | `#27272a` |
| Icon and name of the other tabs, "+" | `--muted` on the shell; in dark with 44% of the text colour | `#bcbec0` | `#64646d` |

**The shell is glass in dark.** It is the same material as the outer shell of Conn's own window, and in the app one implementation serves both: the window's material (`vibrancy.rs`) and the colour over it (`outer_shell_fill` in `conn-ui`).

- **Dark:** the shell's colour at 60% over macOS's under-window material, so what is behind the window shows, blurred. With Reduce Transparency it is opaque, as there.
- **Light:** opaque, as there: a tint over the material would take its colour from the desktop, and the card would no longer stand out from the shell.
- **Always on:** in Conn's own window the material follows whether the window is active. Here it looks the same while the window is not, because these windows mostly stand on a second display while another window is in use. In the app that is the view's state: active, instead of following the window.
- **Nothing more:** no highlight, no reflection, no refraction. The card and all in the panel are opaque (`card_solid_fill`), unlike the cards in Conn's own window, which in dark let some of the shell through.
- **Quiet text is brighter in this bar:** over a bright desktop the shell gets brighter too, and `#8e9092` would fall to 2.8:1. In the mock the brighter one keeps at least 4.5:1, also with white behind the window. Menus are opaque and keep the usual one.

**The card and its line**

- **The line** is that of a panel's own dividers, so that these run into it, without a gap and without a darker crossing. It takes no room: the panel does not move for it.
- **How the line ends:** it gets thinner along the card's two top corners until it is gone, with no end to see. That is what a border of 1px at three sides and 0 at the top does on a shape with 14px corners: its inner edge has corners of 13px at the bottom, and of 13 by 14px at the top. There is no line around the bar and none between the bar and the card.
- **The corners** cut all that a panel draws up to its edge, the line included.
- **No half pixel:** a card in Conn's own window has an unseen edge of half a pixel (`--card-edge`). Here it has none, or the dividers would end before the line.
- **Window buttons and the panel's first icon:** the red button stands right over the first button in a panel's bar, and does not move when another tab shows. Where a panel starts with a row or a field, its icon stands with those of every list and field, a little further in. That is meant to be so; do not move them.

| Panel | Centre of its first icon | From the red button's |
| --- | --- | --- |
| Browser (Back), MCP (Servers), API (Saved requests), Mission Control below 720px (Sections) | 20px | 0 |
| Mission Control (Dashboard), Devices (search) | 23.5px | 3.5px |
| Database (connection) | 24px | 4px |

- **Two levels of tabs:** which panel it is stands in the bar, as a filled shape with an icon, 14/20. What is in it stands under the bar, on the card's colour, as words with a line under them, 13/20 and without an icon, or in a container. Keep both as they are, so that they are not taken for each other.
- **Not active:** [the window buttons are grey](http://127.0.0.1:5800/?panel-group=mission-control.devices.browser&state.panel-group.window=inactive), and the shadow is the smaller one of a window in the back. Nothing else changes, the glass neither.

**Holding the window**

- **Moving:** all that is bare in the bar, and the name of a single panel. Tabs, "+" and the window buttons do not move it.
- **Double click** in the same places zooms the window, and again brings its size back. A zoomed window that is dragged away has its own size again, under the pointer.
- **Resizing:** at all four edges and corners.

**⌘B** [hides the bar](http://127.0.0.1:5800/?panel-group=mission-control.devices.browser&state.panel-group.bar=hidden) of the active window and brings it back; another window keeps its own.

- The card then starts 2px under the window's top, so that the shell goes all round it and all four corners stay parallel. The line along it ends at the top corners as before.
- The window's size and place stay. The tabs and the window buttons are gone until ⌘B is pressed again.
- The top 4px of the window, where no panel has a control, still move it, and a double click there zooms it.
- In Conn's own window ⌘B keeps hiding the thread list.

### The tabs in a window

- **A tab:** 28px high (`--bar-control`), 10px corners (`--control-corner`), 8px at its sides, at most 160px wide, 4px to the next. In it a 20px slot with the panel's 16px icon, 4px, then the name, 14/20 regular, which ends in "…" without room. While the pointer is on the tab its slot shows a cross.
- **[One panel](http://127.0.0.1:5800/?panel-group=browser)** is not a tab but the window's title: its icon and its name in the text colour, without a shape, a hover fill, a cross or a menu. They stand exactly where they do on a tab, so nothing moves when a second panel comes. "+" follows as always. The red button closes it.
- **Switching:** a tab shows its panel as soon as it is pressed.
- **Order:** a tab is dragged along the row, from 4px on. It stays under the pointer, and the others make way as soon as another place is nearer. It does not leave the row or its window.
- **"+"** opens a menu with the six panels: Mission Control, Browser, Database, MCP, API, Devices. The chosen one is always a new one, comes at the end and shows.
- **Closing:** the cross, a middle click, or "Close tab". The tab that is now in its place shows, or the last one, as over a thread. When the open tab is not the one that closes, it stays open.
- **The last one:** when a window's last panel closes, the window closes. The red button closes the window with all its panels.
- **[Many tabs](http://127.0.0.1:5800/?panel-group=browser.database.mcp.api*.devices.mission-control.browser.database&state.panel-group.size=small),** also in a narrow window: they keep their width, and the row scrolls sideways, without a scrollbar and without a fade. The open tab is always in full view. "+" and the bare end stay where they are.

### Opening a panel from a thread

| Where | Words | Icon | |
| --- | --- | --- | --- |
| Right click on a tab over a thread | "Open in new window" | `picture-in-picture` | first |
| | "Open in Devices window", with the name of the panel that shows there | `layout` | under it, one for each open window, at most the two used last, the last one first. "+1" at the end, muted, when that window has one more panel |
| | "Close tab" | `close` | after a line. For Terminal, Files and Diff it is the only one |
| "+" over a thread | "Open in new window" | `picture-in-picture` | a button at the end of the row of each of the six panels, 32px wide, its icon 14px and muted. The words are its tooltip |
| | "Open in Devices window" | `layout` | a second such button before it while a window is open, only for the one used last |
| Right click on a tab in a window | "Close tab" | `close` | nothing else |
| "+" in either | "Add panel" | `add` | its tooltip and its name for a screen reader |

- A screen reader hears the panel first for the buttons at a row's end: "Browser: Open in new window".
- A right click opens the [Menu](#parts), 184 to 320px wide, as wide as its words. The add menu hangs from "+", 4px under it and from its left edge, or to the left where there is no room.
- [A new window, or the chosen one](#states-of-such-a-window), comes to the front and is active. The rest of a row in the add menu does what it did: it opens the panel in the thread.

### Unlike a thread's own group

The bar over a thread's right panel stays as it is, 44px high, also when the panel is maximized. The tabs, their cross, their order and how they scroll are the same in both. What differs:

| | In a thread | In a window of its own |
| --- | --- | --- |
| Height | 44px, 8px over and under the tabs | 36px, 4px over and under them |
| First tab | 8px from the panel's edge; 84px when the panel is maximized, to clear the window buttons | 82px from the window's edge |
| At the end | maximize and close | nothing |
| One panel | a tab | the window's title |
| "+" | every panel; shows the one that is open | the six; always a new one |
| A tab's menu | opens in a window, or closes | closes |
| The last tab closes | the right panel is hidden | the window closes |

**Unlike the app today:** its tabs have 8px corners and its "+" is 24px; in a window of its own they are 10px and 28px, as here. It moves a dragged tab when it is let go on another one, not while it is dragged.

### States of such a window

| State | |
| --- | --- |
| Panels | [one](http://127.0.0.1:5800/?panel-group=mission-control), [three](http://127.0.0.1:5800/?panel-group=mission-control.devices.browser), [many](http://127.0.0.1:5800/?panel-group=browser.database.mcp.api*.devices.mission-control.browser.database), [two windows](http://127.0.0.1:5800/?panel-group=mission-control.browser.database,devices.mcp) |
| Size | [small](http://127.0.0.1:5800/?panel-group=mission-control.devices.browser&state.panel-group.size=small), [normal](http://127.0.0.1:5800/?panel-group=mission-control.devices.browser), [zoomed](http://127.0.0.1:5800/?panel-group=mission-control.devices.browser&state.panel-group.size=fill) |
| Not active | [grey window buttons](http://127.0.0.1:5800/?panel-group=mission-control.devices.browser&state.panel-group.window=inactive) |
| Bar hidden | [with ⌘B](http://127.0.0.1:5800/?panel-group=mission-control.devices.browser&state.panel-group.bar=hidden) |
| Behind it | [a picture](http://127.0.0.1:5800/?panel-group=browser.api.devices), [a plain desktop](http://127.0.0.1:5800/?panel-group=browser.api.devices&state.panel-group.desktop=plain) |
| Opened from a thread | [one window](http://127.0.0.1:5800/?thread=orbit-task-receipt&panel=api&state.panel-group.size=small&state.panel-group.opened=mission-control.devices), [two](http://127.0.0.1:5800/?thread=orbit-task-receipt&panel=api&state.panel-group.size=small&state.panel-group.opened=mission-control.devices,browser). Right click on the tab, or press "+" |
| Empty, failed | [no database](http://127.0.0.1:5800/?panel-group=database&state.panel-group.size=small&state.database.env=off&state.database.vault=none), [no answer from Orbit](http://127.0.0.1:5800/?panel-group=mission-control&state.panel-group.size=small&state.tasks.data=unavailable), [no connection](http://127.0.0.1:5800/?panel-group=mcp&state.panel-group.size=small&state.mcp.connection=error): as in a thread |

### What the mock fakes

None of this is the design.

- **The display** is the lab's stage, and a zoomed window fills all of it. Windows open in fixed places, 1000 by 720px, 420 by 640px as "small", two of them side by side or 28px apart. Over a thread they lie on Conn's window, in the same page.
- **What macOS does** is drawn: the window's shape with its 16px corners, the window buttons with their colours (`#ff6058`, `#ffbd2e`, `#28c841`, grey: in dark a quarter of the text colour over the glass, in light `#d1d1d1`) and signs, the shadow, and the 6px outside the window that resize it. The yellow button does nothing, and the green one zooms, as a double click does. In the app all of them are the system's and do what they do in Conn's own window.
- **The State inspector** sets the bar, the size and active or not for all windows at once. `state.panel-group.line=off` shows the card [without its line](http://127.0.0.1:5800/?panel-group=mission-control.devices.browser&state.panel-group.line=off), only to compare. Ctrl+B does what ⌘B does.
- **The glass** is imitated with CSS. The shell's colour and its 60% are the app's; the material under it is not macOS's: a blur of 30px, 1.6 times the saturation and a grey tint (`#2a2a2a`, 60%), chosen by eye. What the app shows is right.
- **The desktop picture** is made of gradients, with bright and dark parts to see the glass on.
- **Two panels of a kind** share what the inspector sets, so MCP's section and what is open in Devices too. In the app every panel has its own.
- **All panels are named by their kind,** so two Browsers have the same name.
- **The URL** has the groups in `panel-group`, over a thread in `state.panel-group.opened`: a dot between two panels, a comma between two windows, a star after the panel that shows when it is not the first.

**The lab leaves open:** where a window opens and how large, and whether it comes back after a restart; which project a panel without a thread works on (Database's own connection, MCP's servers); where annotations from Browser and Devices go; a key to switch tabs, also while the bar is hidden.

## Mission Control pages

Still being designed: do not build from it yet. Tasks and Pull requests are described here. Every other page is a folder in
[`src/mock/mission-control/`](src/mock/mission-control/README.md), which says how to build one in the lab.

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
- **Colours:** a lane is `#202327` / `#f0f0f0` (`--board-lane`), a card `#292c30` / `#ffffff` (`--board-card`): in dark a lane is lighter than the page, in light darker, about as far from it; its title is as dark as muted text on the shell.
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

`npm run check:mission-control` proves this section and the [parts](#parts) it is built from. It builds the lab and serves that build, so nothing reloads under it, opens every page, tab, menu, prompt and state, wide and narrow, dark and light, edits with real clicks and keys, reads what the browser drew, and fails on anything else. Its few exceptions stand on top of `scripts/check-mission-control.mjs` with their reasons. It takes about a minute. Add a word such as `board` or `318` to check only what has it in its name (one that matches nothing fails and lists the names), or the address of a lab that already runs. It needs Chrome (`CHROME_PATH`).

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
