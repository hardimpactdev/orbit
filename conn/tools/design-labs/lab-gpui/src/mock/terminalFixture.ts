// What the Terminal panel shows (`TerminalPanel.tsx`): invented commands in the sample orders app.

export const MACHINE = "node-2";
export const FOLDER = "~/apps/orders";

/** A run of text in one of the 16 terminal colours, or in the terminal's own. */
export type Piece = string | readonly [text: string, color: number, bold?: boolean];
export type Line = readonly Piece[];

const GREEN = 2;
const YELLOW = 3;
const BLUE = 4;
const CYAN = 6;
const GREY = 8;

export const prompt = (machine: string, command = ""): Line => [
  [`dev@${machine}`, GREEN],
  " ",
  [FOLDER, BLUE],
  ` $ ${command}`,
];

export const output = (machine: string): readonly Line[] => [
  prompt(machine, "git status -sb"),
  ["## ", ["feat/order-receipts", GREEN], "...", ["origin/feat/order-receipts", 1], " [ahead ", ["1", GREEN], "]"],
  [" ", ["M", 1], " app/Http/Controllers/OrderController.php"],
  [" ", ["M", 1], " resources/views/orders/show.blade.php"],
  [],
  prompt(machine, "php artisan migrate"),
  [],
  ["  ", ["INFO", BLUE, true], "  Running migrations."],
  [],
  ["  2026_12_28_091400_add_placed_at_to_orders ", ["....................", GREY], " 14.21ms ", ["DONE", GREEN, true]],
  [],
  prompt(machine, "php artisan test --filter=Order"),
  [],
  ["   ", ["PASS", GREEN, true], "  Tests\\Unit\\OrderTotalTest"],
  ["  ", ["✓", GREEN], " it adds up price times quantity", ["                       0.04s", GREY]],
  ["  ", ["✓", GREEN], " it formats the total in the order's currency", ["          0.02s", GREY]],
  [],
  ["   ", ["PASS", GREEN, true], "  Tests\\Feature\\OrderReceiptTest"],
  ["  ", ["✓", GREEN], " it queues one receipt when an order is placed", ["         0.31s", GREY]],
  ["  ", ["✓", GREEN], " it refuses an order that was already placed", ["           0.08s", GREY]],
  [],
  ["  Tests:    ", ["4 passed", GREEN, true], " (9 assertions)"],
  ["  Duration: 0.62s"],
  [],
  prompt(machine, "ls"),
  [["app", BLUE], "  artisan  ", ["bootstrap", BLUE], "  composer.json  ", ["config", BLUE], "  ", ["database", BLUE], "  ", ["public", BLUE], "  README.md  ", ["resources", BLUE], "  ", ["storage", CYAN], "  ", ["tests", BLUE]],
  prompt(machine, "tail -n 2 storage/logs/laravel.log"),
  [["[2026-12-28 09:21:07]", GREY], " local.", ["INFO", BLUE], ": Receipt queued {\"order\":1042}"],
  [["[2026-12-28 09:21:09]", GREY], " local.", ["WARNING", YELLOW], ": Mail driver is log, nothing was sent"],
];
