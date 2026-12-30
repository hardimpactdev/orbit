# Mission Control's pages

The pages beside Tasks and Pull requests. Read this before you build one.

## Your folder

```
mission-control/<view>/
  index.tsx    default export: the page
  <view>.css   your rules, every class named `.mcx-<view>-…`
  fixture.ts   your invented records
```

`<view>` is the sidebar's id: `dashboard`, `nodes`, `routes`, `firewall`, `runners`, `projects`,
`instances`, `processes`, `schedules`, `databases`, `operations`, `activity`, `ai-router`. The
registry finds the folder and loads it on demand. More files in your folder are fine.

**Source.** The real pages are in the Orbit panel, which is not in this repository. Take from it what
a page shows and does; take how it looks from this lab.

**Do not touch** anything outside your folder: not `shared/`, `registry.tsx`, `types.ts`, this file,
`MissionControl*`, `tasks*`, `PanelBar*`, `main.tsx`, `Panel.tsx` or `desktop.css`. Those carry every
page, so they change on their own. A part only your page needs lives in your folder. Sidebar counts are
in the shell too.

## Props and routes

```tsx
import { Page, type PageProps } from "../shared";

export default function RoutesPage({ item, section, sub, open }: PageProps) { … }
```

`?panel=mission-control&view=<view>&item=…&section=…&sub=…`

| | |
| --- | --- |
| `item` | what is open: `open({ item: route.id })` |
| `section` | its tab or subpage: `open({ item, section: "tools" })` |
| `sub` | one level more, a node's tool or an instance's deployment: `open({ item, section, sub: id })` |
| another page | `open({ view: "instances", item: id })` |

`open` replaces the whole place: what you leave out is empty. `open({})` is your list. Back, reload
and direct links work by themselves. Your component stays mounted between list and detail, so a
`useState` search survives a visit to a detail.

## Parts

Import everything from `../shared`. It also re-exports the lab's parts: `PanelBar…`, `PanelBarTabs`,
`PropertyList`, `Property`, `PropertyLink`, `StateIcon`, `Menu`, `EmptyState`, `Nothing`,
`DetailNotice`, `Checkbox`, `Pill`, `TextBox`, `TextLine`, `Button`, `IconButton`,
`InlineIconButton`, `Icon`, `Rows`, `Row`, `PanelBarDivider`, `PanelBarFilter`, `usePrompt`, `useLabChoice`, `useLabRoute`.

**List page.**

```tsx
<Page label="Routes" search={search} onSearch={setSearch}
  filters={<><Filter label="Kind" value={kind} options={KINDS} onChange={setKind} />
             <Filter label="Status" icon="circle-dot" value={status} options={STATES} onChange={setStatus} /></>}
  actions={<PanelBarButton icon="add" label="Add route" />}>
  <Table label="Routes" rows={rows} rowId={(r) => r.id} onOpen={(r) => open({ item: r.id })}
    sortedBy={{ key: "domain" }} empty="No route matches." columns={[
      { key: "domain", label: "Domain", cell: (r) => r.domain, sort: (r) => r.domain },
      { key: "state", label: "Status", cell: (r) => <Status state={stateOf(r.status)}>{r.status}</Status> },
      { key: "upstream", label: "Upstream", cell: (r) => r.upstream, from: 560, mono: true, muted: true },
    ]} />
</Page>
```

`from` is the table's width below which a column is left out: keep two or three without it. Give a
column of long text `flex: true`, or it pushes the others out of a narrow panel.
`detail={(r, out) => …}` adds a quiet second line while a column is left out, so nothing is lost when narrow; `out` has
the keys of those columns, and a row for which it is `null` has no such line. It runs on under all columns;
`across={false}` where another cell has two lines itself.
Below 560px of page width a filter in the bar shows its icon alone.
`Filter` takes `find="Find a command"` for a long list and `counts={{ failed: 3 }}` for how many each
option has. Several tables that sort as one take `order` and `onOrder`. A page without search, filters or actions has
its name in the bar from 720px; one with filters but no search can put it there with `title`.
`selected` marks a row, `align: "end"` is for figures. Every table has one style, on a page and in a card: a row has
12px (`--mcx-space`) over and under its words, and headings are in capitals. On a page its words start under the
search's drawn icon, its headings follow the bar without a line between them (`<Page line={false}>`) and stick there.
In a card under a list's bar they start on the same line, in a card of an item's page on that of the title and the
tabs. A main action is a `PanelBarPlay` or a `PanelBarButton primary` in `actions`.

**Detail page.** Every item's page has one order: breadcrumb, title with its actions, the facts one needs at first
sight in a line, notices, tabs; then in the first tab, *Overview*, the rows of the recording that are about it, its
`Properties` in a card, and the rest. A page without tabs has the same order. What stands in the line, a state or an
address, is not said again in the card. A log has a tab of its own. A
process is mostly opened for it, so there it comes first, fills the page (`fill`) and stands at its newest line.

```tsx
<Detail list="Nodes" current={node.name} onBack={() => open({})} title={node.name}
  facts={<><Status>Online</Status><span>{node.wireguard}</span></>}
  actions={<PanelBarGroup><PanelBarButton icon="refresh" label="Refresh" /></PanelBarGroup>}
  notices={node.error && <DetailNotice tone="error" lead="Setup failed">{node.error}</DetailNotice>}
  tabs={[{ id: "overview", label: "Overview" }, { id: "log", label: "Log" }]}
  section={section} onSection={(next) => open({ item, section: next })}>
  <Recording … />
  <Cards columns>
    <Properties><Property icon="server" label="Platform">{node.platform}</Property></Properties>
    …
  </Cards>
</Detail>
```

A subpage adds a level to the breadcrumb: `via={{ label: node.name, onOpen: () => open({ item }) }}`.
An item that is not there: `<Missing list="Nodes" current={item} onBack={() => open({})}>This node is
gone.</Missing>`.

**Groups.** For what a page or a tab has several of. A `Table` or a `PropertyList` stands in a card
as it is.

```tsx
<Cards columns>
  <Card title="Targets" count={2} actions={<InlineIconButton icon="add" label="Add target" />}>
    <Table … />
  </Card>
  <Card title="Log" wide><LogPane label="Route log" lines={lines} /></Card>
</Cards>
```

**Statistics.** `StatisticText` in `../Statistic.tsx` is a number under its name and `Change` how it differs from the
period before, both shared with the Tasks page's insights; a `statistic-cell` takes their hover and focus. The
Dashboard's rows begin with them.

**States.** `<Status state={stateOf(route.label)}>{route.label}</Status>`: a state in words (see
[State colours](#state-colours)). `<Loading />`, `<Failed title="Routes not loaded" message="…" retry={load} />`,
`<EmptyState icon="route" title="No routes">…</EmptyState>` for a page with nothing, `Nothing` for an
empty part of one. Offer them in the lab's inspector:
`useLabChoice("Mission Control", "routesState", "Routes", ["ready", "loading", "error", "empty"])`.

**Meter and copy.** `<Meter label="CPU" ratio={0.42} />` (amber from `warn` 0.6, red from `bad` 0.85;
`reading` replaces "42%"). `<Copy value={id} label="Copy request" />` behind an id, address or command.
`const prompt = usePrompt()` says an action's result once: `prompt.tell("Started converge.")`, and
`{prompt.view}` in a detail's `notices`.

**Log.** `<LogPane label="Deployment log" lines={lines} actions={…} />`: filter, wrap, copy, and it
follows its end. Lines with "error" or "failed" are red, "warn" amber. `note` is a quiet line under it,
`loading` and `error="Access was revoked."` stand in place of the lines.

**Confirm.**

```tsx
const confirm = useConfirm();
confirm.ask({ title: "Delete route", body: "The domain stops answering.", confirm: "Delete route",
  destructive: true, run: remove });
// and in the page: {confirm.view}
```

**Dialog with a form.** It is open while you render it.

```tsx
{creating && (
  <Dialog title="New folder" confirm="Create folder" disabled={!name.trim()} busy={saving} error={error}
    onSubmit={create} onClose={() => setCreating(false)}>
    <Field label="Name"><TextLine aria-label="Name" value={name} onChange={…} /></Field>
  </Dialog>
)}
```

`wide` for a long text, `destructive` for removing, `actions={<>…</>}` for your own buttons in place
of Cancel and the confirm. `onClose` only asks: to check first, keep the
dialog and `confirm.ask` over it. Enter in a field sends; Escape closes a menu first.

**Form.** `<Field label="Domain" hint="…" error={error}><TextLine aria-label="Domain" … /></Field>`,
`TextBox` for several lines, `<Select label="Node" value={node} options={…} onChange={…} />`,
`<Switch label="Publish" checked={on} onChange={setOn} />`, `Checkbox`.

**Sample data.** `NODES`, `PROJECTS`, `INSTANCES`, `nodeById`, `projectById`, `instanceById`,
`instanceName`: one fleet for all pages (4 nodes, 9 projects, 20 instances). Point your records at
these ids. Everything is invented: `example.com` or `example.test` domains, no real names, hosts or
addresses.

## The Dashboard

It says how it is going, what is changing and whether everything is safe, never what there is: records have pages. Do
not add a list or a bare count to it.

- **Verdict:** the only larger line of Mission Control, 22/28. "All is well.", or the two worst problems and how many
  more, each a link, with a red or amber icon in a column of its own, so that every line starts under the first letter.
  A machine that is gone comes first, then what is vulnerable and needs a
  person, then a site that could not go live. Under it always something about safety ("No known vulnerability needs
  you."), then what will need a person: a limit or a disk that runs out. "11 more are broken" leads to
  `section=critical`, what needs a look to `section=warnings`.
- **One recording:** every row under it is on one time, and reads from left to right as *what* it came to, *when* that
  was and *which* projects, kinds, models or machines were behind it. The period in the bar is that of the whole page
  and moves no row. The axis stays while the rows scroll.
- **Order:** by what the person who uses it values. Tasks finished, operations; how busy the machines are (CPU, memory,
  disk), then how healthy everything is (vulnerabilities, updates); visitors and deployments, which are the same
  projects; tokens and the AI limits, last, because time turns round there.
- **A moment:** pointing at a chart draws one line through all of them, and every number on the page becomes that
  moment's. On the axis the arrow keys do the same, up and down go through the machines, Escape gives the period back.
  A finger leaves the moment to be read, and does not open the page.
- **A name:** pointing at one draws its part in every row that has it: a project's tasks, visitors and deployments, a
  machine's CPU, memory and disk. A machine's line can be pointed at too.
- **The week ahead:** the last row looks the other way. A line is as long as an AI limit lasts at the rate of now, and
  amber from there until it starts again.
- **Forms:** columns for what happened, each a step of the Tasks page's line with its soft fill, the running one
  lighter; a level, steps without a gap, for how many there are; a line per machine, on a full scale from 0 to 100%,
  for how full. A line and a level break where nothing was measured. Nothing has a legend: the names are beside the
  lines.
- **One row, one count:** its title, its number, its columns and the figure at their peak are of the same thing. A
  second number, as large, is a part of it or what is left of it: failed, needs you, behind. Red ones are also the foot
  of the chart. Times beside names stand under a line that adds them up in words.
- **Vulnerabilities:** each known one counts once, however many packages, projects and machines have it. Its state
  follows from facts (`standingOf` in `safety.ts`):

  | | when |
  | --- | --- |
  | needs you | critical or high, runs in production where the internet reaches it, and Orbit is not about to remove it: its task stopped for a decision or a restart, did not begin within a day, or takes more than 2 days (critical) or 7 (high); or there is no fix and it is used in attacks |
  | being fixed | a task or a maintenance run is on it |
  | no fix yet | Orbit takes the fix once there is one |
  | accepted | by a person, until a date |
  | can wait | the rest: less serious, or not reachable. The weekly round takes it |

  Only the first is red. Three have a name, the others are one line that says there is nothing to do, or how many of
  them need you.
- **Updates:** the number and the columns are what Orbit brought by itself, the second number what is behind. A restart
  is the one thing there that waits for a person, so it is amber.
- **Colour:** grey. Red is what failed or needs a person, amber what runs out or waits, blue with its turning icon what
  is being worked on. The machines that lead a row have a hue, violet `#9585dc` / `#6f5fcb` or teal `#2ea39a` /
  `#008f84`, the same in all rows; there are only two, and a third leader has the text's colour. From 7 machines the
  others stand back.
- **Words** under a number say what it means, in sentence case. A change under 5% has no colour.
- **Heights:** a row is 88px, 93px with four names, whose lines are 20px. In a window of 1500 by 900 everything down to
  Updates is in view. A higher window's room is shared by all rows.
- **Narrow:** below 760px of page width the names keep only their number, or their state, below 620px a chart stands
  under its number and names.
- **Data:** `history.ts` makes 60 days, hour by hour, from the other pages' records: Tasks' totals, the instances'
  deployments and visitors, the day's operations, the machines' disks. `safety.ts` has the vulnerabilities and updates,
  with a project's findings, a machine's tools and its restart from their pages. `outlook.ts` says when something runs
  out, `tracks.ts` what each row says. A new row is an entry there. Advisories and their packages are invented: ids
  begin with `EXA-`, packages with `@example/` or `example-`.
- **States:** `state.mission-control.dashboardState` is `ready`, `one warning`, `all clear`, `all safe`, `gap`, `new`,
  `15 machines`, `real amounts` (15 machines, 30 projects, 143 vulnerabilities), `lookup failed`, `one part failed`,
  `loading` or `error`; `dashboardPeriod` is `24h`, `7d` or `30d`.

## Rows on a resource's page

A page of a resource opens with those of the Dashboard's rows that are about it, one to three, and its list stands under
them. A page for which nothing is measured has none.

| | the list opens with | a thing's own page opens with |
| --- | --- | --- |
| Nodes | CPU, memory, disk | the same, and its vulnerabilities |
| Projects | production deployments, project vulnerabilities | the same, then tasks finished or visitors: three at most |
| Instances | visitors, production deployments | the same in production, in development CPU and memory |
| Operations | operations, with the failed ones | – |
| AI router | tokens, the week ahead | the same of its models and accounts |
| Processes | – | CPU, memory |

- **The same rows:** `useFleet()` has the state, the period and the rows of the whole fleet, `rowsOn(fleet, own, ids)`
  picks a page's, `Recording` draws them. A number is made once, so it is the same on both pages. The period
  (`PeriodFilter`) is one choice for all pages. Projects count only what is vulnerable in projects, so the last line
  there says how many more are on machines.
- **What is a row and what is a column:** a trend is a row. What only is so now, for each thing by itself, is a column:
  what is behind on a node, what is vulnerable, when a project last went live. The list never says a row's words again,
  and its "now" is where the row's line ends.
- **Two bars:** `<Page rows period>` gives the page's name and the period a bar on top, and puts the search, the filters
  and the actions right over the list they are for. That bar stays on top while the list scrolls. The search does not
  change the rows, and nothing moves while one types: a row's height is the window's, 93 to 144px, never what the list
  leaves. In a window of 1500 by 900 at least six lines of the list are in view.
- **Together:** `useLinks(keyOf)` says what a line of the list is in the rows. A name or a line that is pointed at marks
  its lines in the list, and a line in the list its names and its part of the charts. A name can stand for more
  (`of`): a model for its provider, an advisory for its projects. A name, a line and a row's number lead to the thing
  itself, and nothing leads to the page one is on. Where a name is no thing of its own it does something here (`run`):
  a kind of operation narrows the list, and stays drawn as long as it does.
- **A thing's own page:** the names are what its number is made of, and come to it (`parts.ts`): a node's or an
  instance's load, what a deployment waited for. They are drawn while they are pointed at, and mark their line in the
  page's own list. One line alone has no colour, and rows without names give the charts their room.
- **Per instance:** only some machines measure what each instance takes. `useEachMeasured()` is that choice. Without it
  a machine says what it knows of itself, programs, system and waiting for the disk, and that it is not measured per
  instance; an instance and a process say it in one line in place of their rows. What fills a disk is known by volume
  only.
- **Words that do not fit:** a note is there as a whole or not at all (`fits`), and the name has its room first.
- **States:** the Dashboard's `dashboardState` is that of the whole fleet, and holds on these pages and their lists too
  (`nodesIn`, `recordsIn`, `operationsIn`). `useRowState` gives a row that did not load its words while the list
  stays; a list that did not load leaves its rows. `state.mission-control.eachInstance` is `measured` or `not measured`.

## State colours

One rule for all of Mission Control. A page knows what a thing's state is; `shared/health.ts` says how
it looks.

| | when | |
| --- | --- | --- |
| grey, no icon | as it should be, or off on purpose | Active, Succeeded, Queued, Disabled, Asleep |
| blue icon | being worked on | Creating, Updating, Pending, Removing, Busy, In progress; a running operation |
| amber | differs or needs a look, and still works | Drift, Missing, No report, Not observed, Unverified, "Active, wanted stopped", update due |
| red | broken, or down while it should run | Failed, Offline, Interrupted, "Stopped" or "Inactive, wanted running" |

- `stateOf(word)` for a source's word that means the same everywhere. Where it depends on what should
  be ("Stopped", "Inactive", "Running"), the page decides: `healthState("broken")`.
- Never colour a normal word. Say what is wrong instead ("Active, wanted stopped"), or keep the word
  grey and put the reason beside the name ("replay-deliveries · failed").
- A process's words come from `processState` in `processes/fixture.ts`, on every page that lists them.
- The sidebar's dot (`MissionControlNav.tsx`) is the worst state on the section's page: red before amber. While the
  Dashboard shows a state in which all is well there are none.
- A load that failed says "The Hub did not answer in time."

## Style

The lab's, not the real panel's.

- **Bar:** `PanelBar line`, 37px, containers 28px with 10px corners, 4px from the edges and from
  each other. `Page` makes it.
- **Text:** words start and end 12px from the page's edges; 13/20 in lists, muted 12px for column
  headers and hints. A detail page's text is the task page's.
- **Surface:** the panel's (`--side`). Do not give a page a background.
- **Tables:** rows 35px, from edge to edge of the page or card, with a 1px line under the headings and
  between the rows, none under the last. Hover, focus and selection tint the whole row. A side list with a
  chosen row (a file tree, documents) keeps the lab's rounded rows without lines.
- **Cards:** 16px corners, 4px from the edges, 12px between groups. Each is as high as what is in it.
- **Buttons:** never fully rounded. Only switches are.
- **Colour:** a normal state is grey words; only a problem has a colour.
- **Narrow:** the page is as narrow as 360px. Drop columns, stack cards, never scroll sideways.
  `@container mc-page (min-width: …)` asks for the page's width.

## Before you hand over

In `conn/tools/design-labs`: `npx tsc -p lab-gpui`, and `npm run check:mission-control` (with
`CHROME_PATH`) still passes. Look at your page wide and at 360px, dark and light, and open a direct
link to a detail.
