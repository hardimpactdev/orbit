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

**Source.** All of these pages are approved and live. The source of the real ones is `hardimpactdev/orbit-panel`; they
can differ in details where the Hub does not have a number. Take from there what a page shows and does, and from this
lab how it looks.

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
the keys of those columns, and a row for which it says nothing has no such line and is as high as any other. It runs on under all columns;
`across={false}` where another cell has two lines itself.
Below 560px of page width a filter in the bar shows its icon alone.
`Filter` takes `find="Find a command"` for a long list and `counts={{ failed: 3 }}` for how many each
option has. Several tables that sort as one take `order` and `onOrder`. A page without search, filters or actions has
its name in the bar from 720px; one with filters but no search can put it there with `title`.
`selected` marks a row, `align: "end"` is for figures. Every table has one style and touches both sides of its page or column: a row has
9px (`--mcx-space`) over and under its words, 31px in all (`--mcx-row`), and small headings in capitals with the same space, 29px (`--mcx-head`), and a line under them, on the page's ground.
What is some rows high is counted in these two. What stands in a cell leaves the words on their line: a control higher than its 20px takes the rest as a negative margin. Values have the text's colour. On a page its words start under the
search's drawn icon, its headings follow the bar without a line between them (`<Page line={false}>`) and stick there.
A list is one table: what its lines have in common, a node or a day, is a column and not a group. When something happened
is `<Moment>` (`processes/workload.tsx`): "12m ago" within the hour, then "Today 09:14", "Yesterday 20:32", "Sat 10:02",
"15 Dec 04:00", with the second in its tooltip; what comes next is `coming` in `recording/words.ts`.
In a group under a list's bar they start on the same line, on an item's page on that of the title and the
tabs. A main action is a `PanelBarPlay` or a `PanelBarButton primary` in `actions`.

**Detail page.** Every item's page has one order: breadcrumb, title with its actions, the facts one needs at first
sight in a line, notices, tabs; then in the first tab, *Overview*, the rows of the recording that are about it, its
`Properties`, and the rest. A page without tabs has the same order. What stands in the line, a state or an
address, is not said again there. A log has a tab of its own. A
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

**Groups.** For what a page or a tab has several of. A `Table` or a `PropertyList` stands in a `Card`
as it is: a group with a title and no shape of its own.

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

What it shows, its measures and its states are specified in
[the lab's README](../../../README.md#dashboard). It says how it is going, what is changing and whether everything is
safe, never what there is: do not add a list or a bare count to it. In the lab:

- **Data:** `history.ts` makes 60 days, hour by hour, from the other pages' records: Tasks' totals, the instances'
  deployments and visitors, the day's operations, the machines' disks. `safety.ts` has the vulnerabilities and updates,
  with a project's findings, a machine's tools and its restart from their pages. `outlook.ts` says when something runs
  out, `tracks.ts` what each row says. A new row is an entry there. Advisories and their packages are invented: ids
  begin with `EXA-`, packages with `@example/` or `example-`.
- **One row, one count:** its title, its number, its columns and the figure at their peak are of the same thing. A
  second number, as large, is a part of it or what is left of it. Times beside names stand under a line that adds them
  up in words. Words under a number say what it means, in sentence case.
- **States:** `state.mission-control.dashboardState` and `dashboardPeriod`; their values are in the specification.

## Rows on a resource's page

A page of a resource opens with those of the Dashboard's rows that are about it, one to three, and its list stands under
them. A page for which nothing is measured has none. How they look and work is
[specified](../../../README.md#what-they-share); this is how to make them.

| | the list opens with | a thing's own page opens with |
| --- | --- | --- |
| Nodes | CPU, memory, disk | the same, and its vulnerabilities |
| Projects | production deployments, project vulnerabilities | the same, then tasks finished or visitors: three at most |
| Instances | visitors, production deployments | the same in production, in development CPU and memory |
| Operations | a job that runs far too long, in a sentence, only while there is one; operations, with the kinds that failed; how long they took | – |
| Activity | what stands out, in a sentence; failed commands, commands, how long they took; by command or by caller | – |
| AI router | tokens, the week ahead; a limit says how much is used, never what is left | the same of its models and accounts |
| Processes | restarts, busiest process, most memory | CPU, memory |
| Pull requests | how many are open and what holds them; merged; time to merge. It is not in the registry: `MissionControlPanel.tsx` mounts `pull-requests/PullRequests.tsx`, whose list is that of `PullRequestsPanel.tsx` | – |
| Runners | jobs, with the failed ones; longest wait | in use, jobs: a column for each of thirty days |
| Schedules | runs, with the failed ones; longest run | – |
| Databases | fullest server, slow queries | of a server: its connections by database, slow queries |
| Routes | requests, failed answers | – |
| Firewall | blocked attempts, rules not in place | – |

- **Rows of one page:** what only one page tells is in a file of its own beside the Dashboard's rows, `recording/routes.ts`.
  `countedRow` makes one that counts: what went wrong is named first, in red. The README's table says which read
  of the Hub has a page's numbers.
- **Rows that narrow the list** (Activity, Operations): `choose` and `is` in `recording/activity.ts` and
  `recording/operations.ts` are one choice and whether it is made. What such a list has, its count, the line under its
  bar, its pages and its end, is in `recording/Narrowed.tsx`, and so is the sentence over the rows (`Findings`). A name has it as its `run` and `pressed`, a row's number as its `press`, and a moment as the recording's `chosen`
  and `onChoose`; it then stays, and its names are what was behind it. The list has to hold as many as the number says, so
  both are counted from the same records and the list ends with the period. Its bar says to what it is narrowed, and
  below 900px a line under it.
- **A range** (`form: "range"`) is for how long something takes: a column up to the slowest 5% with a light line at
  what is usual. With a `scale` every tenfold is as long: only where the slowest take a thousand times as long as usual. An average would say nothing: most take milliseconds, a few seconds.
  `durationRow` in `recording/duration.ts` makes the whole row from the records that `summaryOf` has counted
  (`recording/summary.ts`), so that it reads alike wherever it stands. On Operations its tooltip has the average, for who
  looks for one.
- **Operations** count each operation of sixty days once (`operations/past.ts`): the charts of all pages and the list are
  made of the same ones. `state.mission-control.operationsState=takes longer` is a day on which checks take twice as long
  and one does not end.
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
- **Words that do not fit:** a note is there as a whole or not at all (`fits`), and the name has its room first. So is
  every note with a number: cut short it says nothing. `more` is the part of it that goes first, "of 100" after "93", and
  with `firm` the name gives way instead. Only an instance's name beside another may be cut.
- **One measure in a list:** where something went wrong all lines say how many did, the last one too ("none failed");
  else all say how many there were.
- **Standing still:** while it loads a row keeps the room of its names and words, so nothing moves when they come.
- **States:** the Dashboard's `dashboardState` is that of the whole fleet, and holds on these pages and their lists too
  (`nodesIn`, `recordsIn`, `operationsIn`). `useRowState` gives a row that did not load its words while the list
  stays; a list that did not load leaves its rows. `state.mission-control.eachInstance` is `measured` or `not measured`.

## Runners

[Specified](../../../README.md#runners) beside Tasks. In the lab:

- **Data:** `fixture.ts` has the runners, the workflows and what started them over two months, the last hour and a half
  told one by one. `schedule.ts` gives each job to the first runner that has its labels, is online and is free, so who
  waited and who was busy is never written down but follows. It goes on for five hours after the page has loaded: jobs
  end and new ones begin while one looks.
- **Numbers:** `recording/runners.ts` counts them by the hour, once for the rows, the list and a runner's own page.
  `reading.ts` answers what is so at a moment: what waits and why, what keeps failing. `Known` has until when GitHub was
  read.
- **States:** the fleet's `dashboardState` holds here too; `state.mission-control.runnersState` has what only this page
  can be in.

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
- **Tables:** headings 29px, rows 31px, or 48px with a second line, from edge to edge of the page or column, with a 1px line under the
  headings and between the rows, none under the last. Hover, focus and selection tint the whole row. A side list with a
  chosen row (a file tree, documents) keeps the lab's rounded rows without lines.
- **Groups:** no container: the page's ground, a title, 12px between them, and a 1px line between two columns.
- **Buttons:** never fully rounded. Only switches are.
- **Colour:** a normal state is plain words; only a problem has a colour.
- **Narrow:** the page is as narrow as 360px. Drop columns, stack groups, never scroll sideways.
  `@container mc-page (min-width: …)` asks for the page's width.

## Before you hand over

In `conn/tools/design-labs`: `npx tsc -p lab-gpui`, and `npm run check:mission-control` (with
`CHROME_PATH`) still passes. Look at your page wide and at 360px, dark and light, and open a direct
link to a detail.
