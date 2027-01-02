# Conn Visual Design Specification (GPUI Target)

Use the [desktop design lab](../../../tools/design-labs/lab-gpui/README.md) for visual comparisons. The shared [theme crate](../../../crates/conn-theme) owns colors and shell token formulas. Desktop window chrome lives in `crates/conn-app`.

---

## 1. Window & Shell Geometry

| Metric | Value | Notes |
| --- | --- | --- |
| Window outer corner radius | `18px` | Native macOS `NSWindow` mask (`--window-radius`) |
| Shell inset | `4px` | Gap between inset cards and window outer edge (`--shell-inset`, left/right/bottom) |
| Card corner radius | `14px` | All four, on every card, whatever stands beside it: concentric with the native outer `NSWindow` (`18px - 4px`) |
| Header height | `44px` | Transparent over frosted frame (`--shell-header-height`); all header icon/action buttons use `8px` radius matching panel tabs |
| macOS traffic lights center Y | `22px` | Centered on `44px` header, **not** macOS's default `52px` titlebar |
| Fixed right header controls inset | `11px` | `--workspace-controls-right`; aligns last header toggle over panel's last group button |
| Card edge | `0.5px` | Space of the card's own fill around its content, on every side. No line around a card and no top highlight. A frame or fill that touches the content's corner has `13.5px` there (`CardClip`), and is square at a docked bar |
| Gap between cards | `4px` | Bare outer shell over the full height. In the header a `1px` by `16px` `--shell-divider-header` line stands in its middle, only between two cards side by side: not beside a maximized panel. The window is dragged through it. The resize handle takes the gap and `4px` of each card, below the header; the pointer's shape says so, and keyboard focus shows a `2px` `--muted-foreground` line. The arrow keys move it by `8px`. Dragged back from a limit it moves at once |
| Narrow window | below `760px` | The thread list (`233px`) and the right panel (`310px`, at most `82%`) lie over the thread on their own opaque piece of the outer shell, without resize handles. The app's minimum width is `760px`, so only `CONN_GPUI_WINDOW` opens one |
| Thread minimum width | `280px` | Beside an open right panel, which gives way first: in a small window it is drawn under its own `360px` minimum (`264px` beside a `208px` sidebar at `760px`). The kept width returns with the room |
| Sidebar maximum width | `480px` | Less in a small window, as drawn and as dragged: what leaves `640px` after the gap. The kept width returns with the room |
| Sidebar minimum width | `208px` | Railless sidebar (`SIDEBAR_MIN_WIDTH = 208px`); `Hide`/`Show sidebar` locked at `x = 90px`, update button and `Settings` in header, all `28px` with `20px` clearance |
| Thread card & own message | `10px` | The composer's (`chrome::CARD_RADIUS_PX`), on all four corners, also in a group and for a review comment in Diff. `7px` for a card's body, `3px` inside, and for the images, files and code in a message; `4px` for the code body of a card in a message. A code card in the Files preview keeps `14px` and `11px` (`chrome::PANEL_CARD_RADIUS_PX`). GPUI clips to rectangles, so what fills a body to its edges has these corners itself, such as the first and the last row of a drawn diff |
| Thread details & hover card | `10px` | `chrome::thread_card`: the control fill, opaque, a `1px` line and one shadow (`0 8px 24px`, 20% black). The details stand `4px` from the thread card's top and right, `280px` wide or the thread less `24px`, and scroll from `16px` above its bottom; the hover card stands `4px` right of its row, level with its top, at most `320px` wide |
| Floating surface (`dropdown-glass`) corner | `12px` (`rounded-xl`) | Rows inside: `8px` (`rounded-lg`), dividers: `--glass-divider` (`fg` @ 8%) |
| Inset scrollbar | `16px` lane, `6px` thumb | Fully pill-rounded thumb, `5px` inset from card edges |

### Panel windows

A group of panels in a window of its own (`panels/window.rs`). The bar and the edge around the card are the outer shell, and the card is opaque.

| Metric | Value | Notes |
| --- | --- | --- |
| Window corners | the system's own | `16px` on macOS 27. Conn neither sets nor draws the window's shape |
| Bar | `36px` | `4px`, the tabs' `28px`, `4px`. The card starts right under it |
| Card | `2px` from the window's left, right and bottom edge, `14px` corners | `16px - 2px`, so the curves are parallel, and the containers in a panel have `14px - 4px`. No line around it. With the bar hidden the `2px` are at the top too. Pages are cut to it by `CardClip`, without the `0.5px` card edge |
| Close button | centre `20px` from the left, `18px` from the top | `traffic_light_position` `(13, 11)`: right over Browser's Back |
| First tab | `82px` | Tabs and "+" have `10px` corners, `4px` between them, and "+" is `28px`. One panel alone is the window's title: no shape, cross or menu |
| Bare end of the bar | at least `28px` | It moves the window, as the title does; a double click zooms it |
| Smallest window | `360px` by `280px` | The first opens at about `1000px` by `720px` |

- **Material:** the main window's (`vibrancy.rs`), always in its active state, as such a window mostly stands on a second display. The main window's follows its window. In light the shell is opaque in both.
- **Muted names and icons in the bar** are `#bcbec0` in dark (`chrome::muted_on_window_bar`), as the usual muted grey is too weak on glass over a bright desktop. The main window keeps its own.
- **Shared with a thread's strip:** the tabs, how they are dragged and scroll, and the rows of the "+" menu (`header::render_tab_strip`, `header::render_add_menu`).
- **Check on a live window:** `scripts/panel-window-live.py` asks a running automation build what AppKit has for its windows.

### Frosted macOS Surfaces
- **Outer frame:** in dark, the macOS native vibrancy material tinted with `--shell-fill` (`sidebar 92% + fg` at `60%`). In light, opaque `sidebar 95% + fg` (`#eeeeee`), so the gaps between light cards show over any wallpaper; the shared `--shell-fill` token, which Conn for iPhone reads too, is unchanged. Muted text and icons in the headers are `8%` darker in light, for `4.5:1`. Reduce Transparency makes the dark fill opaque.
- **Inner cards (`shell-inner-panel`):** the thread list, the thread, the right panel and the two cards of Settings have one fill (`chrome::card_fill`), a `76%` tint of `--shell-card` (`= --sidebar`) over the outer frame. In light it is opaque (`#fbfbfb`). Reduce Transparency falls back to opaque `--shell-card`.
- What has to hide something and still read as the card (a docked bar, a file's gutter, a sticky header, the new tab page) paints `chrome::card_solid_fill`: the same colour made opaque over the lab's neutral grey (`#1a1e21` in Dark Ocean). Nested controls stay opaque (`--shell-control`).
- The file viewer, diffs, explorer and chat share that surface. Web panels get `chrome::card_solid_fill` as `--background`; the terminal and Settings re-root `--background` and `--terminal-background` to `--shell-card`. Chat fenced code blocks keep their own `--code-background`.

---

## 2. Color Derivation Rules (`conn-theme`)

Every shell surface and divider is computed in sRGB via `color-mix(in srgb, A p%, B)` from the active theme's roles (`--sidebar`, `--background`, `--foreground`, `--popover`, `--muted`, `--muted-foreground`, `--primary`).

The shared [shell token implementation](../../../crates/conn-theme/src/tokens.rs) defines both appearances. The table shows the dark formulas.

| Token | Dark formula | Usage |
| --- | --- | --- |
| `--shell-fill` | `mix(sidebar 92%, fg)` @ 60% alpha (macOS) | Frosted window frame & glass headers |
| `--shell-panel` / `--shell-card` | `sidebar` (76% alpha on macOS inner panel) | Thread sidebar, chat card, right panel, Settings card |
| `--shell-raised` | `mix(background 86%, fg)` | Raised controls |
| `--shell-overlay` | `mix(popover 96%, fg)` @ 94% alpha | `dropdown-glass` menus, popovers, tooltips, toasts |
| `--shell-highlight` | `fg` @ 8% alpha (light: 6%) | Hover/selected pills, settings groups, raised `Kbd` |
| `--shell-tile` | `mix(sidebar 80%, fg)` | Empty-state icon tiles |
| `--shell-tile-border` | `mix(sidebar 92%, fg)` | Empty-state icon tile border |
| `--shell-field` | `mix(sidebar 92%, fg)` | Soft search fields; the fill of docked bar controls (light: `surface`) |
| `--shell-control` | `mix(sidebar 91%, fg)` | `ToolbarGroup` fill, soft field hover |
| `--shell-divider` | `mix(sidebar 89%, fg)` | Dividers inside cards, panel splits, list rows |
| `--shell-divider-header` | `mix(sidebar 82%, fg)` | Header-height dividers, soft field & `ToolbarGroup` borders |
| `--shell-divider-raised` | `mix(sidebar 78%, fg)` | Row dividers inside raised settings groups |
| `--glass-divider` | `fg` @ 8% alpha | Edge & section dividers inside `dropdown-glass` |
| `--muted-foreground-raised` | `mix(muted-fg 80%, fg)` | Secondary text inside raised settings groups |
| `--switch-on` | `mix(primary 70%, fg)` | Checked switch track |
| `--sidebar-row-hover/selected/active` | `white` @ 4% / 6% / 8% (light: `black` @ 3% / 5% / 7%) | Sidebar & workspace rail row fills (lighting overlays, never opaque) |

**Primary verification themes:**
1. [Dark Ocean](../../../crates/conn-theme/themes/dark-ocean.json).
2. The built-in [light palette](../../../crates/conn-theme/src/palette_data.rs).

---

## 3. Typography & Icons

- **UI size (`text-ui`):** `13px` / `20px` line height across panel chrome, titles, descriptions, status lines, controls, tree items, settings rows, and notices. Never shrink secondary panel text to 11px/12px.
- **Tab labels & breadcrumbs:** `14px` (`text-sm`); tab & header icons `16px` (`size-4`).
- **Fonts:** System/Inter sans everywhere except code & terminal output (JetBrains Mono / monospace). Versions, timestamps, and metadata stay sans with `tabular-nums`.
- **Headings:** Normal sentence case, foreground color. **No uppercase section headers.**
- **Icons:**
  - **Everywhere (chrome, sidebar, headers, panels, settings, timeline, work log):** superheroicons 16/solid (`~/apps/superheroicons/consumers/conn/final/16/solid`). The library's `manifest.json` maps each Lucide name Conn used to its concept; `crates/conn-assets/src/superhero.rs` applies it. This replaces the earlier Lucide (chrome) + Phosphor (timeline) split.

---

## 4. Controls & Shared Components

- **`ToolbarGroup`:** Height `32px` (`h-8`), pill radius (`9999px` — controlled by one `--toolbar-radius` token), `3px` inner padding holding `24px` ghost icon/label buttons, `--shell-control` fill, `--shell-divider-header` border, `8px` gap between adjacent groups. Pressed toggles keep no fill and brighten their icon to `foreground` (never blue).
- **Docked bars (Browser, Files, Database, Diff, Devices, the Orbit toolbar under a page and under the API panel):** `chrome::bar`, the lab's `PanelBar`. `28px` containers with `10px` corners, `4px` from the edges and from each other; what reacts inside is `24px` with `8px` corners; `13px` text (the Orbit toolbar `12px`), `16px` icons (`14px`). A bar is `36px` plus a `1px` line on the side of the page, `chrome::BAR_HEIGHT_PX`. A surface opts in: every other bar keeps `ToolbarGroup`. Below `672px` the Orbit toolbar leaves out the versions; metrics without room go whole, the last one first, and Orbit always stays; below `400px` a route's name is cut at 12 characters.
- **Files' bars:** `chrome::bar_row`, a docked bar without its line (`36px`), over the tree and over an opened file, on one level. Tree rows are `28px` with the search's shape, `2px` apart, the first `8px` under it, `19px` further in per level. An opened file's actions (`file_bar.rs`) stand together in a container while the path keeps all its text, or `200px` if that is less; else they are the first lines of ⋯. They come back `12px` later, and nothing moves while ⋯ is open. In an Orbit document's title the project and the path share what the revision leaves, each with an ellipsis; the revision is always whole. A diagram's title stands at the end of its path and gives way first; its zoom floats `4px` from the bottom right.
- **Thread list:** `chrome::bar_row` over the list, which scrolls under it: the search, then Filter and New thread in one group. Filter's menu hangs `4px` under the group and moves to stay in the window. The containers and rows stand `4px` from the painted card, its `0.5px` edge included. Rows are `36px` with `10px` corners, as wide as the containers, `6px` apart and an agent `2px` under its thread. The first starts `16px` under the containers, and that space scrolls. A mark has its centre under the search icon's, a title starts under the search's text, an agent's mark under its thread's title, and what stands at a row's end is centred under New thread. A pinned title runs up to its pin; under the pointer it gives way to Settle, which stands before the pin. The controls at a row's end react in `24px` each, `2px` apart. The line under the pinned threads and the one under the drafts have `16px` on both sides and are as wide as what is in the rows. Threads that own an Orbit task and are neither pinned nor settled stand between the pinned and the active ones, under a `24px` `Tasks` heading with a line after it, and only while there are any; the line then stands under them. Their rows, pinned ones included, look like every other row: the task's state shows only in the standard indicator at the top-right corner of the row's icon, while the thread itself has nothing to show, and never as a label or pill at the row's end. Orbit decides which threads are there: a drag orders them among themselves, pins or settles them.
- **Composer and messages:** One column (`chat/mod.rs`), centred in the thread's card: the composer at most `736px` wide and always `4px` from the painted card's sides and bottom, its text `16px` inside each side, and the messages and their dividers at those same two edges. `text_column_px` is measured once per frame, before any row: rows are drawn at it and their heights measured at it. The scrollbar takes no width. The box has `chrome::BAR_CONTROL_RADIUS_PX` corners, the control fill and `chrome::bar_control_border`, and is `93px` with two lines of `14/22`; everything in its footer is `28px` with `8px` corners, `4px` apart. The queue, the goal and the requests share its corners. Timeline rows show and take the pointer only down to that stack (`timeline_layout::ShownRow`), as the dark card is translucent and no fill of its colour would hide a message; the wheel scrolls them from anywhere in the thread. The composer's shadow is painted inside the card's curve. The thread's least height (`ChatView::least_height_px`) is the composer and what is attached to it, whole, under the end gap and the last line of a message. In a short window the terminal under the thread gives way to it, down to its own `180px`; then a request's body, to `40px`, and the prompt's lines, to two, both of which scroll. The whole prompt minimap needs `48px` beside the composer; in a thread under `832px` it is compact, beside the messages' text and only as high as the space above the composer.
- **Requests:** An approval, a question, a secret and an MCP sign-in (`chat/request_stack.rs`, `mcp_sign_in.rs`) are as wide as the composer and share its left line, `16px` from the card's edge: the drawn header icon (`icons::drawn_inset_px`, not its box), the command or words, an answer's mark, and the words Cancel, Skip, Back and More. What stands at the right of header and body ends `16px` from that edge. The header is `34px` (`13/16`, medium, muted). The body has `13px` over and under a command, `12px` for the others. The buttons are `28px` with `8px` corners, `13/20` medium, `6px` from the body and the card's edges, `4px` apart; a filled one has `12px` at the sides, one of words no fill until hovered, `8px` around the words. They stand on one row; where a narrow thread has no room for both, the filled ones stand on a second line, `4px` under the words and still at the right end, and the request's least height counts it (`ChatView::request_lines`). An answer's fill has `8px` corners, `8px` around it.
- **Code in a thread:** `13px` on `21px` in a block, a drawn diff and an approval's command, `13/14` of the text's size in a sentence, `12px` on `18px` for what a tool printed. A block's code starts `14px` from its card's edge, under the drawn header icon.
- **Database:** The connection takes the width its bar has left, chevron at the end; refresh and disconnect share a group, then `chrome::bar_play_button`. The bar has its line only over a connection's workspace. Tables take 29%, `100px` to `208px`, in `28px` rows every `30px`. The query is a `chrome::bar_text_box` of 3 to 12 rows of `18px`, at most 45% of its pane. The results' row holds underlined tabs and, at its end, what was cut off and the duration. The rows are a cached view of their own: a key typed in the query lays out none of them. A connection form whose connection another panel changed or removed keeps what was typed, says so above its buttons and offers Save as new connection.
- **Layers:** A sheet that stays open over a panel, such as the Orbit toolbar's, has `chrome::SHEET_LAYER_PRIORITY`. It is the lowest overlay, so every menu, popover and card lies above it wherever it reaches, in the order they have among themselves. What stays open in a panel, such as the Browser's Vault logins, is next (`chrome::PANEL_POPOVER_LAYER_PRIORITY`), under every menu. A left press on the sheet beside an open menu only closes the menu: the menu names what closes it (`dismissed_by_press_on_sheet`) and the sheet ends with `overlay::sheet_guard`. Presses elsewhere go where they always went.
- **Diff:** The scope and, for a branch, its base and head share a container with a short divider; the number of files and of lines are plain text; the five actions share the container at the end, a setting that is on filled. Below `560px` the number of files goes, below `440px` the lines too, and the list shows at most 45% of the panel; in a wider panel it leaves the diff `200px`, so a head's checkbox stays whole. It keeps its chosen width for when there is room. The head is shortened before the base. The menus open by keyboard with the focus on their trigger. The list has `28px` rows every `30px`, the first `4px` under the bar's line. A file's head is `34px` with its line, its words `18px` under its top, level with that row, also while pinned. Its checkbox is `14px`, reacts in the `28px` around it and stands under the bar's last button. The scrollbar starts under the pinned head. Only rows near the viewport are built, in the diff and in the list. The totals are counted when the files load. Another view keeps the chosen file in sight. A read mark belongs to the scope and the base it was made on; the automatic base counts as the branch it is.
- **Terminal:** No bar and no toolbar line. Clear and Restart share one `chrome::bar_group` with the opaque `chrome::bar_fill`, `4px` from the painted card's top and right, its `0.5px` edge included, over the output; under the thread, from the line. The first row is centred on them, `18px` under the top, and starts at least `4px` under it when a cell is taller than `28px`. `16px` stay free at the left, `12px` at the right and at least `12px` under the last whole row. The machine is only in the accessible name ("Terminal on node-2"). A note under the output has a `chrome::bar_line` over it. Under the thread (`⌘J`) it is the same view with one such line above; the `6px` height handle over that line shows only by the pointer's shape.
- **Devices:** The list's bar is a search over it, so it has no line; a Mac's screen, a simulator and Manage have one. At `480px` and less Manage is an icon alone, and below `540px` a simulator's Tools lie over the screen.
- **Shell header action buttons:** `28px` buttons inside the `44px` header use `8px` corner radius (`TAB_RADIUS_PX`), matching panel tabs (`Hide`/`Show sidebar`, `Settings`, `Thread details`, `Toggle terminal`, `Toggle right panel`, `Maximize / Restore`, `+` Add tab, and Route switcher). Panel-body buttons keep `CONTROL_RADIUS_PX` (`6px`), and tab close `×` stays `4px`.
- **Narrow right panel header:** the open tab always fits whole. Where it does not fit beside the controls (the panel is `264px` in the smallest window with the thread list open), the route switcher shortens first; then it is only its icon, all controls are `24px` without gaps and the header's insets are `4px`.
- **Switches:** Pill track (`9999px`), checked color `--switch-on`, concentric thumb.
- **Key caps (`Kbd`):** Raised style using `--shell-highlight` fill and light text.
- **Notices:** `4px`-inset rounded container, `bg-warning/10` + `text-warning` for warnings, `bg-info/10` + `text-info-foreground` for info; icon and text vertically centered on one line.
- **Panel splits (Diff):** One continuous horizontal divider under the toolbar across both columns + one vertical divider meeting in a clean **T** (never double borders).
- **Settings route modal (`AppRouteModal`):** A window over the window: at most `1040px` by `720px`, `24px` from the window's edges, `18px` corners, opaque outer shell (`chrome::outer_shell_solid_fill`), a `1px` line around its outside, over a scrim of 50% near black in light and dark. Under a `44px` header stand two cards, `4px` from the frame and from each other, `14px` corners, no line, both `chrome::card_solid_fill`: the pages (`34%`, at most `208px`) and the page. The pages are a side list as Database's tables, `28px` rows every `30px`, under a `chrome::bar_field` that stays while they scroll; a search chooses none of them, and a press on one ends the search. A page is a column of at most `720px` with `controls::settings_section` groups: `12px` corners, the control fill, a `1px` line around and between the rows, trailing switches/pickers aligned with the row title line.

---

## 5. Layout Skeleton (Default Desktop Window)

```text
┌────────────────────────────────────────────────────────────────────────────┐
│ ● ● ●  [Workspace] [Sidebar Header] │ [Thread Title / Branch]  [Panel Btns]│  <- 44px transparent glass header
├─[Rail]─┬──[Thread Sidebar]──────────┼──[Chat Card]────────┬──[Right Panel]─┤
│  [W1]  │  + New thread              │                     │ [Files|Diff|   │
│  [W2]  │  Projects / Threads        │  Messages timeline  │  Term|Browser] │
│  [W3]  │   • project-a              │  (superheroicons,   ├────────────────┤
│        │     - Active thread        │   Markdown, tools,  │ ToolbarGroup   │
│        │     - Completed thread     │   status rows)      ├────────┬───────┤
│        │   • project-b              │                     │ Tree / │ View /│
│        │                            │ ┌─────────────────┐ │ List   │ Code /│
│   [+]  │                            │ │ Composer +      │ │        │ Term /│
│  [⚙]   │                            │ │ Model/BranchBar │ │        │ CEF   │
└────────┴────────────────────────────┴─┴─────────────────┴─┴────────┴───────┘
  ^ 4px outer shell inset around cards, 14px concentric card corners, no line around them
```
