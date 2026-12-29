// Invented data for the Browser panel's toolbar: a fictional Laravel + Inertia book lending app,
// shaped like the PHP Data Bridge payload Conn reads (`conn-web-toolbar`).

export const APP = {
  url: "https://bookshelf.test/books",
  domain: "bookshelf.test",
  version: "12.42.0",
  php: "8.4.11",
  inertia: "2.0.11",
  environment: "local",
  timezone: "UTC",
  locale: "en",
};

export type Query = {
  sql: string;
  duration: number;
  duplicate?: boolean;
  slow?: boolean;
  file: string;
  line: number;
};
export type Model = { model: string; retrieved: number; created?: number; updated?: number; deleted?: number };
export type Stage = { label: string; color: string; ms: number; bytes: number };
export type Prop = {
  name: string;
  value?: unknown;
  badges?: ("Shared" | "Always" | "Deferred")[];
  source?: string;
};
export type Request = {
  id: string;
  status: number;
  method: string;
  uri: string;
  route: string;
  routeUri: string;
  action: string;
  component?: string;
  kind: "page" | "inertia" | "xhr";
  followUp?: boolean;
  duration: number;
  memory: string;
  memoryBytes: number;
  real: string;
  size: string;
  contentType: "HTML" | "Inertia" | "JSON";
  redirect?: string;
  time: string;
  stages: Stage[];
  queries: Query[];
  models: Model[];
  props: Prop[];
  middleware?: readonly string[];
};

const MB = 1024 * 1024;
const stages = (ms: number[], kb: number[]): Stage[] =>
  [
    ["Bootstrapping", "#FC3D46"],
    ["Booting services providers", "#FF9C4D"],
    ["Middleware in", "#FFD53D"],
    ["Controller", "#64BAFF"],
    ["Middleware out", "#FFD53D"],
    ["Preparing response", "#8D76FF"],
  ].map(([label, color], i) => ({ label: label!, color: color!, ms: ms[i]!, bytes: kb[i]! * 1024 }));

const controller = "app/Http/Controllers/BookController.php";
const shared = "app/Http/Middleware/HandleInertiaRequests.php";

const listQueries: Query[] = [
  { sql: 'select * from "sessions" where "id" = ? limit 1', duration: 0.62, file: "vendor/laravel/framework/src/Illuminate/Session/DatabaseSessionHandler.php", line: 96 },
  { sql: 'select * from "users" where "id" = 7 limit 1', duration: 0.48, file: shared, line: 41 },
  { sql: 'select count(*) as aggregate from "books" where "archived_at" is null', duration: 1.9, file: controller, line: 24 },
  { sql: 'select * from "books" where "archived_at" is null order by "title" asc limit 25', duration: 3.4, file: controller, line: 24 },
  { sql: 'select * from "shelves" where "shelves"."id" = 3 limit 1', duration: 0.41, duplicate: true, file: "app/Http/Resources/BookResource.php", line: 18 },
  { sql: 'select * from "shelves" where "shelves"."id" = 3 limit 1', duration: 0.39, duplicate: true, file: "app/Http/Resources/BookResource.php", line: 18 },
  { sql: "select * from \"loans\" where \"returned_at\" is null and \"book_id\" in (1, 2, 3, 4, 5, 6)", duration: 1.2, file: controller, line: 31 },
  { sql: 'select "shelf_id", count(*) as total from "books" group by "shelf_id"', duration: 112.6, slow: true, file: "app/Queries/ShelfTotals.php", line: 14 },
  { sql: 'update "sessions" set "last_activity" = 1798450000 where "id" = ?', duration: 0.88, file: "vendor/laravel/framework/src/Illuminate/Session/DatabaseSessionHandler.php", line: 152 },
];

export const REQUESTS: Request[] = [
  {
    id: "r1",
    status: 302,
    method: "POST",
    uri: "/books/4/loans",
    route: "loans.store",
    routeUri: "/books/{book}/loans",
    action: "App\\Http\\Controllers\\LoanController@store",
    kind: "inertia",
    duration: 64.2,
    memory: "14.00 MB",
    memoryBytes: 14 * MB,
    real: "22.00 MB",
    size: "358 B",
    contentType: "HTML",
    redirect: "/books/4",
    time: "14:02:11",
    stages: stages([9.1, 17.4, 8.2, 24.6, 2.1, 2.8], [2048, 6144, 1024, 3072, 0, 512]),
    queries: [
      { sql: 'select * from "books" where "books"."id" = 4 limit 1', duration: 0.7, file: "app/Http/Controllers/LoanController.php", line: 19 },
      { sql: 'insert into "loans" ("book_id", "member_id", "due_at") values (4, 12, \'2027-01-11\')', duration: 2.3, file: "app/Http/Controllers/LoanController.php", line: 27 },
    ],
    models: [{ model: "App\\Models\\Book", retrieved: 1 }, { model: "App\\Models\\Loan", retrieved: 0, created: 1 }],
    props: [],
  },
  {
    id: "r2",
    status: 200,
    method: "GET",
    uri: "/books/4",
    route: "books.show",
    routeUri: "/books/{book}",
    action: "App\\Http\\Controllers\\BookController@show",
    component: "Books/Show",
    kind: "inertia",
    followUp: true,
    duration: 48.9,
    memory: "14.00 MB",
    memoryBytes: 14 * MB,
    real: "22.00 MB",
    size: "3.12 KB",
    contentType: "Inertia",
    time: "14:02:11",
    stages: stages([8.4, 15.9, 5.5, 15.2, 1.4, 2.5], [2048, 6144, 1024, 2560, 0, 256]),
    queries: [
      { sql: 'select * from "books" where "books"."id" = 4 limit 1', duration: 0.6, file: controller, line: 52 },
      { sql: 'select * from "loans" where "book_id" = 4 order by "created_at" desc', duration: 1.4, file: controller, line: 55 },
    ],
    models: [{ model: "App\\Models\\Book", retrieved: 1 }, { model: "App\\Models\\Loan", retrieved: 3 }],
    props: [{ name: "book", value: { id: 4, title: "Night Trains North", available: false }, source: "BookController.php:58" }],
  },
  {
    id: "r3",
    status: 200,
    method: "GET",
    uri: "/books/search?q=moss",
    route: "books.search",
    routeUri: "/books/search",
    action: "App\\Http\\Controllers\\BookSearchController",
    kind: "xhr",
    duration: 31.7,
    memory: "12.00 MB",
    memoryBytes: 12 * MB,
    real: "22.00 MB",
    size: "612 B",
    contentType: "JSON",
    time: "14:03:27",
    stages: stages([7.8, 13.1, 3.2, 6.3, 0.5, 0.8], [2048, 6144, 512, 1024, 0, 0]),
    queries: [
      { sql: "select * from \"books\" where \"title\" like '%moss%' limit 10", duration: 2.8, file: "app/Http/Controllers/BookSearchController.php", line: 17 },
    ],
    models: [{ model: "App\\Models\\Book", retrieved: 1 }],
    props: [],
  },
  {
    id: "r4",
    status: 200,
    method: "GET",
    uri: "/books",
    route: "books.index",
    routeUri: "/books",
    action: "App\\Http\\Controllers\\BookController@index",
    component: "Books/Index",
    kind: "page",
    duration: 186,
    memory: "18.00 MB",
    memoryBytes: 18 * MB,
    real: "24.00 MB",
    size: "11.48 KB",
    contentType: "HTML",
    time: "14:04:02",
    stages: stages([11.2, 24.8, 9.6, 131.4, 3.1, 5.9], [2048, 8192, 1536, 5632, -256, 1024]),
    queries: listQueries,
    models: [
      { model: "App\\Models\\Book", retrieved: 25 },
      { model: "App\\Models\\Loan", retrieved: 9 },
      { model: "App\\Models\\Shelf", retrieved: 3 },
      { model: "App\\Models\\User", retrieved: 1, updated: 1 },
    ],
    props: [
      { name: "auth", value: { user: { id: 7, role: "librarian" } }, badges: ["Shared"], source: "HandleInertiaRequests.php:41" },
      { name: "books", value: [{ id: 1, title: "The Tide Tables" }, { id: 2, title: "A Field Guide to Moss" }], source: "BookController.php:27" },
      { name: "filters", value: { search: null, shelf: null }, source: "BookController.php:28" },
      { name: "total", value: 248, source: "BookController.php:29" },
      { name: "stats", badges: ["Deferred"], source: "BookController.php:30" },
    ],
  },
];

export const PHP_SETTINGS = {
  requests: [
    ["Post max size", "8M"],
    ["Upload max filesize", "2M"],
    ["Max file uploads", "20"],
    ["Max input vars", "1000"],
    ["Max input time", "60s"],
    ["Socket timeout", "60s"],
  ],
  errors: [
    ["Display errors", "On"],
    ["Error reporting", "E_ALL"],
    ["Log errors", "On"],
    ["OPcache memory", "42.18 MB of 128.00 MB"],
    ["Validate timestamps", "On"],
    ["JIT", "disable"],
  ],
} as const;

export const EXTENSIONS = [
  "Core", "ctype", "curl", "date", "dom", "fileinfo", "filter", "hash", "intl", "json", "mbstring",
  "openssl", "pcntl", "pcre", "PDO", "pdo_pgsql", "redis", "session", "tokenizer", "xml",
  "Zend OPcache", "zip",
];

export const INSTANCE = { id: "128", node: "node-a" };

export type ProcessStatus = "running" | "stopped";
export type Process = {
  id: number;
  name: string;
  command: string;
  status: ProcessStatus;
  usage: string;
  log: [time: string, text: string][];
};
export const PROCESSES: Process[] = [
  {
    id: 1,
    name: "queue",
    command: "php artisan queue:work --tries=3",
    status: "running",
    usage: "0.4% CPU · 84.00 MB",
    log: [
      ["14:02:11", "INFO Processing jobs from the [default] queue."],
      ["14:02:12", "App\\Jobs\\SendLoanReceipt ............ RUNNING"],
      ["14:02:12", "App\\Jobs\\SendLoanReceipt ............ 214.08ms DONE"],
      ["14:03:40", "App\\Jobs\\RefreshShelfTotals ......... RUNNING"],
      ["14:03:41", "App\\Jobs\\RefreshShelfTotals ......... 612.77ms DONE"],
    ],
  },
  {
    id: 2,
    name: "scheduler",
    command: "php artisan schedule:work",
    status: "running",
    usage: "0.1% CPU · 61.00 MB",
    log: [
      ["14:00:00", "INFO Running scheduled tasks."],
      ["14:00:00", "loans:remind-overdue ................ 88.20ms DONE"],
    ],
  },
  {
    id: 3,
    name: "reverb",
    command: "php artisan reverb:start",
    status: "stopped",
    usage: "",
    log: [["13:41:09", "WARN Server stopped."]],
  },
];

export const APP_LOG: [time: string, text: string][] = [
  ["13:58:20", "local.INFO: Loan created {\"loan\":311,\"book\":4}"],
  ["14:00:00", "local.INFO: Sent 2 overdue reminders"],
  ["14:03:41", "local.WARNING: Shelf totals query took 112 ms"],
  ["14:04:02", "local.INFO: Catalogue listed {\"books\":25}"],
];

export type Package = { name: string; version: string; constraint: string; dev?: boolean };
export const COMPOSER: Package[] = [
  { name: "inertiajs/inertia-laravel", version: "2.0.11", constraint: "^2.0" },
  { name: "laravel/framework", version: "12.42.0", constraint: "^12.0" },
  { name: "laravel/reverb", version: "1.6.3", constraint: "^1.6" },
  { name: "laravel/pint", version: "1.26.0", constraint: "^1.24", dev: true },
  { name: "pestphp/pest", version: "4.1.6", constraint: "^4.1", dev: true },
];
export const JAVASCRIPT: Package[] = [
  { name: "@inertiajs/vue3", version: "2.2.19", constraint: "^2.2" },
  { name: "vue", version: "3.5.25", constraint: "^3.5" },
  { name: "tailwindcss", version: "4.1.17", constraint: "^4.1", dev: true },
  { name: "vite", version: "7.2.7", constraint: "^7.2", dev: true },
];
