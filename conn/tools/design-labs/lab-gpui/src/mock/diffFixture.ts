// What the Diff panel shows (`DiffPanel.tsx`): an invented change to the sample orders app of the
// Files panel, and what each scope of it holds.

export interface DiffLine {
  readonly kind: "+" | "-" | " ";
  readonly text: string;
  readonly old?: number;
  readonly new?: number;
}
export interface DiffHunk {
  readonly header: string;
  readonly lines: readonly DiffLine[];
}
export interface DiffFile {
  readonly path: string;
  readonly hunks: readonly DiffHunk[];
  readonly binary?: boolean;
  readonly added: number;
  readonly removed: number;
}

/** A hunk from its patch text; the line numbers and the header's counts follow from it. */
function hunk(oldStart: number, newStart: number, context: string, patch: string): DiffHunk {
  let oldLine = oldStart;
  let newLine = newStart;
  const lines = patch
    .replace(/^\n|\n$/g, "")
    .split("\n")
    .map((row): DiffLine => {
      const text = row.slice(1);
      if (row[0] === "+") return { kind: "+", text, new: newLine++ };
      if (row[0] === "-") return { kind: "-", text, old: oldLine++ };
      return { kind: " ", text, old: oldLine++, new: newLine++ };
    });
  const range = (start: number, length: number) => (length === 1 ? `${start}` : `${length ? start : 0},${length}`);
  const header = `@@ -${range(oldStart, oldLine - oldStart)} +${range(newStart, newLine - newStart)} @@`;
  return { header: context ? `${header} ${context}` : header, lines };
}

const count = (hunks: readonly DiffHunk[], kind: DiffLine["kind"]) =>
  hunks.reduce((sum, entry) => sum + entry.lines.filter((line) => line.kind === kind).length, 0);
const changed = (path: string, hunks: readonly DiffHunk[]): DiffFile => ({
  path,
  hunks,
  added: count(hunks, "+"),
  removed: count(hunks, "-"),
});

const controller = [
  hunk(
    5,
    5,
    "namespace App\\Http\\Controllers;",
    `
 namespace App\\Http\\Controllers;

+use App\\Mail\\OrderReceipt;
 use App\\Models\\Order;
 use Illuminate\\Contracts\\View\\View;
+use Illuminate\\Http\\RedirectResponse;
+use Illuminate\\Support\\Facades\\Mail;

 final class OrderController extends Controller
 {
`,
  ),
  hunk(
    14,
    17,
    "public function show(Order $order): View",
    `
     {
         $order->loadMissing('items');

-        $total = $order->totalInCents();
-
-        return view('orders.show', [
-            'order' => $order,
-            'total' => $total,
-        ]);
+        return view('orders.show', ['order' => $order, 'total' => $order->total()]);
     }
+
+    public function place(Order $order): RedirectResponse
+    {
+        abort_unless($order->isDraft(), 409, 'This order was already placed.');
+
+        $order->place();
+        Mail::to($order->customer_email)->queue(new OrderReceipt($order));
+
+        return to_route('orders.show', $order)->with('status', 'Order placed. The receipt is on its way.');
+    }
 }
`,
  ),
];

const mail = [
  hunk(
    0,
    1,
    "",
    `
+<?php
+
+declare(strict_types=1);
+
+namespace App\\Mail;
+
+use App\\Models\\Order;
+use Illuminate\\Bus\\Queueable;
+use Illuminate\\Mail\\Mailable;
+use Illuminate\\Mail\\Mailables\\Content;
+use Illuminate\\Mail\\Mailables\\Envelope;
+
+final class OrderReceipt extends Mailable
+{
+    use Queueable;
+
+    public function __construct(public readonly Order $order) {}
+
+    public function envelope(): Envelope
+    {
+        return new Envelope(subject: "Receipt for order #{$this->order->number}");
+    }
+
+    public function content(): Content
+    {
+        return new Content(markdown: 'mail.orders.receipt');
+    }
+}
`,
  ),
];

const model = [
  hunk(
    8,
    8,
    "final class Order extends Model",
    `
 final class Order extends Model
 {
+    protected $casts = ['placed_at' => 'immutable_datetime'];
+
     public function items(): HasMany
     {
         return $this->hasMany(OrderItem::class);
     }
+
+    public function isDraft(): bool
+    {
+        return $this->placed_at === null;
+    }
+
+    public function place(): void
+    {
+        $this->forceFill(['placed_at' => now()])->save();
+    }
+
     public function totalInCents(): int
     {
-        return (int) $this->items->sum('subtotal_cents');
+        return (int) $this->items->sum(fn (OrderItem $item) => $item->price_cents * $item->quantity);
+    }
+
+    public function total(): string
+    {
+        return Number::currency($this->totalInCents() / 100, in: $this->currency);
     }
 }
`,
  ),
];

const view = [
  hunk(
    1,
    1,
    "<x-app-layout>",
    `
 <x-app-layout>
     <article>
-        <h1>Order #{{ $order->number }}</h1>
+        <header>
+            <h1>Order #{{ $order->number }}</h1>
+            <x-status :placed="! $order->isDraft()" />
+        </header>

         <dl>
`,
  ),
  hunk(
    7,
    10,
    "<dt>Customer</dt>",
    `
             <dt>Customer</dt>
             <dd>{{ $order->customer_name }}</dd>
-            <dt>Total</dt>
-            <dd>
-                {{ number_format($total / 100, 2) }}
-            </dd>
-        </dl>
+              <dt>Total</dt>
+              <dd>{{ $total }}</dd>
+        </dl>
     </article>
 </x-app-layout>
`,
  ),
  // Only the indentation: gone with "Ignore whitespace".
  hunk(
    24,
    25,
    "@push('scripts')",
    `
 @push('scripts')
-  @vite('resources/js/orders.js')
+    @vite('resources/js/orders.js')
 @endpush
`,
  ),
];

const test = [
  hunk(
    0,
    1,
    "",
    `
+<?php
+
+use App\\Mail\\OrderReceipt;
+use App\\Models\\Order;
+use Illuminate\\Support\\Facades\\Mail;
+
+it('queues one receipt when an order is placed', function () {
+    Mail::fake();
+    $order = Order::factory()->draft()->create();
+
+    $this->post(route('orders.place', $order))->assertRedirect(route('orders.show', $order));
+
+    Mail::assertQueued(OrderReceipt::class, fn ($mail) => $mail->order->is($order));
+    expect($order->fresh()->isDraft())->toBeFalse();
+});
+
+it('refuses an order that was already placed', function () {
+    Mail::fake();
+
+    $this->post(route('orders.place', Order::factory()->create()))->assertConflict();
+
+    Mail::assertNothingQueued();
+});
`,
  ),
];

const FILES = {
  controller: changed("app/Http/Controllers/OrderController.php", controller),
  mail: changed("app/Mail/OrderReceipt.php", mail),
  model: changed("app/Models/Order.php", model),
  logo: { path: "public/images/receipt-logo.png", hunks: [], binary: true, added: 0, removed: 0 },
  view: changed("resources/views/orders/show.blade.php", view),
  // Moved without a changed line.
  docs: { path: "docs/receipts.md", hunks: [], added: 0, removed: 0 },
  test: changed("tests/Feature/OrderReceiptTest.php", test),
} satisfies Record<string, DiffFile>;

export const BASE = "main";
export const HEAD = "feat/order-receipts";
export const REFS = ["main", "develop", "release/2.4"];

export const COMMITS = [
  { sha: "9c41e7b", subject: "Cover the receipt with a feature test", files: [FILES.test] },
  { sha: "4f1c2ab", subject: "Send a receipt when an order is placed", files: [FILES.controller, FILES.mail, FILES.model, FILES.logo] },
  { sha: "e03d58c", subject: "Format totals in the order's currency", files: [FILES.model, FILES.view] },
];
export const TURNS: readonly (readonly DiffFile[])[] = [
  [FILES.model, FILES.view],
  [FILES.controller, FILES.mail, FILES.logo, FILES.docs],
  [FILES.test],
];
export const ALL: readonly DiffFile[] = [
  FILES.controller,
  FILES.mail,
  FILES.model,
  FILES.docs,
  FILES.logo,
  FILES.view,
  FILES.test,
];
export const UNCOMMITTED: readonly DiffFile[] = [
  changed(FILES.controller.path, [controller[1]!]),
  changed(FILES.view.path, [view[2]!]),
];

const squeeze = (line: DiffLine) => line.text.replace(/\s+/g, "");

/** The files as `git diff -w` gives them: a block that only moved sideways is no change. */
export function withoutWhitespace(files: readonly DiffFile[]): readonly DiffFile[] {
  return files.flatMap((file) => {
    if (!file.hunks.length) return [file];
    const hunks = file.hunks.flatMap((entry) => {
      const lines: DiffLine[] = [];
      for (let at = 0; at < entry.lines.length; ) {
        const removed: DiffLine[] = [];
        const added: DiffLine[] = [];
        while (entry.lines[at]?.kind === "-") removed.push(entry.lines[at++]!);
        while (entry.lines[at]?.kind === "+") added.push(entry.lines[at++]!);
        const same = removed.length === added.length && removed.every((line, i) => squeeze(line) === squeeze(added[i]!));
        if (same) added.forEach((line, i) => lines.push({ ...removed[i], ...line, kind: " " }));
        else lines.push(...removed, ...added);
        if (entry.lines[at]?.kind === " ") lines.push(entry.lines[at++]!);
      }
      return lines.some((line) => line.kind !== " ") ? [{ ...entry, lines }] : [];
    });
    return hunks.length ? [changed(file.path, hunks)] : [];
  });
}
