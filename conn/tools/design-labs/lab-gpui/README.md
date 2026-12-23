# Conn desktop design lab

From `conn/` (`cd conn` at the monorepo root), run `npm ci` in `tools/design-labs`, then `npm run lab:gpui` and open http://127.0.0.1:5800/.
`npm run lab:ios` serves the iPhone lab on port 5801. Both use local fixtures and share helpers in `lab-shared/`.
The mock in `src/mock` renders the GPUI shell with local thread and task fixtures.
Its dark palette and 16px icons come from the native client. Composer messages
stay in the page and never start an agent run.

The default is the conversation with the right panel closed. Use `?panel=tasks`,
`?panel=files`, `?panel=pull-requests`, `?panel=devices`, `?panel=database`, `?panel=mcp`, or `?panel=api` to open a panel. Use `?theme=light` for the light appearance. Select a
thread to update the link, or pass its fixture ID in `?thread=`.

## Panel references

- [Files walkthrough](http://127.0.0.1:5800/?thread=files-walkthrough&panel=files&file=app/Http/Controllers/OrderController.php&start=16&end=20). Command-click a PHP symbol or Laravel view, or focus it and press Enter. Select text in the editor, then choose Add selection. Right-click a tree row for its menu. The source link in chat reveals the Blade template.
- [Pull requests](http://127.0.0.1:5800/?panel=pull-requests) and [PR #1931 changed files](http://127.0.0.1:5800/?panel=pull-requests&item=nckrtl%2Fconn%231931&section=code).
- [Thread details](http://127.0.0.1:5800/?thread=stalled-threads&details=1) and [task #476 subtasks](http://127.0.0.1:5800/?thread=stalled-threads&panel=tasks&item=476&section=subtasks).

- [Tasks overview](http://127.0.0.1:5800/?panel=tasks). Open a statistic for its history or use board settings to change the period.
- [Devices](http://127.0.0.1:5800/?panel=devices). Orbit per-node Devices onboarding & workspace (`devicesFixture.ts`). Use `?devices-state=` to jump to a state: `list` (default: Mac nodes `mini`, `studio`, `nick` grouped per node with per-node `⋯` menu + Virtual Machines), `no-devices` (first run: Mac nodes with Enable devices switch), `enabling` (turning on `mini` with tool install/start progress), `needs-xcode` (`studio` missing Xcode + Android still working), `node-offline` (enabled node collapsed with last-seen time), `manage` (Orbit Mac nodes settings, readiness, tool versions, per-node agent toggle), plus workspace states `stream`, `stream-tools`, `vm-stream`, `loading`, `stream-error`. Legacy pre-Orbit states remain available for comparison under `legacy-list`, `legacy-list-warnings`, `legacy-empty`, `legacy-setup`, `legacy-error`, and `legacy-hosts`. Every state composes the shared layout primitives (toolbar, banner, section, card, row, status label, button group, segmented control) whose spacing, sizing and contrast rules head `DevicesPanel.css`.
- [Database](http://127.0.0.1:5800/?panel=database). Browse tables and run read-only SQL against the local fixture.
- [MCP inspector](http://127.0.0.1:5800/?panel=mcp). Call a fixture tool, read a resource, or get a prompt and inspect the protocol log.
- [API client](http://127.0.0.1:5800/?panel=api). Send a saved fixture request and inspect its response headers and Laravel Toolbar data.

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
