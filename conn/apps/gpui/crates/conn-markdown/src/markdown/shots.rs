//! Offscreen renders of Markdown. The Files panel's preview
//! (`render_markdown_preview_screenshots`) is env-gated; its fixture is the lab's `README.md`
//! (`filesFixture.ts`). The glint of a wrapped chip is checked in its pixels.

use std::path::Path;

use conn_theme::Tokens;
use gpui_kit::{
    AppContext as _, Bounds, Context, IntoElement, ParentElement as _, Point, Render, Styled as _,
    Window, WindowBounds, WindowOptions, div, px, size,
};

use super::{MarkdownOptions, render_markdown};
use crate::color::{chat_page, hsla};

const README: &str = "\
# Orders

A small Laravel app that shows an order and its total. It is the example project for the
*Files* walkthrough, so it stays tiny on purpose. Read the [Laravel docs](https://laravel.com/docs)
for anything it leaves out.

## Run it

1. Install the dependencies with `composer install`.
2. Copy `.env.example` to `.env` and set **DB_CONNECTION**.
3. Start the server:

   ```bash
   php artisan migrate --seed
   php artisan serve
   ```

4. Open **/orders/1** to see the order page.

## How totals work

Totals are stored in cents, never as floats. `Order::totalInCents()` adds up the line items:

```php
public function totalInCents(): int
{
    return $this->items->sum(fn (Item $item) => $item->price_cents * $item->quantity);
}
```

> **Note:** the view formats cents with `Number::currency()`. Don't divide by 100 in Blade,
> or rounding drifts on large orders.

### What an order holds

- A customer, with a name and an email address
- One or more line items
  - Each item has a price in cents and a quantity
  - Discounts are items with a negative price
- A status: ~~draft~~ or *placed*

| Column | Type | Notes |
| --- | --- | --- |
| `number` | integer | Shown to customers |
| `customer_id` | foreign key | Links to `customers` |
| `total_cents` | integer | Cached sum of the items |

## To do

- [x] Show the order total
- [x] Store prices in cents
- [ ] Email a receipt when an order is placed
- [ ] Support refunds

---

Questions? Ask in the thread, or see `app/Models/Order.php`.
";

const CODE_CLOSE_UP: &str = "\
```php
// Cents, never floats.
public function totalInCents(): int
{
    return $this->items->sum(fn (Item $item) => $item->price_cents * $item->quantity);
}
```

```rust
fn main() {
    let total: u32 = 4599; // cents
    println!(\"{}\", \"order\");
}
```
";

const TABLE_CLOSE_UP: &str = "\
| Column | Type | Notes |
| --- | --- | --- |
| `number` | integer | Shown to customers |
| `customer_id` | foreign key | Links to `customers` |
| `total_cents` | integer | Cached sum of the items |
";

/// The preview on the panel's background, padded as the Files panel pads it (16 by 12).
struct Probe {
    markdown: &'static str,
    tokens: Tokens,
}

impl Render for Probe {
    fn render(&mut self, _: &mut Window, _: &mut Context<'_, Self>) -> impl IntoElement {
        div()
            .size_full()
            .bg(hsla(chat_page(&self.tokens)))
            .text_color(hsla(self.tokens.foreground))
            .px(px(16.0))
            .py(px(12.0))
            .child(render_markdown(
                "shot",
                self.markdown,
                &self.tokens,
                &MarkdownOptions::files_preview(),
            ))
    }
}

/// Renders the preview offscreen to PNG in Dark Ocean and Light. It opens no window on screen and
/// takes no focus: GPUI's headless renderer draws into a texture.
///
/// `CONN_MD_SHOTS_DIR=<dir> cargo test -p conn-markdown render_markdown_preview_screenshots -- --ignored`
#[test]
#[ignore = "writes PNGs; set CONN_MD_SHOTS_DIR"]
fn render_markdown_preview_screenshots() {
    use gpui_kit::test::TestWindowExt as _;

    let Some(dir) = std::env::var_os("CONN_MD_SHOTS_DIR") else {
        return;
    };
    let dir = Path::new(&dir);
    std::fs::create_dir_all(dir).expect("an output folder");
    let full_height: f32 = std::env::var("CONN_MD_SHOTS_HEIGHT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(1250.0);
    // `current_platform(true)` needs the main thread, which libtest does not give a test.
    let mut ctx = gpui_kit::HeadlessAppContext::with_platform(
        std::sync::Arc::new(gpui_apple::AppleTextSystem::new()),
        std::sync::Arc::new(conn_assets::superhero::AppAssets),
        gpui_kit::platform::current_headless_renderer,
    );
    let shots: [(&str, &'static str, f32, f32); 3] = [
        ("page", README, 640.0, full_height),
        ("code", CODE_CLOSE_UP, 640.0, 340.0),
        ("table", TABLE_CLOSE_UP, 640.0, 150.0),
    ];
    for (theme_id, label) in [("dark-ocean", "dark"), ("conn-light", "light")] {
        let theme = conn_theme::theme_by_id(theme_id).expect("a built-in theme");
        let tokens = Tokens::derive(&theme);
        for (name, markdown, width, height) in shots {
            let probe_tokens = tokens.clone();
            let (window, _view) = ctx.update(|cx| {
                gpui_kit::init(cx);
                conn_assets::fonts::register(cx);
                conn_ui::theme::apply_kit_theme(&tokens, cx);
                gpui_kit::open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                            Point::default(),
                            size(px(width), px(height)),
                        ))),
                        focus: false,
                        show: false,
                        ..Default::default()
                    },
                    cx,
                    |_, cx| {
                        cx.new(|_| Probe {
                            markdown,
                            tokens: probe_tokens,
                        })
                    },
                )
                .expect("a window")
            });
            for _ in 0..4 {
                ctx.update_window(window, |_, w, c| w.render_frame(c))
                    .expect("a frame");
                ctx.run_until_parked();
            }
            let image = ctx.capture_screenshot(window).expect("a screenshot");
            image
                .save(dir.join(format!("{name}-{label}.png")))
                .expect("a saved PNG");
        }
    }
}

/// An address in inline code, wider than its column.
const LONG_URL: &str =
    "https://forge.test/org/repo/tree/main/packages/desktop/src?query=wrapped-inline-code";

struct WrappedChip {
    tokens: Tokens,
    opened: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
}

impl Render for WrappedChip {
    fn render(&mut self, _: &mut Window, _: &mut Context<'_, Self>) -> impl IntoElement {
        let opened = self.opened.clone();
        let options = MarkdownOptions {
            on_open_url: Some(std::rc::Rc::new(move |url, _, _| {
                opened.borrow_mut().push(url.to_owned());
                true
            })),
            ..MarkdownOptions::default()
        };
        div()
            .size_full()
            .bg(hsla(chat_page(&self.tokens)))
            .child(render_markdown(
                "wrapped",
                &format!("`{LONG_URL}`"),
                &self.tokens,
                &options,
            ))
    }
}

/// A press on any line of a wrapped address lights the glyphs of every line, moves nothing, and
/// opens the one address; with Reduce Motion on the picture never changes.
#[test]
fn a_press_on_a_wrapped_chip_lights_every_line_of_it() {
    use crate::inline_code::painted_chips;
    use gpui_kit::test::{TestEventExt as _, TestWindowExt as _};
    use gpui_kit::{MouseButton, point};

    const WIDTH: f32 = 300.0;
    let mut ctx = gpui_kit::HeadlessAppContext::with_platform(
        std::sync::Arc::new(gpui_apple::AppleTextSystem::new()),
        std::sync::Arc::new(conn_assets::superhero::AppAssets),
        gpui_kit::platform::current_headless_renderer,
    );
    let tokens = Tokens::derive(&conn_theme::theme_by_id("dark-ocean").expect("a built-in theme"));
    let opened = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let (window, _view) = ctx.update(|cx| {
        gpui_kit::init(cx);
        conn_assets::fonts::register(cx);
        conn_ui::theme::apply_kit_theme(&tokens, cx);
        cx.set_reduce_motion(false);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                Point::default(),
                size(px(WIDTH), px(120.0)),
            ))),
            focus: false,
            show: false,
            ..Default::default()
        };
        let opened = opened.clone();
        gpui_kit::open_window(options, cx, |_, cx| {
            cx.new(|_| WrappedChip { tokens, opened })
        })
        .expect("a window")
    });
    // One frame's chip fragments, `(left, top, width)`, and its picture.
    let shot = |ctx: &mut gpui_kit::HeadlessAppContext| {
        ctx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            painted_chips::take();
            window.render_frame(cx);
        })
        .expect("a frame");
        let fragments = painted_chips::take();
        (
            fragments,
            ctx.capture_screenshot(window).expect("a screenshot"),
        )
    };
    let (fragments, still) = shot(&mut ctx);
    assert!(fragments.len() >= 2, "the chip wraps: {fragments:?}");
    let columns = still.width() as usize;
    let scale = columns as f32 / WIDTH;
    // How many pixels of each fragment's line are clearly lighter than in `still`, both as RGBA.
    let lighter = |image: &[u8]| -> Vec<usize> {
        let light = |pixel: &[u8; 4]| pixel[..3].iter().map(|c| i32::from(*c)).sum::<i32>();
        let row = columns * 4;
        fragments
            .iter()
            .map(|(_, top, _)| {
                let from = (f32::from(*top) * scale) as usize * row;
                let to = ((f32::from(*top) + super::BODY_LINE_HEIGHT_PX) * scale) as usize * row;
                image[from..to]
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(still.as_raw()[from..to].as_chunks::<4>().0)
                    .filter(|(now, before)| light(now) > light(before) + 30)
                    .count()
            })
            .collect()
    };

    for reduced in [false, true] {
        ctx.update(|cx| cx.set_reduce_motion(reduced));
        for (left, top, width) in &fragments {
            let on = point(*left + *width * 0.5, *top + px(11.0));
            ctx.update_window(window, |_, window, cx| {
                window.pointer_down(on, MouseButton::Left, cx);
            })
            .expect("a press");
            ctx.advance_clock(std::time::Duration::from_millis(50));
            let (during, lit) = shot(&mut ctx);
            assert_eq!(during, fragments, "the chip keeps its place");
            if reduced {
                assert!(lit == still, "Reduce Motion plays nothing");
            } else {
                let lighter = lighter(lit.as_raw());
                assert!(
                    lighter.iter().all(|pixels| *pixels > 50),
                    "every line lights: {lighter:?}"
                );
            }
            ctx.advance_clock(std::time::Duration::from_millis(100));
            let (_, after) = shot(&mut ctx);
            assert!(after == still, "the chip looks as it did before");
            ctx.update_window(window, |_, window, cx| {
                window.pointer_up(on, MouseButton::Left, cx);
            })
            .expect("a release");
            assert_eq!(opened.borrow_mut().split_off(0), [LONG_URL]);
        }
    }
}
