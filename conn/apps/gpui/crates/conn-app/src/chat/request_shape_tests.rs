//! The requests' left line is the composer's, and their buttons have its shape: measured in the
//! drawn pixels (an icon, an answer's mark) and in the painted boxes (words, buttons, corners).

#![expect(
    clippy::expect_used,
    reason = "test scenes: a missing window or element fails the test"
)]

use conn_state::{PendingRequest, SecretRequestStatus, ThreadState, TimelineEntry};
use gpui_kit::test::{TestEventExt as _, TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{
    AnyWindowHandle, Bounds, Corners, Entity, HeadlessAppContext, Pixels, Quad, ScrollDelta,
    SharedString, Window, point, px, size,
};

use super::card_shots::{hover, open_thread_scene_app, settle};
use super::{ChatView, MONO_FONT_FAMILY, inline_code};

pub(super) fn headless() -> HeadlessAppContext {
    HeadlessAppContext::with_platform(
        std::sync::Arc::new(gpui_apple::AppleTextSystem::new()),
        std::sync::Arc::new(crate::superhero::AppAssets),
        gpui_kit::platform::current_headless_renderer,
    )
}

#[track_caller]
pub(super) fn near(actual: f32, expected: f32, what: &str) {
    assert!(
        (actual - expected).abs() <= 0.5,
        "{what}: {actual}, not {expected}"
    );
}

/// The painted boxes at `bounds`.
pub(super) fn quads_at(window: &Window, bounds: Bounds<Pixels>) -> Vec<Quad> {
    let scale = window.scale_factor();
    let close =
        |a: gpui_kit::ScaledPixels, b: Pixels| (a.as_f32() / scale - f32::from(b)).abs() <= 0.5;
    window
        .painted_quads()
        .into_iter()
        .filter(|quad| {
            close(quad.bounds.left(), bounds.left())
                && close(quad.bounds.right(), bounds.right())
                && close(quad.bounds.top(), bounds.top())
                && close(quad.bounds.bottom(), bounds.bottom())
        })
        .collect()
}

/// Asserts that what is painted at `bounds` has corners of `radius` all around.
#[track_caller]
pub(super) fn has_corners(window: &Window, bounds: Bounds<Pixels>, radius: f32, what: &str) {
    let quads = quads_at(window, bounds);
    assert!(
        !quads.is_empty(),
        "{what}: nothing is painted at {bounds:?}"
    );
    let expected = Corners::all(px(radius)).scale(window.scale_factor());
    for quad in quads {
        assert_eq!(quad.corner_radii, expected, "{what}: {radius}px corners");
    }
}

/// The box of the drawn shapes in `region`: every pixel unlike the region's own top left one.
pub(super) fn ink(
    image: &image::RgbaImage,
    window_px: f32,
    region: Bounds<Pixels>,
) -> Bounds<Pixels> {
    let scale = image.width() as f32 / window_px;
    let at = |v: Pixels| (f32::from(v) * scale).round() as u32;
    let (left, right) = (at(region.left()), at(region.right()));
    let (top, bottom) = (at(region.top()), at(region.bottom()));
    let back = image.get_pixel(left, top).0;
    let mut found: Option<(u32, u32, u32, u32)> = None;
    for y in top..bottom {
        for x in left..right {
            let pixel = image.get_pixel(x, y).0;
            let unlike = (0..3).any(|c| pixel[c].abs_diff(back[c]) > 24);
            if unlike {
                let (l, t, r, b) = found.unwrap_or((x, y, x, y));
                found = Some((l.min(x), t.min(y), r.max(x), b.max(y)));
            }
        }
    }
    let (l, t, r, b) = found.unwrap_or_else(|| panic!("nothing is drawn in {region:?}"));
    let px_at = |v: u32| px(v as f32 / scale);
    Bounds::from_corners(point(px_at(l), px_at(t)), point(px_at(r + 1), px_at(b + 1)))
}

fn region(left: f32, top: f32, width: f32, height: f32) -> Bounds<Pixels> {
    Bounds::new(point(px(left), px(top)), size(px(width), px(height)))
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Request {
    Approval,
    Child,
    /// The first question, which can be skipped.
    Question,
    /// The second question, which has a way back.
    SecondQuestion,
    Secret,
    /// A sign-in that did not start.
    SignIn,
    /// A sign-in whose page is ready.
    ReadySignIn,
}

impl Request {
    fn is_sign_in(self) -> bool {
        matches!(self, Self::SignIn | Self::ReadySignIn)
    }
}

const COMMAND: &str = "cargo test --locked -p conn-app";

/// A thread that waits for an answer to `request` alone.
fn thread(request: Request, command: &str) -> ThreadState {
    let mut thread = ThreadState::new("thread-selected");
    thread.synchronized = true;
    match request {
        Request::Approval => {
            thread.entries.push(TimelineEntry::Approval {
                id: "approval-1".to_owned(),
                title: command.to_owned(),
                detail: Some("command".to_owned()),
            });
            thread
                .approval_requests
                .insert("approval-1".to_owned(), "req-1".to_owned());
            thread.pending_requests.insert(
                "req-1".to_owned(),
                PendingRequest {
                    answerable: true,
                    supports_feedback: false,
                },
            );
        }
        Request::Child => {}
        Request::Question | Request::SecondQuestion => {
            let mut entry = crate::ui_tests::kitchen_sink_thread()
                .entries
                .into_iter()
                .find(|entry| matches!(entry, TimelineEntry::UserInputRequest { .. }))
                .expect("the kitchen sink asks a question");
            if let TimelineEntry::UserInputRequest { questions, .. } = &mut entry {
                let mut second = questions[0].clone();
                second.id = "q2".to_owned();
                second.multi_select = true;
                questions.push(second);
            }
            thread.entries.push(entry);
        }
        Request::Secret => thread.entries.push(TimelineEntry::SecretRequest {
            id: "secret-1".to_owned(),
            label: "API token".to_owned(),
            reason: "Needed for staging".to_owned(),
            url: Some("https://auth.example.com".to_owned()),
            placeholder: None,
            file_delivery: false,
            status: SecretRequestStatus::Pending,
            pending: true,
            created_at: None,
        }),
        Request::SignIn | Request::ReadySignIn => thread.entries.push(TimelineEntry::McpSignIn {
            id: "auth-1".to_owned(),
            server: "linear".to_owned(),
            message: "The linear MCP server requires OAuth reauthentication.".to_owned(),
            provider_thread_id: Some("provider-thread".to_owned()),
            notice_at_ms: None,
        }),
    }
    thread
}

struct Scene {
    window: AnyWindowHandle,
    app: Entity<crate::app::ConnMacApp>,
    chat: Entity<ChatView>,
    width: f32,
}

impl Scene {
    fn open(
        ctx: &mut HeadlessAppContext,
        request: Request,
        command: &str,
        theme: &str,
        width: f32,
        height: f32,
    ) -> Self {
        let (window, _, app) =
            open_thread_scene_app(ctx, theme, width, height, thread(request, command), |_| {});
        let chat = ctx.update(|cx| app.read(cx).chat_for_test());
        if width < crate::MIN_WINDOW_WIDTH_PX {
            // In a window this narrow the thread list lies over the thread.
            ctx.update_window(window, |_, window, cx| {
                window.click("sidebar-collapse-btn", cx);
            })
            .expect("a window");
        }
        ctx.update_window(window, |_, window, cx| {
            chat.update(cx, |chat, cx| match request {
                Request::Child => {
                    chat.set_child_approvals_for_test("thread-child", &["req-1"], cx);
                }
                Request::SecondQuestion => {
                    let (_, questions, _) = chat.pending_question().expect("a question");
                    chat.select_user_input_option("input-1", &questions[0], "headless", window, cx);
                    if let Some(state) = chat.user_input_cards.get_mut("input-1") {
                        state._auto_advance = None;
                        state.question_index = 1;
                    }
                    cx.notify();
                }
                Request::SignIn => {
                    chat.fail_mcp_start_for_test("auth-1", window, cx);
                }
                Request::ReadySignIn => chat.ready_mcp_sign_in_for_test("auth-1", window, cx),
                _ => {}
            });
        })
        .expect("a window");
        settle(ctx, window);
        if matches!(request, Request::Question | Request::SecondQuestion) {
            // Next and Send show once there is an answer.
            let composer = ctx.update(|cx| chat.read(cx).composer_for_test());
            ctx.update_window(window, |_, window, cx| {
                composer.update(cx, |composer, cx| {
                    composer.set_text_for_test("My own answer", window, cx);
                });
                chat.update(cx, |_, cx| cx.notify());
            })
            .expect("a window");
            settle(ctx, window);
        }
        hover(ctx, window, point(px(2.0), px(2.0)));
        Self {
            window,
            app,
            chat,
            width,
        }
    }

    /// The narrowest thread the seam allows, beside an open right panel.
    fn beside_panel(
        ctx: &mut HeadlessAppContext,
        request: Request,
        theme: &str,
        height: f32,
    ) -> Self {
        let scene = Self::open(ctx, request, "cargo build", theme, PANEL_WINDOW_PX, height);
        scene.open_panel(ctx);
        scene
    }

    /// The same with the thread list hidden, in a window as wide as that takes.
    fn beside_panel_alone(
        ctx: &mut HeadlessAppContext,
        request: Request,
        theme: &str,
        height: f32,
    ) -> Self {
        let scene = Self::open(ctx, request, "cargo build", theme, 900.0, height);
        ctx.update_window(scene.window, |_, window, cx| {
            window.click("sidebar-collapse-btn", cx);
        })
        .expect("a window");
        scene.open_panel(ctx);
        scene
    }

    fn open_panel(&self, ctx: &mut HeadlessAppContext) {
        ctx.update(|cx| {
            self.app.update(cx, |app, cx| {
                if !app.layout().right_panel_open {
                    app.toggle_right_panel(cx);
                }
            });
        });
        self.set_thread_width(ctx, 280.0);
    }

    fn set_thread_width(&self, ctx: &mut HeadlessAppContext, thread_px: f32) {
        let sidebar = ctx.update(|cx| self.app.read(cx).layout().sidebar_open);
        // The thread list and the gap beside it, and the gap beside the panel.
        let list = if sidebar {
            conn_state::SIDEBAR_DEFAULT_WIDTH + 4.0
        } else {
            0.0
        };
        let panel = self.width - list - 4.0 - thread_px;
        ctx.update(|cx| {
            self.app
                .update(cx, |app, cx| app.set_right_panel_width_for_test(panel, cx));
        });
        settle(ctx, self.window);
        let column = self.find(ctx, "conn-chat-column");
        near(
            f32::from(column.size.width),
            thread_px,
            "the thread as drawn",
        );
    }

    fn find(&self, ctx: &mut HeadlessAppContext, id: &str) -> Bounds<Pixels> {
        ctx.update_window(self.window, |_, window, _| {
            window.find(id.to_owned()).bounds()
        })
        .unwrap_or_else(|error| panic!("`{id}`: {error}"))
    }

    fn with<R>(&self, ctx: &mut HeadlessAppContext, read: impl FnOnce(&mut Window) -> R) -> R {
        ctx.update_window(self.window, |_, window, _| read(window))
            .expect("a window")
    }

    fn shot(&self, ctx: &mut HeadlessAppContext) -> image::RgbaImage {
        ctx.capture_screenshot(self.window).expect("a screenshot")
    }

    /// The composer's edges and where its text starts.
    fn composer(&self, ctx: &mut HeadlessAppContext) -> (Bounds<Pixels>, f32) {
        let card = self.find(ctx, "chat-composer-card");
        let composer = ctx.update(|cx| self.chat.read(cx).composer_for_test());
        let text = ctx
            .update(|cx| composer.read(cx).textarea_bounds_for_test(cx))
            .0
            .expect("the prompt is laid out");
        (card, f32::from(text.left()))
    }

    /// The painted card of the request.
    fn card(&self, ctx: &mut HeadlessAppContext, request: Request) -> Bounds<Pixels> {
        if request.is_sign_in() {
            // The element is the messages' column; its card is as wide as the composer.
            let column = self.find(ctx, "mcp-sign-in-auth-1");
            return Bounds::from_corners(
                point(column.left() - px(16.0), column.top()),
                point(column.right() + px(16.0), column.bottom()),
            );
        }
        self.find(ctx, "request-stack")
    }

    /// The card's body: the painted box 3px inside it, under the header.
    fn body(&self, ctx: &mut HeadlessAppContext, card: Bounds<Pixels>) -> Bounds<Pixels> {
        self.with(ctx, |window| {
            let scale = window.scale_factor();
            window
                .painted_quads()
                .into_iter()
                .map(|quad| {
                    let at = |v: gpui_kit::ScaledPixels| px(v.as_f32() / scale);
                    (
                        Bounds::from_corners(
                            point(at(quad.bounds.left()), at(quad.bounds.top())),
                            point(at(quad.bounds.right()), at(quad.bounds.bottom())),
                        ),
                        quad,
                    )
                })
                .find(|(b, _)| {
                    let close = |a: Pixels, b: Pixels| f32::from(a - b).abs() <= 0.5;
                    close(b.left(), card.left() + px(3.0))
                        && close(b.right(), card.right() - px(3.0))
                        && b.top() > card.top() + px(30.0)
                        && b.bottom() < card.bottom()
                })
                .map(|(b, quad)| {
                    assert_eq!(
                        quad.corner_radii,
                        Corners::all(px(7.0)).scale(scale),
                        "the body is concentric"
                    );
                    b
                })
                .unwrap_or_else(|| panic!("no body in {card:?}"))
        })
    }
}

/// The buttons of `request`: those without a fill, from the left, and the filled ones.
fn buttons(request: Request) -> (&'static [&'static str], &'static [&'static str]) {
    match request {
        Request::Approval | Request::Child => (
            &["approval-more-req-1"],
            &["approval-decline-req-1", "approval-accept-req-1"],
        ),
        Request::Question => (&["question-dismiss-input-1"], &["question-submit-input-1"]),
        Request::SecondQuestion => (
            &["question-back-input-1", "question-dismiss-input-1"],
            &["question-submit-input-1"],
        ),
        Request::Secret => (
            &["secret-url-secret-1"],
            &["secret-decline-secret-1", "secret-save-secret-1"],
        ),
        Request::SignIn => (&["mcp-cancel-auth-1"], &["mcp-retry-auth-1"]),
        Request::ReadySignIn => (&["mcp-cancel-auth-1"], &["mcp-finish-auth-1"]),
    }
}

/// A window with room for a right panel beside the thread.
const PANEL_WINDOW_PX: f32 = 1440.0;

const REQUESTS: [Request; 7] = [
    Request::Approval,
    Request::Child,
    Request::Question,
    Request::SecondQuestion,
    Request::Secret,
    Request::SignIn,
    Request::ReadySignIn,
];

fn check(ctx: &mut HeadlessAppContext, request: Request, theme: &str, width: f32) {
    let at = format!("{request:?}, {theme}, {width}px");
    let scene = Scene::open(ctx, request, COMMAND, theme, width, 900.0);
    check_scene(ctx, &scene, request, width, &at);
}

/// Measures the request `scene` shows, in a window `width` wide.
fn check_scene(
    ctx: &mut HeadlessAppContext,
    scene: &Scene,
    request: Request,
    width: f32,
    at: &str,
) {
    let (composer, line) = scene.composer(ctx);
    let card = scene.card(ctx, request);
    near(f32::from(card.left()), f32::from(composer.left()), at);
    near(f32::from(card.right()), f32::from(composer.right()), at);
    near(line, f32::from(card.left()) + 16.0, at);
    let right_line = f32::from(card.right()) - 16.0;
    scene.with(ctx, |window| has_corners(window, card, 10.0, at));

    // The line over a card of the stack is its own; the header is 34px, between two 3px insets.
    let body = scene.body(ctx, card);
    let edge = if request.is_sign_in() { 0.0 } else { 1.0 };
    near(
        f32::from(body.top() - card.top()),
        edge + 3.0 + 34.0 + 3.0,
        &format!("{at}: the header"),
    );

    let shot = scene.shot(ctx);
    let header = f32::from(card.top()) + 6.0;
    let icon = ink(
        &shot,
        width,
        region(f32::from(card.left()) + 5.0, header, 28.0, 28.0),
    );
    near(
        f32::from(icon.left()),
        line,
        &format!("{at}: the drawn icon"),
    );

    match request {
        Request::Approval | Request::Child => {
            let command = scene.find(ctx, "approval-command-req-1");
            near(
                f32::from(command.left()),
                line,
                &format!("{at}: the command"),
            );
            near(
                f32::from(command.size.height),
                21.0,
                &format!("{at}: its line"),
            );
            let over = if request == Request::Child {
                // Its heading: a line and the space under it.
                20.0 + 8.0
            } else {
                0.0
            };
            near(
                f32::from(command.top() - body.top()),
                1.0 + 13.0 + over,
                &format!("{at}: over the command"),
            );
            near(
                f32::from(body.bottom() - command.bottom()),
                13.0,
                &format!("{at}: under the command"),
            );
            let copy = scene.find(ctx, "copy-approval-req-1");
            let glyph = ink(&shot, width, copy);
            near(
                f32::from(glyph.right()),
                right_line,
                &format!("{at}: the drawn Copy"),
            );
        }
        Request::Question | Request::SecondQuestion => {
            let option = scene.with(ctx, |window| {
                window
                    .find((SharedString::from("question-opt-input-1"), 1_usize))
                    .bounds()
            });
            near(
                f32::from(option.left()) + 8.0,
                line,
                &format!("{at}: an answer"),
            );
            near(f32::from(option.right()) - 8.0, right_line, at);
            let mark = ink(
                &shot,
                width,
                region(
                    f32::from(option.left()) + 1.0,
                    f32::from(option.top()) + 8.0,
                    24.0,
                    20.0,
                ),
            );
            near(f32::from(mark.left()), line, &format!("{at}: its mark"));
            // Its hover fill, which a chosen answer keeps.
            hover(ctx, scene.window, option.center());
            scene.with(ctx, |window| has_corners(window, option, 8.0, at));
        }
        Request::ReadySignIn => {
            let open = scene.find(ctx, "mcp-open-auth-1");
            near(
                f32::from(open.left()) + 8.0,
                line,
                &format!("{at}: Open sign-in page"),
            );
            near(
                f32::from(open.size.height),
                28.0,
                &format!("{at}: its height"),
            );
            let words = scene.with(ctx, |window| {
                let font = gpui_kit::Font {
                    weight: gpui_kit::FontWeight::MEDIUM,
                    ..window.text_style().font()
                };
                inline_code::shape(
                    window,
                    "Open sign-in page",
                    font,
                    px(13.0),
                    gpui_kit::black(),
                )
                .width
            });
            near(
                f32::from(open.size.width),
                f32::from(words).ceil() + 2.0 * 8.0 + 4.0 + 12.0,
                &format!("{at}: its 13px medium words, the icon and the space around them"),
            );
            scene.with(ctx, |window| {
                assert!(quads_at(window, open).is_empty(), "{at}: no fill at rest");
            });
            hover(ctx, scene.window, open.center());
            scene.with(ctx, |window| has_corners(window, open, 8.0, at));
        }
        Request::Secret | Request::SignIn => {}
    }
    if request == Request::Approval {
        let terminal = ink(&shot, width, region(right_line - 20.0, header, 28.0, 28.0));
        near(
            f32::from(terminal.right()),
            right_line,
            &format!("{at}: what ends the header"),
        );
    }

    let (plain, filled) = buttons(request);
    // The words stand over the filled buttons only where one row has no room for both.
    let wraps = {
        let mut wide = 8.0 + 6.0 - 4.0;
        for id in plain.iter().chain(filled) {
            wide += f32::from(scene.find(ctx, id).size.width) + 4.0;
        }
        wide > f32::from(card.size.width)
    };
    let mut next = f32::from(card.left()) + 8.0;
    for id in plain {
        let button = scene.find(ctx, id);
        near(f32::from(button.left()), next, &format!("{at}: {id}"));
        next = f32::from(button.right()) + 4.0;
        scene.with(ctx, |window| {
            assert!(
                quads_at(window, button).is_empty(),
                "{at}: {id} has no fill at rest"
            );
        });
        hover(ctx, scene.window, button.center());
        scene.with(ctx, |window| has_corners(window, button, 8.0, at));
    }
    let mut end = f32::from(card.right()) - 6.0;
    for id in filled.iter().rev() {
        let button = scene.find(ctx, id);
        near(f32::from(button.right()), end, &format!("{at}: {id}"));
        end = f32::from(button.left()) - 4.0;
        scene.with(ctx, |window| has_corners(window, button, 8.0, at));
    }
    if !wraps {
        assert!(next <= end + 4.0 + 0.5, "{at}: the buttons stand apart");
    }
    for id in plain.iter().chain(filled) {
        let button = scene.find(ctx, id);
        near(f32::from(button.size.height), 28.0, &format!("{at}: {id}"));
        assert!(
            button.left() >= card.left() && button.right() <= card.right(),
            "{at}: {id} is inside the card"
        );
        let second_line = if wraps { 28.0 + 4.0 } else { 0.0 };
        let (over, under) = if plain.contains(id) {
            (6.0, 6.0 + second_line)
        } else {
            (6.0 + second_line, 6.0)
        };
        near(
            f32::from(button.top() - body.bottom()),
            over,
            &format!("{at}: over {id}"),
        );
        near(
            f32::from(card.bottom() - button.bottom()),
            under,
            &format!("{at}: under {id}"),
        );
    }
    assert_eq!(
        wraps,
        request == Request::Secret && card.size.width < px(300.0),
        "{at}: only a secret with a page in the narrowest threads needs a second line"
    );
}

/// Beside a panel the thread is 280px at its narrowest.
#[test]
fn requests_fit_the_narrowest_thread_beside_a_panel() {
    let mut ctx = headless();
    for theme in ["dark-ocean", "conn-light"] {
        for request in REQUESTS {
            let at = format!("{request:?}, {theme}, beside a panel");
            let scene = Scene::beside_panel(&mut ctx, request, theme, 900.0);
            check_scene(&mut ctx, &scene, request, PANEL_WINDOW_PX, &at);
        }
    }
}

/// The height kept for a request counts its second line of buttons exactly where one is drawn, so
/// the body keeps its least height in the lowest window with a long prompt under it.
#[test]
fn a_second_line_of_buttons_has_its_height_in_the_lowest_window() {
    let mut ctx = headless();
    let low = crate::MIN_WINDOW_HEIGHT_PX;
    // With the thread list hidden the thread's card has the shell's inset at its left, so the same
    // column leaves it less.
    for (list, scene) in [
        (
            "shown",
            Scene::beside_panel(&mut ctx, Request::Secret, "dark-ocean", low),
        ),
        (
            "hidden",
            Scene::beside_panel_alone(&mut ctx, Request::Secret, "dark-ocean", low),
        ),
    ] {
        let composer = ctx.update(|cx| scene.chat.read(cx).composer_for_test());
        ctx.update_window(scene.window, |_, window, cx| {
            composer.update(cx, |composer, cx| {
                composer.set_text_for_test(&["a line"; 8].join("\n"), window, cx);
            });
        })
        .expect("a window");
        let mut seen = [false; 2];
        for thread_px in 280_u16..=320 {
            let at = format!("{thread_px}px, the list {list}");
            scene.set_thread_width(&mut ctx, f32::from(thread_px));
            let card = scene.card(&mut ctx, Request::Secret);
            let body = scene.body(&mut ctx, card);
            let open = scene.find(&mut ctx, "secret-url-secret-1");
            let save = scene.find(&mut ctx, "secret-save-secret-1");
            let lines = if save.top() > open.top() { 2 } else { 1 };
            seen[lines - 1] = true;
            let counted = ctx.update(|cx| scene.chat.read(cx).request_lines(cx));
            assert_eq!(counted, lines, "{at}: as counted");
            // The body's box has a line of its own over what scrolls in it.
            assert!(
                f32::from(body.size.height) >= 40.0 + 1.0 - 0.5,
                "{at}: {body:?} keeps its least"
            );
            near(f32::from(card.bottom() - save.bottom()), 6.0, &at);
            let dock = scene.find(&mut ctx, "chat-composer-card");
            assert!(
                card.top() >= px(44.0) && card.bottom() < dock.top(),
                "{at}: {card:?}"
            );
        }
        assert_eq!(seen, [true, true], "both layouts, with the list {list}");
    }
}

#[test]
fn requests_stand_on_the_composers_left_line_in_dark() {
    let mut ctx = headless();
    for width in [1100.0, 420.0] {
        for request in REQUESTS {
            check(&mut ctx, request, "dark-ocean", width);
        }
    }
}

#[test]
fn requests_stand_on_the_composers_left_line_in_light() {
    let mut ctx = headless();
    for request in REQUESTS {
        check(&mut ctx, request, "conn-light", 1100.0);
    }
}

/// The words of a request, by where its first line is drawn: a letter with a straight stem starts
/// within a pixel of its place.
#[test]
fn the_words_of_a_request_start_on_the_line() {
    let mut ctx = headless();
    for request in [
        Request::Child,
        Request::Question,
        Request::Secret,
        Request::SignIn,
    ] {
        let scene = Scene::open(&mut ctx, request, COMMAND, "dark-ocean", 900.0, 900.0);
        let (_, line) = scene.composer(&mut ctx);
        let card = scene.card(&mut ctx, request);
        let body = scene.body(&mut ctx, card);
        let shot = scene.shot(&mut ctx);
        let words = ink(
            &shot,
            900.0,
            region(
                f32::from(body.left()) + 2.0,
                f32::from(body.top()) + 12.0,
                200.0,
                21.0,
            ),
        );
        let bearing = f32::from(words.left()) - line;
        assert!(
            (-0.5..=1.5).contains(&bearing),
            "{request:?}: the words start at {bearing} from the line"
        );
    }
}

/// The accessible ids of a request's buttons, in the order the keyboard and assistive tech take.
#[test]
fn the_order_and_the_names_of_the_actions_stay() {
    let mut ctx = headless();
    for (request, expected) in [
        (Request::Approval, vec!["More", "Decline", "Approve"]),
        (Request::Child, vec!["More", "Decline", "Approve"]),
        (
            Request::SecondQuestion,
            vec!["Back", "Skip question", "Send"],
        ),
        (
            Request::Secret,
            vec!["Open sign-in page", "Decline", "Save"],
        ),
        (Request::SignIn, vec!["Cancel", "Try again"]),
        (
            Request::ReadySignIn,
            vec!["Open sign-in page", "Copy link", "Cancel", "Finish sign-in"],
        ),
    ] {
        // On one line, and in the narrowest thread, where a secret's buttons take two.
        for scene in [
            Scene::open(&mut ctx, request, COMMAND, "dark-ocean", 1100.0, 900.0),
            Scene::beside_panel(&mut ctx, request, "dark-ocean", 900.0),
        ] {
            let names = scene.with(&mut ctx, |window| {
                window
                    .elements()
                    .iter()
                    .filter_map(|element| element.label().map(str::to_owned))
                    .filter(|label| expected.contains(&label.as_str()))
                    .collect::<Vec<_>>()
            });
            assert_eq!(names, expected, "{request:?}");
        }
    }
}

/// A command of many lines scrolls to its end in a low window, and the buttons stay in view.
#[test]
fn a_long_command_scrolls_and_leaves_the_buttons_in_view() {
    let mut ctx = headless();
    let command = (1..=80)
        .map(|n| format!("echo line-{n} && \\"))
        .collect::<Vec<_>>()
        .join("\n");
    for width in [1100.0, 420.0] {
        let scene = Scene::open(
            &mut ctx,
            Request::Approval,
            &command,
            "dark-ocean",
            width,
            crate::MIN_WINDOW_HEIGHT_PX,
        );
        let card = scene.card(&mut ctx, Request::Approval);
        let body = scene.body(&mut ctx, card);
        let composer = scene.composer(&mut ctx).0;
        assert!(card.top() >= px(44.0) && card.bottom() < composer.top());
        assert!(f32::from(body.size.height) >= 40.0, "{body:?}");
        for id in ["approval-decline-req-1", "approval-accept-req-1"] {
            let button = scene.find(&mut ctx, id);
            near(f32::from(card.bottom() - button.bottom()), 6.0, id);
            near(f32::from(button.top() - body.bottom()), 6.0, id);
        }
        let long = scene.find(&mut ctx, "approval-command-req-1");
        assert!(long.bottom() > body.bottom() + px(400.0), "{long:?}");
        ctx.update_window(scene.window, |_, window, cx| {
            window.pointer_move(body.center(), None, cx);
            window.dispatch_event(
                gpui_kit::InputEvent::to_platform_input(gpui_kit::ScrollEvent {
                    position: body.center(),
                    delta: ScrollDelta::Pixels(point(px(0.0), px(-4000.0))),
                    ..Default::default()
                }),
                cx,
            );
        })
        .expect("a window");
        settle(&mut ctx, scene.window);
        let end = scene.find(&mut ctx, "approval-command-req-1");
        near(
            f32::from(body.bottom() - end.bottom()),
            13.0,
            "the last line and the space under it",
        );
    }
}

/// How wide `text` is in the code font at `size_px`.
pub(super) fn code_width(window: &Window, text: &str, size_px: f32) -> f32 {
    let font = gpui_kit::Font {
        family: MONO_FONT_FAMILY.into(),
        ..window.text_style().font()
    };
    f32::from(inline_code::shape(window, text, font, px(size_px), gpui_kit::black()).width)
}

/// An approval's command is 13px code on 21px lines.
#[test]
fn an_approvals_command_is_as_large_as_the_text_around_it() {
    let mut ctx = headless();
    let row = "M".repeat(60);
    let command = format!("{row}\n{row}\n{row}");
    let scene = Scene::open(
        &mut ctx,
        Request::Approval,
        &command,
        "dark-ocean",
        1100.0,
        900.0,
    );
    let place = scene.find(&mut ctx, "approval-command-req-1");
    near(f32::from(place.size.height), 63.0, "three lines of 21px");
    let shot = scene.shot(&mut ctx);
    let drawn = ink(
        &shot,
        1100.0,
        Bounds::from_corners(
            place.origin - point(px(2.0), px(0.0)),
            point(place.right() - px(40.0), place.bottom()),
        ),
    );
    let expected = scene.with(&mut ctx, |window| code_width(window, &row, 13.0));
    assert!(
        (f32::from(drawn.size.width) - expected).abs() <= 2.0,
        "{} wide, not {expected}",
        f32::from(drawn.size.width)
    );
}

/// Renders every request offscreen to PNG, wide and narrow, dark and light. It opens no window on
/// screen and takes no focus.
///
/// `CONN_REQUEST_SHOTS_DIR=<dir> cargo test -p conn-app render_request_screenshots -- --ignored`
#[test]
#[ignore = "writes PNGs; set CONN_REQUEST_SHOTS_DIR"]
fn render_request_screenshots() {
    let Some(dir) = std::env::var_os("CONN_REQUEST_SHOTS_DIR") else {
        return;
    };
    let dir = std::path::Path::new(&dir);
    std::fs::create_dir_all(dir).expect("an output folder");
    let mut ctx = headless();
    for (theme, label) in [("dark-ocean", "dark"), ("conn-light", "light")] {
        for (width, size) in [(1100.0, "wide"), (420.0, "narrow")] {
            for request in REQUESTS {
                let scene = Scene::open(&mut ctx, request, COMMAND, theme, width, 640.0);
                scene
                    .shot(&mut ctx)
                    .save(dir.join(format!("{request:?}-{label}-{size}.png")))
                    .expect("a saved PNG");
            }
        }
        for request in REQUESTS {
            let scene = Scene::beside_panel(&mut ctx, request, theme, 640.0);
            scene
                .shot(&mut ctx)
                .save(dir.join(format!("{request:?}-{label}-panel.png")))
                .expect("a saved PNG");
        }
    }
}
