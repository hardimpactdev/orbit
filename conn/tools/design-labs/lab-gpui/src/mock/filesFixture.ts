import mainSource from "./main.tsx?raw";
import fixturesSource from "./fixtures.ts?raw";
import logo from "../../../../../apps/gpui/crates/conn-assets/assets/icons/brand/antigravity.png";

export interface FileLocation {
  path: string;
  start: number;
  end: number;
}

export interface FileSelection extends FileLocation {
  text: string;
}

const controllerPath = "app/Http/Controllers/OrderController.php";
const modelPath = "app/Models/Order.php";
const viewPath = "resources/views/orders/show.blade.php";

export const walkthroughStart: FileLocation = { path: controllerPath, start: 16, end: 20 };
export const walkthroughReveal: FileLocation = { path: viewPath, start: 8, end: 10 };
const classDefinition: FileLocation = { path: modelPath, start: 8, end: 8 };
const totalDefinition: FileLocation = { path: modelPath, start: 14, end: 17 };

/** Longer than the table preview reads. */
const orderItems =
  "order,product,quantity,price_cents\n" +
  Array.from({ length: 1200 }, (_, i) => `${1001 + (i >> 1)},Product ${(i * 7) % 90},${(i % 4) + 1},${250 + ((i * 35) % 4000)}\n`).join("");

export const fileSources: Record<string, string> = {
  [controllerPath]: `<?php

declare(strict_types=1);

namespace App\\Http\\Controllers;

use App\\Models\\Order;
use Illuminate\\Contracts\\View\\View;

final class OrderController extends Controller
{
    public function show(Order $order): View
    {
        $order->loadMissing('items');

        $total = $order->totalInCents();

        return view('orders.show', [
            'order' => $order,
            'total' => $total,
        ]);
    }
}
`,
  [modelPath]: `<?php

namespace App\\Models;

use Illuminate\\Database\\Eloquent\\Model;
use Illuminate\\Database\\Eloquent\\Relations\\HasMany;

final class Order extends Model
{
    public function items(): HasMany
    {
        return $this->hasMany(OrderItem::class);
    }
    public function totalInCents(): int
    {
        return (int) $this->items->sum('subtotal_cents');
    }
}
`,
  [viewPath]: `<x-app-layout>
    <article>
        <h1>Order #{{ $order->number }}</h1>

        <dl>
            <dt>Customer</dt>
            <dd>{{ $order->customer_name }}</dd>
            <dt>Total</dt>
            <dd>
                {{ number_format($total / 100, 2) }}
            </dd>
        </dl>
    </article>
</x-app-layout>
`,
  "README.md": `# Orders

A small Laravel app that shows an order and its total. It is the example project for the
*Files* walkthrough, so it stays tiny on purpose. Read the [Laravel docs](https://laravel.com/docs)
for anything it leaves out.

## Run it

1. Install the dependencies with \`composer install\`.
2. Copy \`.env.example\` to \`.env\` and set **DB_CONNECTION**.
3. Start the server:

   \`\`\`bash
   php artisan migrate --seed
   php artisan serve
   \`\`\`

4. Open **/orders/1** to see the order page.

## How totals work

Totals are stored in cents, never as floats. \`Order::totalInCents()\` adds up the line items:

\`\`\`php
public function totalInCents(): int
{
    return $this->items->sum(fn (Item $item) => $item->price_cents * $item->quantity);
}
\`\`\`

> **Note:** the view formats cents with \`Number::currency()\`. Don't divide by 100 in Blade,
> or rounding drifts on large orders.

### What an order holds

- A customer, with a name and an email address
- One or more line items
  - Each item has a price in cents and a quantity
  - Discounts are items with a negative price
- A status: ~~draft~~ or *placed*

| Column | Type | Notes |
| --- | --- | --- |
| \`number\` | integer | Shown to customers |
| \`customer_id\` | foreign key | Links to \`customers\` |
| \`total_cents\` | integer | Cached sum of the items |

## To do

- [x] Show the order total
- [x] Store prices in cents
- [ ] Email a receipt when an order is placed
- [ ] Support refunds

---

Questions? Ask in the thread, or see \`app/Models/Order.php\`.
`,
  "database/orders.csv": `number,customer,items,total_cents
1001,Ada Lovelace,3,4599
1002,Grace Hopper,1,1250
1003,Alan Turing,5,8920
1004,Katherine Johnson,2,3300
1005,"North Pier Books, Ltd.",12,20400
`,
  "public/welcome.html": `<!doctype html>
<html lang="en">
  <head>
    <title>Orders</title>
  </head>
  <body>
    <h1>Orders</h1>
  </body>
</html>
`,
  "docs/flows/order/place.mmd": `sequenceDiagram
  %% command: order:place
  %% kind: order.place
  %% status: reviewed
  autonumber
  %% lane C icon=terminal pill=caller tone=gray
  %% lane A icon=hub pill=intent tone=blue
  %% lane D icon=database pill=target tone=amber
  participant C as Customer<br/>Browser
  participant A as Orders app<br/>OrderController
  participant D as Database<br/>orders
  C->>A: Place the order<br/>POST /orders/{order}/place
  %%> Request:
  %%> - the order's number is in the path
  Note over A: Is it still a draft?<br/>Order::isDraft()
  A->>D: Set the time it was placed<br/>placed_at
  %%> What it does:
  %%> - a placed order never becomes a draft again
  D-->>A: Saved
  alt placed
    A-->>C: Back to the order<br/>302 · the receipt is queued
  else already placed
    A--xC: Refused<br/>409
    %%> Errors:
    %%> - \`409\`: this order was already placed
  end
`,
  ".env": `APP_NAME=Orders
APP_ENV=local
DB_CONNECTION=sqlite
`,
  "storage/logs/laravel.log": `[2026-12-28 09:21:07] local.INFO: Receipt queued {"order":1042}
[2026-12-28 09:21:09] local.WARNING: Mail driver is log, nothing was sent
`,
  "database/order_items.csv": orderItems,
  "mock/main.tsx": mainSource,
  "mock/fixtures.ts": fixturesSource,
};

/** What a thread without a project browses: the folder its agent runs in. */
export const scratchFolder = "scratch";
export const scratchSources: Record<string, string> = {
  "check-links.sh": `#!/usr/bin/env bash
set -euo pipefail

# Every link in the notes still answers.
grep -rhoE 'https?://[^ )]+' notes | sort -u | while read -r url; do
  curl --fail --silent --head "$url" > /dev/null || echo "gone: $url"
done
`,
  "notes/questions.md": `# Open questions

- Who answers when a delivery is late?
- Does a refund send a second receipt?
`,
  "notes/release-plan.md": `# Release plan

1. Freeze the branch on **Thursday**.
2. Run the link check: \`./check-links.sh\`
3. Send the notes round.

| Step | Owner | State |
| --- | --- | --- |
| Freeze | dev-one | done |
| Link check | dev-two | open |
`,
  "visits.csv": `day,visits,orders
Monday,1204,31
Tuesday,1377,44
Wednesday,1291,38
`,
};

/** Images the preview paints, by path, and files only the Browser panel shows (PDFs). */
export const fileImages: Record<string, string> = { "public/images/logo.png": logo };
export const fileDocuments = new Set(["docs/invoice.pdf"]);
/** What Git ignores: muted in the tree. */
const ignored = [".env", "storage"];
export const isIgnored = (path: string) => ignored.some((entry) => path === entry || path.startsWith(entry + "/"));

/** A document of an Orbit project, opened as a tab of its own. Its path is `<prefix><project>/<entry>`. */
export const ORBIT_DOCUMENT = "orbit-document://";
export const orbitDocument = {
  file: ORBIT_DOCUMENT + "orders/341",
  project: "orders",
  entry: 341,
  path: "Guides/Placing orders.md",
  revision: 12,
  picture: { name: "The mark on a receipt", src: logo },
  before: `# Placing orders

A customer places a draft order once. From then on its lines and prices are fixed, and a receipt goes
out by email.

## What happens

1. The app checks that the order is still a **draft**.
2. It saves the time in \`placed_at\`.
3. It queues the receipt.

## The receipt

Every receipt starts with the shop's mark:
`,
  after: `The total uses the order's own currency.

| Problem | Answer |
| --- | --- |
| The order was already placed | \`409\` |
| The email bounces | The order stays placed |
`,
};

export function definitionFor(path: string, token: string) {
  if (path !== controllerPath) return undefined;
  if (token === "'orders.show'") return walkthroughReveal;
  if (token === "Order") return classDefinition;
  if (token === "totalInCents") return totalDefinition;
  return undefined;
}

/** One file per icon type in pierreIcons.ts (plus a nested folder for the open state), names only. */
export const iconShowcaseFiles: readonly string[] = [
  "icon-showcase/Card.astro",
  "icon-showcase/babel.config.js",
  "icon-showcase/.bashrc",
  "icon-showcase/biome.json",
  "icon-showcase/welcome.blade.php",
  "icon-showcase/bootstrap.css",
  "icon-showcase/data.json",
  "icon-showcase/.browserslistrc",
  "icon-showcase/bun.lock",
  "icon-showcase/CLAUDE.md",
  "icon-showcase/Dockerfile",
  "icon-showcase/.eslintrc.js",
  "icon-showcase/report.csv",
  "icon-showcase/LICENSE",
  "icon-showcase/backup.tar.gz",
  "icon-showcase/Inter.woff",
  "icon-showcase/.gitignore",
  "icon-showcase/schema.graphql",
  "icon-showcase/photo.gif",
  "icon-showcase/main.c",
  "icon-showcase/engine.cpp",
  "icon-showcase/Program.cs",
  "icon-showcase/app.css",
  "icon-showcase/router.ex",
  "icon-showcase/main.go",
  "icon-showcase/index.html",
  "icon-showcase/app.js",
  "icon-showcase/app.test.js",
  "icon-showcase/Main.kt",
  "icon-showcase/guide.md",
  "icon-showcase/AppDelegate.m",
  "icon-showcase/script.py",
  "icon-showcase/Gemfile",
  "icon-showcase/main.rs",
  "icon-showcase/App.swift",
  "icon-showcase/index.ts",
  "icon-showcase/index.test.ts",
  "icon-showcase/next.config.ts",
  "icon-showcase/package.json",
  "icon-showcase/.oxlintrc.json",
  "icon-showcase/Order.php",
  "icon-showcase/pnpm-lock.yaml",
  "icon-showcase/.postcssrc",
  "icon-showcase/.prettierrc",
  "icon-showcase/Button.tsx",
  "icon-showcase/rolldown.config.js",
  "icon-showcase/theme.scss",
  "icon-showcase/database.sqlite",
  "icon-showcase/.stylelintrc",
  "icon-showcase/Counter.svelte",
  "icon-showcase/icon.svg",
  "icon-showcase/svgo.config.js",
  "icon-showcase/tailwind.config.js",
  "icon-showcase/main.tf",
  "icon-showcase/vite.config.ts",
  "icon-showcase/vitest.config.ts",
  "icon-showcase/conn.code-workspace",
  "icon-showcase/App.vue",
  "icon-showcase/module.wasm",
  "icon-showcase/webpack.config.js",
  "icon-showcase/config.yml",
  "icon-showcase/main.zig",
  "icon-showcase/data.bin",
  "icon-showcase/nested-folder/another-folder/notes.md",
];
