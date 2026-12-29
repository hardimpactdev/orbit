// The invented documents of the lab's projects. Orbit has every kind there is; the others have a few, Kite none.
export interface DocumentVersion {
  readonly id: string;
  readonly number: number;
  readonly mediaType: string;
  readonly bytes: number;
  readonly sha256: string;
  readonly createdAt: string;
  /** The node it was written on. */
  readonly node?: string;
  /** What it says. An attachment has none here. */
  readonly text?: string;
}
export interface DocumentEntry {
  readonly id: string;
  readonly parent: string | null;
  readonly kind: "folder" | "file";
  readonly name: string;
  readonly revision: number;
  /** By itself. What is in an archived folder is archived with it. */
  readonly archived: boolean;
  readonly createdAt: string;
  readonly updatedAt: string;
  /** The newest first; none for a folder. */
  readonly versions: readonly DocumentVersion[];
}

const format = new Intl.DateTimeFormat("en-US", {
  month: "short",
  day: "numeric",
  year: "numeric",
  hour: "2-digit",
  minute: "2-digit",
  hourCycle: "h23",
});
export const timeOf = (at: string | Date) => format.format(new Date(at));

/** Not the real sum, only as long, and the same for the same words. */
export function sumOf(words: string) {
  let sum = "";
  for (let part = 0; part < 8; part++) {
    let hash = 0x811c9dc5 ^ (part * 0x9e3779b1);
    for (let index = 0; index < words.length; index++) hash = Math.imul(hash ^ words.charCodeAt(index), 0x01000193);
    sum += (hash >>> 0).toString(16).padStart(8, "0");
  }
  return sum;
}
export const bytesOf = (text: string) => new TextEncoder().encode(text).length;

const TYPES: Readonly<Record<string, string>> = {
  md: "text/markdown",
  txt: "text/plain",
  log: "text/plain",
  json: "application/json",
  yml: "application/yaml",
  yaml: "application/yaml",
  csv: "text/csv",
  pdf: "application/pdf",
  png: "image/png",
};
export const mediaTypeOf = (name: string) => TYPES[name.split(".").at(-1)!.toLowerCase()] ?? "application/octet-stream";

type Written = readonly [at: string, node: string | undefined, text: string];

const folder = (id: string, parent: string | null, name: string, at: string, archived = false): DocumentEntry => ({
  id,
  parent,
  kind: "folder",
  name,
  revision: 1,
  archived,
  createdAt: timeOf(at),
  updatedAt: timeOf(at),
  versions: [],
});
/** A file with what each of its versions says, the oldest first. */
function file(id: string, parent: string | null, name: string, written: readonly Written[], archived = false): DocumentEntry {
  const versions = written.map(([at, node, text], index) => ({
    id: `${id}-v${index + 1}`,
    number: index + 1,
    mediaType: mediaTypeOf(name),
    bytes: bytesOf(text),
    sha256: sumOf(text),
    createdAt: timeOf(at),
    ...(node && { node }),
    text,
  }));
  return {
    id,
    parent,
    kind: "file",
    name,
    revision: versions.length + (archived ? 1 : 0),
    archived,
    createdAt: versions[0]!.createdAt,
    updatedAt: versions.at(-1)!.createdAt,
    versions: versions.reverse(),
  };
}
/** A file whose text cannot be edited here: an attachment, or one that is too long. */
const attachment = (id: string, parent: string | null, name: string, at: string, node: string, bytes: number): DocumentEntry => ({
  id,
  parent,
  kind: "file",
  name,
  revision: 1,
  archived: false,
  createdAt: timeOf(at),
  updatedAt: timeOf(at),
  versions: [{ id: `${id}-v1`, number: 1, mediaType: mediaTypeOf(name), bytes, sha256: sumOf(name + bytes), createdAt: timeOf(at), node }],
});

const CHECKLIST = `# Release checklist

Go through this list from top to bottom. Stop at the first line that is not true.

## Before the release

- [ ] The main branch is green.
- [ ] Every open question in the release notes has an answer.
- [ ] Someone who did not write the change has read the migration.
- [ ] The last backup is less than a day old.

## The release

- [ ] Say in the team channel that it starts.
- [ ] Deploy to one node and wait ten minutes.
- [ ] Compare the error rate with that of yesterday.
- [ ] Deploy to the other nodes.

## After it

- [ ] Open the three pages people use most.
- [ ] Close the tasks that went out with it.
- [ ] Write down what took longer than it should.
`;
const before = (text: string, line: string) => text.replace(`${line}\n`, "");
const CHECKLISTS: readonly Written[] = [
  ["2026-10-02T09:14", "node-2", CHECKLIST.split("\n\n## After it")[0]!.replace("- [ ] Compare the error rate with that of yesterday.\n", "")],
  ["2026-10-19T15:40", "node-2", before(before(CHECKLIST, "- [ ] Compare the error rate with that of yesterday."), "- [ ] The last backup is less than a day old.")],
  ["2026-11-06T11:02", undefined, before(CHECKLIST, "- [ ] The last backup is less than a day old.")],
  ["2026-12-03T08:55", "node-3", before(CHECKLIST, "- [ ] Write down what took longer than it should.")],
  ["2026-12-12T14:05", "node-2", CHECKLIST],
];

const NOTES = [
  "The board keeps its filters after a reload.",
  "A slow node no longer holds up the others.",
  "Search finds a task by its short number.",
  "The log follows its end again after a pause.",
  "Schedules show the time of their next run.",
  "An empty lane says what belongs in it.",
  "Copying a branch name works in the narrow panel.",
  "Uploads show how far they are.",
];
const CHANGELOG: readonly Written[] = Array.from({ length: 26 }, (_, index) => {
  const weeks = Array.from({ length: index + 1 }, (_, week) => `## Week ${week + 1}\n\n- ${NOTES[week % NOTES.length]}\n- ${NOTES[(week * 3 + 2) % NOTES.length]}\n`);
  const day = new Date(Date.UTC(2026, 6, 3 + index * 7, 8, (index * 17) % 60));
  return [day.toISOString().slice(0, 16), index % 5 === 2 ? "node-3" : "node-2", `# What changed\n\n${weeks.reverse().join("\n")}`];
});

const ORBIT: readonly DocumentEntry[] = [
  folder("handbook", null, "Handbook", "2026-09-14T10:20"),
  file("onboarding", "handbook", "onboarding.md", [
    ["2026-09-14T10:31", "node-2", "# Your first day\n\n1. Ask for access to the two apps you will work on.\n2. Start an instance of your own.\n3. Pick a small task and finish it.\n"],
    [
      "2026-11-20T09:05",
      "node-3",
      "# Your first day\n\n1. Ask for access to the two apps you will work on.\n2. Start an instance of your own and open its page.\n3. Pick a small task from To do and finish it.\n\n## Your first week\n\nRead the release checklist, then join a release and tick its boxes.\nWrite down what was hard to find. The next person starts with your list.\n",
    ],
  ]),
  file("release-checklist", "handbook", "release-checklist.md", CHECKLISTS),
  folder("on-call", "handbook", "On call", "2026-10-05T13:00"),
  file("rotation", "on-call", "rotation.csv", [
    ["2026-12-01T08:00", "node-2", "week,first,second\n49,Team North,Team South\n50,Team South,Team East\n51,Team East,Team North\n52,Team North,Team South\n"],
  ]),
  file("incident-template", "on-call", "incident-template.md", [
    ["2026-10-05T13:12", "node-3", "# What happened\n\nOne sentence that someone outside the team understands.\n\n## When\n\n| Time | What we saw |\n| --- | --- |\n| | |\n\n## What we change\n\nAt most three things, each with a task.\n"],
  ]),
  folder("decisions", null, "Decisions", "2026-09-21T08:30"),
  file("queue-driver", "decisions", "001-queue-driver.md", [
    ["2026-09-21T08:44", "node-2", "# One queue for every app\n\nWe use one queue service on each node, not one per app.\n\n## Why\n\nMost apps have a few jobs an hour. A service for each of them costs more memory than the jobs do.\n\n## What we give up\n\nA job that fills the queue of one app slows down the others on that node.\n"],
  ]),
  file("search-index", "decisions", "002-search-index.md", [
    ["2026-10-11T16:20", "node-3", "# Search reads from the database\n\nWe do not keep a separate index.\n\n## Why\n\nThe longest list has a few thousand rows. The database answers in under ten milliseconds.\n"],
    ["2026-10-28T10:02", "node-3", "# Search reads from the database\n\nWe do not keep a separate index.\n\n## Why\n\nThe longest list has a few thousand rows. The database answers in under ten milliseconds.\n\n## When we look again\n\nWhen one list has more than fifty thousand rows.\n"],
  ]),
  file("log-retention", "decisions", "003-log-retention.md", [
    ["2026-11-30T12:15", "node-2", "# Logs stay for thirty days\n\nLonger than the longest holiday, short enough to fit on the disk of the smallest node.\n"],
  ]),
  folder("designs", null, "Designs", "2026-10-01T09:00"),
  attachment("board-lanes", "designs", "board-lanes.png", "2026-10-01T09:12", "node-2", 482_113),
  attachment("empty-states", "designs", "empty-states.pdf", "2026-11-17T14:48", "node-2", 1_907_442),
  folder("exports", null, "Exports", "2026-11-02T07:00"),
  file("defaults", "exports", "instance-defaults.json", [
    ["2026-11-02T07:10", "node-3", '{\n  "sleepAfterMinutes": 30,\n  "keepReleases": 5\n}\n'],
    ["2026-12-08T11:33", "node-3", '{\n  "sleepAfterMinutes": 45,\n  "keepReleases": 5,\n  "warmUp": ["/", "/search"]\n}\n'],
  ]),
  attachment("load-test", "exports", "load-test-december.log", "2026-12-16T22:41", "node-3", 4_318_902),
  folder("handbook-2025", null, "Handbook 2025", "2026-01-12T09:00", true),
  file("setup-2025", "handbook-2025", "setup.md", [
    ["2026-01-12T09:10", undefined, "# Setting up a machine\n\nReplaced by the onboarding page in Handbook.\n"],
  ]),
  file("changelog", null, "changelog.md", CHANGELOG),
  file("glossary", null, "glossary.md", [
    ["2026-09-30T10:00", "node-2", "# Words we use\n\n**Instance** — one running copy of a project.\n\n**Node** — a machine that runs instances.\n\n**Lane** — a column of the board.\n"],
  ]),
  file("meeting-notes", null, "meeting-notes.txt", [["2026-10-14T15:00", "node-2", "Moved to the tasks they were about.\n"]], true),
];

/** The few that most projects have. */
const usual = (name: string): readonly DocumentEntry[] => [
  folder("handbook", null, "Handbook", "2026-10-20T09:00"),
  file("onboarding", "handbook", "onboarding.md", [
    ["2026-10-20T09:15", "node-2", `# Working on ${name}\n\nStart an instance, open its page and change one word on it. Then you know the way from an edit to the screen.\n`],
  ]),
  file("release-checklist", "handbook", "release-checklist.md", CHECKLISTS.slice(-2)),
  file("notes", null, "notes.txt", [["2026-12-05T17:20", "node-3", `Ideas for ${name}, in no order.\n\n- Fewer steps in the first form.\n- One place for all settings.\n`]]),
];

export const documentsFor = (project: { id: string; name: string }): readonly DocumentEntry[] =>
  project.id === "orbit" ? ORBIT : project.id === "kite" ? [] : usual(project.name);
