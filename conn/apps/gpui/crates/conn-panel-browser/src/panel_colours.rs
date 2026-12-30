//! The colours a web panel gets for the page it stands on.
//!
//! The page is what the card beside it really shows. The theme mixes its colours for the opaque
//! `shell_card`, so on that page they would have less contrast. [`PanelColours::on_card`] gives all
//! of them the page's factor of light, which keeps every contrast among them, and evens out what
//! white, the red that has to be text, and 8-bit steps leave over.
//!
//! Where the panels paint with them is in [`uses`], from the panels' own styles (`panels/*/src`).
//! Whether that list is complete is not for this module to say: `web_panel_contrast.test.mjs` reads
//! the real panels, in every theme and state, and fails for a place that is missing here.

use conn_theme::{Appearance, Rgba, Tokens, color_mix_oklab};
use conn_ui::chrome::{card_solid_fill, composite_over};
use conn_ui::color::{TEXT_CONTRAST, contrast, contrast_unrounded, stepped};

/// A colour the panels paint with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Name {
    /// The page itself.
    Page,
    /// White in dark and black in light, which the stylesheets lay over a row.
    Wash,
    /// Black, for the scrim behind a dialog.
    Shade,
    /// The box that stands out from the page: `--shell-field` in dark, `--card` in light.
    Raised,
    /// Menus, tooltips and dialogs.
    Popover,
    PopoverText,
    Text,
    Muted,
    Red,
    Green,
    Amber,
    Blue,
    RedText,
    GreenText,
    AmberText,
    BlueText,
    Primary,
    PrimaryText,
    Border,
    Ring,
    Divider,
    /// The line of a button and a field, `--shell-divider-header`.
    ButtonLine,
    /// What lies over a button or a menu's item under the pointer, `--shell-highlight`: translucent.
    Highlight,
    Control,
    MutedFill,
}

const COUNT: usize = Name::MutedFill as usize + 1;

/// The colours that move, in the order they are chosen. In dark all of them get lighter with the
/// page, in light darker: a line with the page, a surface with the line on it, the text on that
/// with the surface. One that nothing around it asks to move stays the theme's own.
const MOVING: [Name; 21] = [
    Name::Text,
    Name::Red,
    Name::Green,
    Name::Amber,
    Name::Blue,
    Name::Control,
    Name::Border,
    Name::Divider,
    Name::ButtonLine,
    Name::Highlight,
    Name::Popover,
    Name::Muted,
    Name::RedText,
    Name::GreenText,
    Name::AmberText,
    Name::BlueText,
    Name::Ring,
    Name::Primary,
    Name::PrimaryText,
    Name::PopoverText,
    Name::MutedFill,
];

/// Text, glyphs and focus lines: nothing lighter in dark, or darker in light, has to be told from
/// them but the button that [`PanelColours::settled`] moves along.
const INKS: [Name; 10] = [
    Name::Green,
    Name::Amber,
    Name::Blue,
    Name::Red,
    Name::Muted,
    Name::RedText,
    Name::GreenText,
    Name::AmberText,
    Name::BlueText,
    Name::Ring,
];

/// Lines and surfaces, from the page up.
const STACK: [Name; 7] = [
    Name::MutedFill,
    Name::Control,
    Name::Border,
    Name::Divider,
    Name::ButtonLine,
    Name::Popover,
    Name::Primary,
];

/// A status: its colour, and that of its text.
const STATUSES: [(Name, Name); 4] = [
    (Name::Red, Name::RedText),
    (Name::Green, Name::GreenText),
    (Name::Amber, Name::AmberText),
    (Name::Blue, Name::BlueText),
];

/// How a style paints, as CSS would: a colour, one laid over another, or two mixed.
#[derive(Clone, Debug, PartialEq)]
enum Paint {
    Plain(Name),
    /// A share of the first over the second.
    Over(Box<Paint>, f32, Box<Paint>),
    /// `color-mix(in oklab, first share, second)`.
    Mix(Box<Paint>, f32, Box<Paint>),
}

impl From<Name> for Paint {
    fn from(name: Name) -> Self {
        Self::Plain(name)
    }
}

impl Use {
    fn is_mixed_from(&self, name: Name) -> bool {
        self.ink.is_mixed_from(name) || self.ground.is_mixed_from(name)
    }
}

impl Paint {
    /// This with a share of `top` laid over it.
    fn under(self, top: impl Into<Self>, share: f32) -> Self {
        Self::Over(Box::new(top.into()), share, Box::new(self))
    }

    /// Main text, or a line drawn in it on the page alone.
    fn is_main_text(&self) -> bool {
        match self {
            Self::Plain(name) => matches!(name, Name::Text | Name::PopoverText),
            Self::Over(top, _, under) => {
                **top == Self::Plain(Name::Text) && **under == Self::Plain(Name::Page)
            }
            Self::Mix(..) => false,
        }
    }

    fn is_mixed_from(&self, name: Name) -> bool {
        match self {
            Self::Plain(own) => *own == name,
            Self::Over(first, _, second) | Self::Mix(first, _, second) => {
                first.is_mixed_from(name) || second.is_mixed_from(name)
            }
        }
    }

    fn mixed(self, share: f32, other: impl Into<Self>) -> Self {
        Self::Mix(Box::new(self), share, Box::new(other.into()))
    }
}

/// One place where a panel paints `ink` on `ground`.
#[derive(Clone, Debug)]
struct Use {
    ink: Paint,
    ground: Paint,
    /// The least contrast it needs, whatever it had.
    at_least: f32,
}

fn on(ink: impl Into<Paint>, ground: impl Into<Paint>) -> Use {
    Use {
        ink: ink.into(),
        ground: ground.into(),
        at_least: 1.0,
    }
}

/// The steps of red, green and blue around a colour, nearest first.
static NEAR: std::sync::LazyLock<Vec<(i8, i8, i8)>> = std::sync::LazyLock::new(|| {
    let steps = || -3_i8..=3;
    let mut near: Vec<_> = steps()
        .flat_map(|r| steps().flat_map(move |g| steps().map(move |b| (r, g, b))))
        .collect();
    let far = |(r, g, b): &(i8, i8, i8)| {
        i32::from(*r).pow(2) + i32::from(*g).pow(2) + i32::from(*b).pow(2)
    };
    near.sort_by_key(far);
    near
});

/// Contrast is judged exactly, and in the 8-bit steps of a screen: under a faint tint one step is a
/// hundredth of it.
#[derive(Clone, Copy, Debug)]
enum Rounding {
    Never,
    Nearest,
}

const ROUNDINGS: [Rounding; 2] = [Rounding::Never, Rounding::Nearest];

/// Tips a half of a step to one side.
const TIE: f32 = 0.01 / 255.0;

/// What a place needs in each of [`ROUNDINGS`].
type Wanted = [f32; ROUNDINGS.len()];

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct PanelColours {
    dark: bool,
    colours: [Rgba; COUNT],
}

impl PanelColours {
    /// The theme's own colours, on the page it made them for.
    fn designed(tokens: &Tokens) -> Self {
        let dark = tokens.appearance == Appearance::Dark;
        let wash = if dark { 1.0 } else { 0.0 };
        let mut own = Self {
            dark,
            colours: [Rgba::new(wash, wash, wash, 1.0); COUNT],
        };
        for (name, colour) in [
            (Name::Shade, Rgba::new(0.0, 0.0, 0.0, 1.0)),
            (Name::Page, tokens.shell_card),
            (
                Name::Raised,
                if dark {
                    tokens.shell_field
                } else {
                    tokens.card
                },
            ),
            (Name::Popover, tokens.popover),
            (Name::PopoverText, tokens.popover_foreground),
            (Name::Text, tokens.foreground),
            (Name::Muted, tokens.muted_foreground),
            (Name::Red, tokens.destructive),
            (Name::Green, tokens.success),
            (Name::Amber, tokens.warning),
            (Name::Blue, tokens.info),
            (Name::RedText, tokens.destructive_foreground),
            (Name::GreenText, tokens.success_foreground),
            (Name::AmberText, tokens.warning_foreground),
            (Name::BlueText, tokens.info_foreground),
            (Name::Primary, tokens.primary),
            (Name::PrimaryText, tokens.primary_foreground),
            (Name::Border, tokens.border),
            (Name::Ring, tokens.ring),
            (Name::Divider, tokens.shell_divider),
            (Name::Control, tokens.shell_control),
            (Name::MutedFill, tokens.muted),
        ] {
            own.set(name, colour);
        }
        // What Linked items derives from these two while nothing else is sent.
        let (line, highlight) = if dark {
            (0.921_35, 0.08)
        } else {
            (0.933_33, 0.06)
        };
        // Not in 8-bit steps, as the page mixes it.
        own.colours[Name::ButtonLine as usize] = color_mix_oklab(
            stepped(tokens.shell_divider),
            line,
            stepped(tokens.foreground),
        );
        own.set(Name::Highlight, tokens.foreground.with_alpha(highlight));
        own
    }

    /// [`Self::on_card`], worked out once for each of the last themes: every panel asks for it, on
    /// every load.
    pub(crate) fn for_theme(tokens: &Tokens) -> Self {
        static KNOWN: std::sync::Mutex<Vec<(Tokens, PanelColours)>> =
            std::sync::Mutex::new(Vec::new());
        let mut known = KNOWN
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((_, colours)) = known.iter().find(|(theme, _)| theme == tokens) {
            return *colours;
        }
        let colours = Self::on_card(tokens);
        // Light and dark, with and without transparency, and a few that are tried out.
        if known.len() >= 8 {
            known.remove(0);
        }
        known.push((tokens.clone(), colours));
        colours
    }

    /// The colours for a panel beside a card.
    ///
    /// Contrast is a ratio of light, so colours that all get lighter by one factor keep it among
    /// themselves: that factor is the page's, and every colour painted on it follows. White cannot,
    /// and a red may have to be stronger than that to be text. What these two and the 8-bit steps
    /// leave to do is evened out after that; what needs nothing stays the theme's own.
    pub(crate) fn on_card(tokens: &Tokens) -> Self {
        let own = Self::designed(tokens);
        let mut sent = own;
        sent.set(Name::Page, card_solid_fill(tokens));
        // The theme's own page, and a red that is text on it: nothing to do.
        if sent.page() == own.page()
            && own.contrast(&on(Name::Red, Name::Page), Rounding::Never) >= TEXT_CONTRAST
        {
            return own;
        }
        let factor = light(sent.page()) / light(own.page());
        let mut fixed_button = false;
        if sent.page() != own.page() {
            for name in MOVING {
                sent.set(name, own.scaled(name, factor));
            }
            // A button whose text is at the end of the scale already keeps its colour for that.
            if own.has_text_at_the_end(Name::Primary) {
                sent.set(Name::Primary, own.primary());
                fixed_button = true;
            }
        }
        let scaled = sent;
        if let Some(red) = own.calm_red(sent) {
            sent.set(Name::Red, red);
        } else if sent.contrast(&on(Name::Red, Name::Page), Rounding::Never) < TEXT_CONTRAST {
            sent = own.readable_red(sent);
        }
        // Main text has little or no way to follow a fill, so in dark the fill takes the shade that
        // suits it as well.
        if own.dark {
            sent = own.with_main_text(sent);
            if fixed_button {
                sent.set(Name::Primary, own.under_its_text(sent));
            }
            for fill in [Name::Red, Name::Amber, Name::Blue] {
                sent.set(fill, own.shaded(sent, fill));
            }
        }
        own.joined(own.settled(sent), scaled)
    }

    /// Whether the text on the button `fill` is white, or black, in the theme already.
    fn has_text_at_the_end(&self, fill: Name) -> bool {
        let text = self.get(Name::PrimaryText);
        text == end_of(text, self.get(fill))
    }

    /// The primary button as near to its own colour as keeps its text, which is white already:
    /// under the pointer the button is mixed with main text, and lighter for that.
    fn under_its_text(&self, sent: Self) -> Rgba {
        let places = self.wanted(uses(Name::PrimaryText, self.dark));
        let own = self.get(Name::Primary);
        let black = Rgba::new(0.0, 0.0, 0.0, 1.0);
        (0..=64_u8)
            .map(|step| match step {
                0 => own,
                _ => color_mix_oklab(black, f32::from(step) / 255.0, own),
            })
            .find(|button| self.held_by(&sent.with(Name::Primary, *button), &places))
            .unwrap_or(own)
    }

    /// The colour `name` with `factor` times its light, or as near to that as white or black allow.
    fn scaled(&self, name: Name, factor: f32) -> Rgba {
        let own = self.get(name);
        let wanted = light(own) * factor;
        let away = if factor > 1.0 { 1.0 } else { 0.0 };
        let end = Rgba::new(away, away, away, own.a);
        let off = |colour: &Rgba| (light(*colour) - wanted).abs();
        (0..=u8::MAX)
            .map(|step| match step {
                0 => own,
                _ => color_mix_oklab(end, f32::from(step) / 255.0, own),
            })
            .map(stepped)
            .min_by(|a, b| off(a).total_cmp(&off(b)))
            .unwrap_or(own)
    }

    /// `sent` with main text as far towards white or black as its own places need.
    fn with_main_text(&self, mut sent: Self) -> Self {
        for name in [Name::Text, Name::PopoverText] {
            let places = self.reachable(&sent, self.wanted(uses(name, self.dark)));
            let places: Vec<_> = places
                .into_iter()
                .filter(|(place, _)| matches!(place.ink, Paint::Plain(ink) if ink == name))
                .collect();
            let from = sent.get(name);
            let end = end_of(from, sent.page());
            sent = (0..=32_u8)
                .map(|step| color_mix_oklab(end, f32::from(step) / 32.0, from))
                .map(|shade| sent.with(name, shade))
                .find(|moved| self.held_by(moved, &places))
                .unwrap_or_else(|| sent.with(name, end));
        }
        sent
    }

    /// `sent` with a red just strong enough for text on the page.
    fn readable_red(&self, sent: Self) -> Self {
        let places = self.wanted(uses(Name::Red, self.dark));
        let own = self.get(Name::Red);
        let end = end_of(own, self.page());
        (1..=u8::MAX)
            .map(|step| color_mix_oklab(end, f32::from(step) / 255.0, own))
            .map(|red| sent.with(Name::Red, red))
            .find(|moved| self.held_by(moved, &places))
            .unwrap_or(sent)
    }

    /// `sent` with the last steps evened out. What stands on the page is a stack: a line on the page,
    /// a surface that the line is on, text on that. So each takes the least that holds, from the page
    /// up, and leaves the next the most room. Lines and surfaces stay within a few steps of where
    /// they were scaled to, so none takes on another hue.
    fn settled(&self, mut sent: Self) -> Self {
        let mut anchor = sent;
        let fixed_button = self.has_text_at_the_end(Name::Primary);
        for round in 0..8 {
            let last = sent;
            sent = self.with_main_text(sent);
            for name in INKS {
                sent = self.inked(sent, name, anchor.get(name));
            }
            if self.dark && round == 0 {
                for fill in [Name::Red, Name::Amber, Name::Blue] {
                    let shade = self.shaded(sent, fill);
                    sent.set(fill, shade);
                    anchor.set(fill, shade);
                }
            }
            if fixed_button {
                sent.set(Name::Primary, self.under_its_text(sent));
            } else {
                // A button follows the focus lines inside it, which may have had to go further.
                let further = [Name::Muted, Name::Ring]
                    .map(|line| light(sent.get(line)) / light(self.get(line)))
                    .into_iter()
                    .max_by(|a, b| (a - 1.0).abs().total_cmp(&(b - 1.0).abs()))
                    .unwrap_or(1.0);
                anchor.set(Name::Primary, self.scaled(Name::Primary, further));
                anchor.set(Name::Ring, self.scaled(Name::Ring, further));
            }
            for name in STACK {
                if !(fixed_button && name == Name::Primary) {
                    sent = self.stacked(sent, name, anchor.get(name));
                }
            }
            sent = self.inked(sent, Name::PrimaryText, anchor.get(Name::PrimaryText));
            if sent == last {
                break;
            }
        }
        sent
    }

    /// `sent` with the line or surface `name` in the shade near `from` that keeps its places, or is
    /// the least short of it, and of those the one that stands out from the page the least.
    fn stacked(&self, sent: Self, name: Name, from: Rgba) -> Self {
        let places = self.wanted(uses(name, self.dark));
        let short = |colours: &Self| -> f32 {
            let short = |(place, wanted): &(Use, Wanted)| self.shortfall(colours, place, wanted);
            places.iter().map(short).sum()
        };
        let own = sent.with_own(name, self);
        if short(&own) <= 0.0 {
            return own;
        }
        let near = |channel: f32, by: i8| (channel + f32::from(by) / 255.0).clamp(0.0, 1.0);
        let on_page = on(name, Name::Page);
        let mut best = (f32::INFINITY, f32::INFINITY, sent);
        for (r, g, b) in NEAR.iter() {
            let shade = Rgba::new(near(from.r, *r), near(from.g, *g), near(from.b, *b), from.a);
            let moved = sent.with(name, shade);
            let missing = short(&moved);
            let out = moved.contrast(&on_page, Rounding::Never);
            if missing < best.0 || (missing <= best.0 && out < best.1) {
                best = (missing, out, moved);
            }
        }
        best.2
    }

    /// `sent` with what is still short made up for together. Three or four colours that hold each
    /// other in place only fit in some 8-bit shades, and no one of them can get there alone: steps of
    /// one or two colours are tried, and kept where less is missing in all. The same colours always
    /// give the same result, and none moves more than a few steps.
    fn joined(&self, mut sent: Self, scaled: Self) -> Self {
        let all: Vec<_> = MOVING
            .into_iter()
            .flat_map(|name| self.wanted(uses(name, self.dark)))
            .collect();
        let mut all = self.reachable(&sent, all);
        // Main text is far from faint, so what 8-bit steps leave over is its to take, not a line's.
        for (place, wanted) in &mut all {
            if place.ink.is_main_text() {
                *wanted = wanted.map(|least| least * MAIN_TEXT_STEP);
            }
        }
        let missing = |colours: &Self, index: usize| {
            let (place, wanted) = &all[index];
            self.shortfall(colours, place, wanted)
        };
        let mut short: Vec<f32> = (0..all.len()).map(|index| missing(&sent, index)).collect();
        let fixed_button = self.has_text_at_the_end(Name::Primary);
        let free: Vec<_> = MOVING
            .into_iter()
            .filter(|name| !matches!(name, Name::Text | Name::PopoverText))
            .filter(|name| !(fixed_button && *name == Name::Primary))
            .collect();
        let touched: Vec<Vec<usize>> = free
            .iter()
            .map(|name| {
                (0..all.len())
                    .filter(|index| all[*index].0.is_mixed_from(*name))
                    .collect()
            })
            .collect();
        // Lines and surfaces stay near where the page's factor put them, so that greys stay grey.
        let anchor = sent;
        let mut dice = Dice(0x2545_f491);
        let mut idle = 0;
        while idle < IDLE_TRIES {
            idle += 1;
            // Start from a place that is short, and move one of its colours, and maybe another.
            let Some(worst) = dice.pick_short(&short) else {
                break;
            };
            let involved: Vec<_> = (0..free.len())
                .filter(|index| all[worst].0.is_mixed_from(free[*index]))
                .collect();
            if involved.is_empty() {
                continue;
            }
            let first = involved[dice.below(involved.len())];
            let second = dice.below(free.len());
            let mut moved = sent;
            let mut near = true;
            for index in [Some(first), (dice.below(3) > 0).then_some(second)]
                .into_iter()
                .flatten()
            {
                let name = free[index];
                let mut step = |channel: f32| channel + (dice.below(5) as f32 - 2.0) / 255.0;
                let from = moved.get(name);
                let shade = match name {
                    Name::Highlight => from.with_alpha(step(from.a)),
                    _ => Rgba::new(step(from.r), step(from.g), step(from.b), from.a),
                };
                let start = if STACK.contains(&name) {
                    scaled.get(name)
                } else {
                    anchor.get(name)
                };
                near &= [
                    shade.r - start.r,
                    shade.g - start.g,
                    shade.b - start.b,
                    shade.a - start.a,
                ]
                .into_iter()
                .all(|by| by.abs() <= 5.5 / 255.0);
                near &= [shade.r, shade.g, shade.b, shade.a]
                    .into_iter()
                    .all(|channel| (0.0..=1.0).contains(&channel));
                moved.set(name, shade);
            }
            if !near {
                continue;
            }
            let mut indices: Vec<_> = touched[first].iter().chain(&touched[second]).collect();
            indices.sort_unstable();
            indices.dedup();
            let before: f32 = indices.iter().map(|index| short[**index]).sum();
            let mut after = 0.0;
            for index in &indices {
                after += missing(&moved, **index);
                if after >= before {
                    break;
                }
            }
            if after < before {
                for index in indices {
                    short[*index] = missing(&moved, *index);
                }
                sent = moved;
                idle = 0;
            }
        }
        // What moved along without need goes back to where it was, or to the theme's own.
        for (index, name) in free.iter().enumerate() {
            let now: f32 = touched[index].iter().map(|place| short[*place]).sum();
            for back in [sent.with_own(*name, self), sent.with_own(*name, &anchor)] {
                let then: Vec<_> = touched[index].iter().map(|p| missing(&back, *p)).collect();
                if then.iter().sum::<f32>() <= now {
                    for (place, value) in touched[index].iter().zip(then) {
                        short[*place] = value;
                    }
                    sent = back;
                    break;
                }
            }
        }
        sent
    }

    /// `sent` with the text or glyph colour `name` as far from the page, `from` where it was scaled
    /// to, as its own places need: on a tint that is a little more than the page asks for.
    fn inked(&self, sent: Self, name: Name, from: Rgba) -> Self {
        let places = self.wanted(uses(name, self.dark));
        let ground = match name {
            Name::PrimaryText => sent.get(Name::Primary),
            _ => sent.page(),
        };
        let end = end_of(from, ground);
        (0..=128_u8)
            .map(|step| match step {
                0 => from,
                _ => color_mix_oklab(end, f32::from(step) / 255.0, from),
            })
            .map(|ink| sent.with(name, ink))
            .find(|moved| self.held_by(moved, &places))
            .unwrap_or_else(|| sent.with(name, from))
    }

    /// How much of the contrast a place needs is missing, as a share of it.
    fn shortfall(&self, sent: &Self, place: &Use, wanted: &Wanted) -> f32 {
        let missing = sent
            .outcomes(place, false)
            .into_iter()
            .zip(wanted)
            .map(|(has, wanted)| (1.0 - has / wanted).max(0.0))
            .fold(0.0, f32::max);
        let too_faint =
            place.at_least > 1.0 && sent.contrast(place, Rounding::Never) < place.at_least;
        if missing > 0.0 && !too_faint && self.is_unchanged(sent, place) {
            return 0.0;
        }
        // What is too faint to read weighs more than what is a little fainter than it was.
        missing * if place.at_least > 1.0 { 100.0 } else { 1.0 }
    }

    pub(crate) fn page(&self) -> Rgba {
        self.get(Name::Page)
    }
    pub(crate) fn foreground(&self) -> Rgba {
        self.get(Name::Text)
    }
    pub(crate) fn popover(&self) -> Rgba {
        self.get(Name::Popover)
    }
    pub(crate) fn popover_foreground(&self) -> Rgba {
        self.get(Name::PopoverText)
    }
    pub(crate) fn muted_foreground(&self) -> Rgba {
        self.get(Name::Muted)
    }
    pub(crate) fn destructive(&self) -> Rgba {
        self.get(Name::Red)
    }
    pub(crate) fn success(&self) -> Rgba {
        self.get(Name::Green)
    }
    pub(crate) fn warning(&self) -> Rgba {
        self.get(Name::Amber)
    }
    pub(crate) fn info(&self) -> Rgba {
        self.get(Name::Blue)
    }
    pub(crate) fn destructive_foreground(&self) -> Rgba {
        self.get(Name::RedText)
    }
    pub(crate) fn success_foreground(&self) -> Rgba {
        self.get(Name::GreenText)
    }
    pub(crate) fn warning_foreground(&self) -> Rgba {
        self.get(Name::AmberText)
    }
    pub(crate) fn info_foreground(&self) -> Rgba {
        self.get(Name::BlueText)
    }
    pub(crate) fn primary(&self) -> Rgba {
        self.get(Name::Primary)
    }
    pub(crate) fn primary_foreground(&self) -> Rgba {
        self.get(Name::PrimaryText)
    }
    pub(crate) fn border(&self) -> Rgba {
        self.get(Name::Border)
    }
    pub(crate) fn ring(&self) -> Rgba {
        self.get(Name::Ring)
    }
    pub(crate) fn shell_divider(&self) -> Rgba {
        self.get(Name::Divider)
    }
    pub(crate) fn shell_divider_header(&self) -> Rgba {
        self.get(Name::ButtonLine)
    }
    pub(crate) fn shell_highlight(&self) -> Rgba {
        self.get(Name::Highlight)
    }
    /// Whether the two that a panel derives itself are what it derives from the colours sent.
    pub(crate) fn derives(&self, tokens: &Tokens) -> bool {
        let own = Self::designed(tokens);
        [Name::Text, Name::Divider, Name::ButtonLine, Name::Highlight]
            .into_iter()
            .all(|name| self.get(name) == own.get(name))
    }
    pub(crate) fn shell_control(&self) -> Rgba {
        self.get(Name::Control)
    }
    pub(crate) fn muted(&self) -> Rgba {
        self.get(Name::MutedFill)
    }

    fn get(&self, name: Name) -> Rgba {
        self.colours[name as usize]
    }

    /// Colours are sent in 8-bit steps, so they are judged in them.
    fn set(&mut self, name: Name, colour: Rgba) {
        self.colours[name as usize] = stepped(colour);
    }

    /// These with `name` as it is in `own`, to the last digit.
    fn with_own(mut self, name: Name, own: &Self) -> Self {
        self.colours[name as usize] = own.colours[name as usize];
        self
    }

    fn with(mut self, name: Name, colour: Rgba) -> Self {
        self.set(name, colour);
        self
    }

    fn paint(&self, paint: &Paint) -> Rgba {
        match paint {
            Paint::Plain(name) => self.get(*name),
            Paint::Over(top, share, under) => {
                let top = self.paint(top);
                composite_over(top.with_alpha(top.a * share), self.paint(under))
            }
            Paint::Mix(first, share, second) => {
                color_mix_oklab(self.paint(first), *share, self.paint(second))
            }
        }
    }

    fn contrast(&self, place: &Use, rounding: Rounding) -> f32 {
        let (ink, ground) = self.shown(place);
        match rounding {
            Rounding::Never => contrast_unrounded(ink, ground),
            Rounding::Nearest => contrast(ink, ground),
        }
    }

    fn shown(&self, place: &Use) -> (Rgba, Rgba) {
        let ground = composite_over(self.paint(&place.ground), self.page());
        (composite_over(self.paint(&place.ink), ground), ground)
    }

    /// The contrast of a place in each of [`ROUNDINGS`]. A half of a step can go either way on a
    /// screen: `best` is the higher outcome, otherwise the lower.
    fn outcomes(&self, place: &Use, best: bool) -> Wanted {
        let (ink, ground) = self.shown(place);
        let nudged = |by: f32| {
            let nudge = |c: Rgba| Rgba::new(c.r + by, c.g + by, c.b + by, 1.0);
            contrast(nudge(ink), nudge(ground))
        };
        let pick = if best { f32::max } else { f32::min };
        let screen = pick(nudged(-TIE), pick(nudged(0.0), nudged(TIE)));
        [contrast_unrounded(ink, ground), screen]
    }

    /// Whether the colours of a place are the same in `sent`.
    fn is_unchanged(&self, sent: &Self, place: &Use) -> bool {
        self.shown(place) == sent.shown(place)
    }

    /// Whether `sent` has in every one of `places` the contrast these colours have there.
    fn held_by(&self, sent: &Self, places: &[(Use, Wanted)]) -> bool {
        places
            .iter()
            .all(|(place, wanted)| self.shortfall(sent, place, wanted) <= 0.0)
    }

    fn wanted(&self, places: Vec<Use>) -> Vec<(Use, Wanted)> {
        places
            .into_iter()
            .map(|place| {
                let wanted = self
                    .outcomes(&place, true)
                    .map(|had| had.max(place.at_least));
                (place, wanted)
            })
            .collect()
    }

    /// A red that is dark enough for text on a light page, but greyer than the darker red would be,
    /// so that its tint gets no darker and all other text can stay as it is. None where the red
    /// needs no change, or where there is no such red.
    fn calm_red(&self, sent: Self) -> Option<Rgba> {
        let places = self.wanted(uses(Name::Red, self.dark));
        // On another page the text moves anyway.
        if self.dark || self.page() != sent.page() || self.held_by(&sent, &places) {
            return None;
        }
        // The ring moves by a step instead: a red that suits it too is hardly red any more.
        let text = [Name::Text, Name::Muted, Name::RedText];
        let on_red = text
            .into_iter()
            .flat_map(|name| uses(name, self.dark))
            .filter(|place| place.ground.is_mixed_from(Name::Red))
            .collect();
        let on_red = self.wanted(on_red);
        let own = self.get(Name::Red);
        (0..=CALMEST).step_by(4).find_map(|grey| {
            let grey = f32::from(grey) / 255.0;
            let end = Rgba::new(grey, grey, grey, 1.0);
            (1..=u8::MAX)
                .map(|step| color_mix_oklab(end, f32::from(step) / 255.0, own))
                .find(|red| self.held_by(&sent.with(Name::Red, *red), &places))
                .filter(|red| self.held_by(&sent.with(Name::Red, *red), &on_red))
        })
    }

    /// The shade of the dark theme's fill `name`, nearest to its own colour, that keeps its places
    /// and those of main text over it, or main text as much as any near shade does. Green gives a
    /// glyph the most light for what it adds to a tint, blue the least.
    fn shaded(&self, sent: Self, name: Name) -> Rgba {
        let over: Vec<_> = uses(Name::Text, self.dark)
            .into_iter()
            .filter(|place| place.ground.is_mixed_from(name))
            .collect();
        let whole = self.wanted(over);
        let over = self.reachable(&sent, whole.clone());
        self.shade_for(sent, name, &whole, true)
            .or_else(|| self.shade_for(sent, name, &over, true))
            .or_else(|| self.shade_for(sent, name, &over, false))
            .unwrap_or_else(|| sent.get(name))
    }

    /// The nearest shade of `name` that keeps its places and `all` of `over`, or else the one that
    /// is the least short of them.
    fn shade_for(&self, sent: Self, name: Name, over: &[(Use, Wanted)], all: bool) -> Option<Rgba> {
        let short = |colours: &Self| -> f32 {
            let short = |(place, wanted): &(Use, Wanted)| self.shortfall(colours, place, wanted);
            over.iter().map(short).sum()
        };
        if short(&sent) <= 0.0 {
            return Some(sent.get(name));
        }
        let places = self.wanted(uses(name, self.dark));
        let own = self.get(name);
        let [red, green, blue] = [own.r, own.g, own.b].map(|c| (c * 255.0).round() as u8);
        let reds = match name {
            // It may have to get much lighter to be text.
            Name::Red => red..=u8::MAX,
            _ => red.saturating_sub(48)..=red.saturating_add(16),
        };
        let blues = match name {
            // Within the red's own hue: no orange and no pink.
            Name::Red => 0..=blue.saturating_add(48),
            _ => blue.saturating_sub(56)..=blue.saturating_add(16),
        };
        let mut best = (f32::INFINITY, None);
        for r in reds.step_by(3) {
            for b in blues.clone().step_by(3) {
                let shade = |g: u8| {
                    let level = |byte: u8| f32::from(byte) / 255.0;
                    Rgba::new(level(r), level(g), level(b), 1.0)
                };
                // The least green that serves its own places.
                let (mut low, mut high) = match name {
                    Name::Red => reds_green(own, b),
                    _ => (green.saturating_sub(16), green.saturating_add(60)),
                };
                while low < high {
                    let middle = low.midpoint(high);
                    if self.held_by(&sent.with(name, shade(middle)), &places) {
                        high = middle;
                    } else {
                        low = middle + 1;
                    }
                }
                let moved = sent.with(name, shade(low));
                if !self.held_by(&moved, &places) {
                    continue;
                }
                let far = [r.abs_diff(red), low.abs_diff(green), b.abs_diff(blue)]
                    .map(|by| f32::from(by).powi(2))
                    .iter()
                    .sum::<f32>()
                    .sqrt();
                let missing = short(&moved);
                let cost = missing * 10_000.0 + far;
                if cost < best.0 && (missing <= 0.0 || !all) {
                    best = (cost, Some(shade(low)));
                }
            }
        }
        best.1
    }

    /// `places` with what main text can still have there: no more than white has with nothing new
    /// but the card's colour, and a red that is text. Where even white has less on the page, it
    /// takes that share less twice on the surfaces that move with the page, once for the page and
    /// once for the lines on the surface: lines and other text do not give way for it.
    fn reachable(&self, sent: &Self, mut places: Vec<(Use, Wanted)>) -> Vec<(Use, Wanted)> {
        if !self.dark {
            return places;
        }
        let page = on(Name::Text, Name::Page);
        let bound = self.bound(sent);
        let share = bound.contrast(&page, Rounding::Never) / self.contrast(&page, Rounding::Never);
        for (place, wanted) in &mut places {
            if place.ink.is_main_text() {
                let most = bound.outcomes(place, false);
                for (wanted, most) in wanted.iter_mut().zip(most) {
                    *wanted = wanted.min(most) * share.min(1.0).powi(2);
                }
            }
        }
        places
    }

    /// The theme's own colours with nothing new but what has to be: the card's colour, main text in
    /// white, and the red that is text with the least tint, if its own is not.
    fn bound(&self, sent: &Self) -> Self {
        let white = Rgba::new(1.0, 1.0, 1.0, 1.0);
        let bound = self
            .with(Name::Page, sent.page())
            .with(Name::Text, white)
            .with(Name::PopoverText, white);
        let red = on(Name::Red, Name::Page);
        if bound.contrast(&red, Rounding::Never) >= TEXT_CONTRAST {
            return bound;
        }
        let level = |byte: u8| f32::from(byte) / 255.0;
        let tint = on(Paint::from(Name::Page).under(Name::Red, 0.14), Name::Page);
        let mut best = (f32::INFINITY, bound);
        for r in (150..=u8::MAX).step_by(5) {
            for b in (0..=r / 2).step_by(5) {
                let (low, high) = reds_green(self.get(Name::Red), b);
                for g in (low..=high).step_by(5) {
                    let moved = bound.with(Name::Red, Rgba::new(level(r), level(g), level(b), 1.0));
                    if moved.contrast(&red, Rounding::Never) < TEXT_CONTRAST {
                        continue;
                    }
                    let tinted = moved.contrast(&tint, Rounding::Never);
                    if tinted < best.0 {
                        best = (tinted, moved);
                    }
                }
            }
        }
        best.1
    }
}

/// The green a red may have beside `blue` to keep the hue of the theme's `own`: with more it is
/// orange, with less pink.
fn reds_green(own: Rgba, blue: u8) -> (u8, u8) {
    let byte = |channel: f32| i16::from((channel * 255.0).round() as u8);
    let usual = i16::from(blue) + byte(own.g) - byte(own.b);
    let clamp = |green: i16| u8::try_from(green.clamp(0, 255)).unwrap_or(u8::MAX);
    (clamp(usual - 24), clamp(usual + 24))
}

/// The lightest grey a calm red may be mixed from: with more it would no longer be red.
const CALMEST: u8 = 96;

/// What an 8-bit step of a dark surface leaves of the contrast of the text on it.
const MAIN_TEXT_STEP: f32 = 0.988;

/// After how many steps that change nothing [`PanelColours::joined`] has what there is.
const IDLE_TRIES: usize = 1_500;

/// Numbers that look random and are the same every time (xorshift).
struct Dice(u32);

impl Dice {
    fn below(&mut self, end: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        self.0 as usize % end.max(1)
    }

    /// One of the places that are short.
    fn pick_short(&mut self, short: &[f32]) -> Option<usize> {
        let places: Vec<_> = (0..short.len())
            .filter(|index| short[*index] > 0.0)
            .collect();
        (!places.is_empty()).then(|| places[self.below(places.len())])
    }
}

/// The light of a colour as contrast counts it.
fn light(colour: Rgba) -> f32 {
    contrast_unrounded(colour, Rgba::new(0.0, 0.0, 0.0, 1.0))
}

/// White for a colour that is lighter than its `ground`, else black.
fn end_of(colour: Rgba, ground: Rgba) -> Rgba {
    let end = if is_lighter(colour, ground) { 1.0 } else { 0.0 };
    Rgba::new(end, end, end, colour.a)
}

fn is_lighter(colour: Rgba, than: Rgba) -> bool {
    let black = Rgba::new(0.0, 0.0, 0.0, 1.0);
    contrast(composite_over(colour, than), black) >= contrast(than, black)
}

/// Every ground a text or a glyph can have on the page: the page, a hovered and a chosen row, in
/// the wash of white or black (API, MCP, Pull requests) and in that of the text colour (Linked
/// items), and in such a row the button under the pointer.
fn rows(dark: bool) -> Vec<Paint> {
    let page = || Paint::from(Name::Page);
    let (washes, row, chosen): (&[f32], _, _) = if dark {
        (&[0.05, 0.075], 0.05, 0.075)
    } else {
        (&[0.03, 0.05, 0.06, 0.09], 0.03, 0.05)
    };
    let mut rows = vec![page()];
    rows.extend(washes.iter().map(|share| page().under(Name::Wash, *share)));
    rows.extend([row, chosen].map(|share| page().under(Name::Text, share)));
    rows.push(page().under(Name::Highlight, 1.0));
    rows.push(page().under(Name::Wash, row).under(Name::Wash, chosen));
    rows.push(page().under(Name::Text, row).under(Name::Text, chosen));
    rows.push(page().under(Name::Text, row).under(Name::Highlight, 1.0));
    rows
}

/// A line of a share of `colour` around a box: against the `fill` inside, which CSS also paints
/// under the line, and against what is `around` the box.
fn edge(colour: impl Into<Paint>, share: f32, fill: &Paint, around: &[Paint]) -> Vec<Use> {
    let line = fill.clone().under(colour, share);
    std::iter::once(fill)
        .chain(around)
        .map(|ground| on(line.clone(), ground.clone()))
        .collect()
}

/// The page, and a row of Linked items under the pointer: what a pill stands on.
fn under_pill(dark: bool) -> [Paint; 2] {
    let page = Paint::from(Name::Page);
    let row = page
        .clone()
        .under(Name::Text, if dark { 0.05 } else { 0.03 });
    [page, row]
}

/// The notices of Linked items and of Pull requests, with a button in them: `ink` is its text or
/// its icon, and main text also stands on it under the pointer.
fn on_notices(ink: Name, status: Name, dark: bool) -> Vec<Use> {
    let row = if dark { 0.05 } else { 0.03 };
    let shares: &[f32] = match status {
        Name::Red => &[0.14, 0.08],
        _ => &[0.08],
    };
    let mut places = Vec::new();
    for share in shares {
        let notice = Paint::from(Name::Page).under(status, *share);
        places.push(on(ink, notice.clone()));
        if ink == Name::Text {
            places.push(on(ink, notice.clone().under(Name::Wash, row)));
            places.push(on(ink, notice.under(Name::Highlight, 1.0)));
        }
    }
    places
}

/// Where the panels paint with `name`. Text that a stylesheet mixes from two colours is with the
/// one that gives it its hue.
fn uses(name: Name, dark: bool) -> Vec<Use> {
    let page = || Paint::from(Name::Page);
    let dialog = || Paint::from(Name::Popover);
    let behind_scrim = || match dark {
        true => page().under(Name::Shade, 0.5),
        false => page().under(Name::Shade, 0.2),
    };
    let on_rows = || rows(dark).into_iter().map(|row| on(name, row));
    let readable = |mut places: Vec<Use>| {
        // The first is the page.
        if let Some(place) = places.first_mut() {
            place.at_least = TEXT_CONTRAST;
        }
        places
    };
    // On a tint of its own (`tone-pill`, the API panel's status).
    let own_pill = |ink: Paint| on(ink.clone(), page().under(ink, 0.12));
    match name {
        Name::Text => {
            let mut places: Vec<_> = on_rows().collect();
            // A control under the pointer.
            for share in [0.88, 0.94] {
                places.push(on(name, Paint::from(Name::Raised).mixed(share, name)));
            }
            places.push(on(name, Name::Control));
            // Menus of Pull requests and MCP, and there under the pointer.
            places.push(on(name, dialog()));
            places.push(on(
                name,
                dialog().under(Name::Wash, if dark { 0.05 } else { 0.06 }),
            ));
            // The line under a chosen tab, and in the API panel the one between two parts.
            places.push(on(page().under(name, 0.8), Name::Page));
            let line = page().mixed(if dark { 0.91 } else { 0.925 }, name);
            places.push(on(line, Name::Page));
            // The count of a reaction the user added.
            for ground in [Name::Page, Name::Raised] {
                places.push(on(name, Paint::from(ground).under(Name::Blue, 0.14)));
            }
            places.extend(on_notices(name, Name::Red, dark));
            places.extend(on_notices(name, Name::Amber, dark));
            readable(places)
        }
        Name::Muted => {
            let mut places: Vec<_> = on_rows().collect();
            for ground in under_pill(dark) {
                places.push(on(name, ground.under(Name::Text, 0.07)));
            }
            places.push(on(name, Name::Control));
            places.push(on(name, dialog()));
            places.push(on(name, dialog().under(Name::Highlight, 1.0)));
            places.extend(on_notices(name, Name::Red, dark));
            places.extend(on_notices(name, Name::Amber, dark));
            // Placeholders and what is switched off.
            for share in [0.7, 0.75] {
                places.push(on(page().under(name, share), Name::Page));
            }
            // Scrollbars, and the focus line in a chosen reaction.
            for share in [0.26, 0.46] {
                places.push(on(page().under(name, share), Name::Page));
            }
            places.push(on(name, page().under(Name::Blue, 0.14)));
            // The focus line of a menu's item that asks again.
            places.push(on(name, dialog().under(Name::Red, 0.14)));
            // MCP dims it in dark, and mixes the text of a neutral pill from that.
            let dim = if dark {
                Paint::from(name).mixed(0.92, Name::Page)
            } else {
                name.into()
            };
            places.extend(rows(dark).into_iter().map(|row| on(dim.clone(), row)));
            places.push(on(page().under(dim.clone(), 0.7), Name::Page));
            places.push(own_pill(dim.mixed(0.7, Name::Text)));
            readable(places)
        }
        // Also the number of deleted lines, so it is text.
        Name::Red => {
            let mut places: Vec<_> = on_rows().collect();
            places.push(on(name, Name::Control));
            readable(places)
        }
        Name::Green => on_rows().collect(),
        Name::Amber => {
            let mut places: Vec<_> = on_rows().collect();
            // The outline of a warning's button, also under the pointer.
            let hovered = page().under(Name::Wash, if dark { 0.05 } else { 0.03 });
            for fill in [Paint::from(Name::Raised), hovered, page()] {
                places.extend(edge(name, 0.45, &fill, &[page()]));
            }
            // In dark, the API panel's notices.
            if dark {
                places.push(on(name, page().under(name, 0.12)));
            }
            places
        }
        Name::Blue => {
            let mut places: Vec<_> = on_rows().collect();
            // The outline of a reaction the user added, on the page and in a thread's box.
            for ground in [page(), Name::Raised.into()] {
                let fill = ground.clone().under(name, 0.14);
                places.extend(edge(name, 0.55, &fill, std::slice::from_ref(&ground)));
                // Under the pointer it has the wash of a row for a fill.
                let hovered = ground
                    .clone()
                    .under(Name::Wash, if dark { 0.05 } else { 0.03 });
                places.extend(edge(name, 0.55, &hovered, &[ground]));
            }
            places
        }
        Name::RedText | Name::GreenText | Name::AmberText | Name::BlueText => {
            let mut places: Vec<_> = on_rows().collect();
            for (status, _) in STATUSES.into_iter().filter(|(_, text)| *text == name) {
                for ground in under_pill(dark) {
                    places.push(on(name, ground.under(status, 0.14)));
                }
                places.push(on(name, dialog()));
                // The notices of Pull requests.
                places.push(on(name, page().under(status, 0.08)));
            }
            if name != Name::BlueText {
                places.push(own_pill(Paint::from(name).mixed(0.85, Name::Text)));
            }
            if name == Name::RedText {
                places.push(on(name, Name::Control));
                places.push(on(name, dialog().under(Name::Red, 0.14)));
                places.push(on(name, dialog().under(Name::Highlight, 1.0)));
                // Around an argument that is not valid.
                places.extend(edge(name, 0.6, &Name::Raised.into(), &[page()]));
            }
            if name == Name::AmberText {
                places.push(on(page().under(name, 0.4), Name::Page));
                if !dark {
                    let notice = Paint::from(name).mixed(0.85, Name::Text);
                    places.push(on(notice, page().under(Name::Amber, 0.12)));
                }
            }
            readable(places)
        }
        // The focus line is inside the button: muted in Pull requests, dimmed from that in MCP, and
        // 70% of the ring in Linked items. The button moves with it, as far as its text can.
        Name::Primary => {
            let dim = if dark {
                Paint::from(Name::Muted).mixed(0.92, Name::Page)
            } else {
                Name::Muted.into()
            };
            let hovered = Paint::from(Name::Text).under(name, 0.88);
            let faded = page().under(name, 0.9);
            let mut places = vec![
                on(Name::Muted, name),
                on(Name::Muted, hovered),
                on(dim.clone(), name),
                on(dim, Paint::from(name).mixed(0.88, Name::Text)),
            ];
            for fill in [name.into(), faded, dialog().under(name, 0.9)] {
                places.push(on(fill.clone().under(Name::Ring, 0.7), fill));
            }
            places.extend(uses(Name::PrimaryText, dark));
            places
        }
        // What lies on it is with the rest; the surface itself moves with the lines on it and
        // around it: of its own edge, of a button under the pointer, and of a tooltip.
        Name::Popover => {
            vec![
                on(dialog().under(Name::Text, 0.08), Name::Page),
                // A dialog's, over the page behind its scrim: black, 50% in dark and 20% in light.
                on(dialog().under(Name::Text, 0.08), behind_scrim()),
                on(Name::ButtonLine, dialog().under(Name::Highlight, 1.0)),
                on(Name::ButtonLine, dialog()),
                on(Name::Border, dialog()),
            ]
        }
        Name::PopoverText => vec![
            on(name, dialog()),
            on(name, dialog().under(Name::Highlight, 1.0)),
            on(
                name,
                dialog().under(Name::Wash, if dark { 0.05 } else { 0.06 }),
            ),
        ],
        Name::PrimaryText => {
            let button = || Paint::from(Name::Primary);
            vec![
                on(name, button()),
                on(name, button().mixed(0.88, Name::Text)),
                on(name, Paint::from(Name::Text).under(Name::Primary, 0.88)),
                on(name, page().under(Name::Primary, 0.9)),
                on(name, dialog().under(Name::Primary, 0.9)),
            ]
        }
        // Around a row, a field or a button; in Linked items 70% of it, inside the button.
        Name::Ring => {
            let mut places: Vec<_> = on_rows().collect();
            let notice = page().under(Name::Red, 0.14);
            let mut focused = rows(dark);
            focused.extend([
                Name::Control.into(),
                dialog(),
                dialog().under(Name::Highlight, 1.0),
                notice.clone(),
                notice.under(Name::Highlight, 1.0),
            ]);
            for ground in focused {
                places.push(on(ground.clone().under(name, 0.7), ground));
            }
            places
        }
        // Around the box of a change breakdown, in a row or under the pointer there.
        Name::Divider => {
            let mut places = vec![on(name, Name::Page)];
            places.extend(edge(name, 1.0, &Name::Control.into(), &under_pill(dark)));
            places
        }
        // Around a toolbar's and a dialog's buttons, which lose their fill under the pointer.
        Name::ButtonLine => {
            let mut places = vec![on(name, Name::Page), on(name, dialog())];
            places.extend(edge(name, 1.0, &Name::Control.into(), &under_pill(dark)));
            places.push(on(name, page().under(Name::Highlight, 1.0)));
            places
        }
        // It has to show, and the line around it against it.
        Name::Highlight => [page(), dialog()]
            .into_iter()
            .flat_map(|ground| {
                let shown = ground.clone().under(name, 1.0);
                [on(shown.clone(), ground), on(Name::ButtonLine, shown)]
            })
            .collect(),
        Name::Border if !dark => {
            let line = page().under(name, 0.8);
            vec![
                on(name, Name::Page),
                on(line, Name::Page),
                on(name, dialog()),
            ]
        }
        // `Control` is a fill, and in dark the line between the parts of MCP.
        Name::Border => vec![on(name, Name::Page), on(name, dialog())],
        Name::Control | Name::MutedFill => vec![on(name, Name::Page)],
        Name::Page | Name::Wash | Name::Shade | Name::Raised => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every bundled theme, as it is and with Reduce Transparency.
    fn every_look() -> Vec<(String, Tokens)> {
        let mut looks = Vec::new();
        for theme in conn_theme::builtin_themes() {
            let tokens = Tokens::derive(&theme);
            looks.push((theme.id.clone(), tokens.clone()));
            looks.push((format!("{} reduced", theme.id), opaque(tokens)));
        }
        looks
    }

    /// What Reduce Transparency makes of a theme.
    fn opaque(mut tokens: Tokens) -> Tokens {
        tokens.shell_fill = tokens.shell_fill.with_alpha(1.0);
        tokens.shell_inner_fill = tokens.shell_card;
        tokens
    }

    impl PanelColours {
        /// Whether a place holds with its ground one 8-bit step a channel away: colours are sent in
        /// those, and the brief asks for the card's own colour within one of them too.
        fn within_a_step(&self, sent: &Self, place: &Use, wanted: &Wanted) -> bool {
            let (ink, ground) = sent.shown(place);
            let by = if is_lighter(ink, ground) { -1.0 } else { 1.0 } / 255.0;
            let step = |c: f32| (c + by).clamp(0.0, 1.0);
            let ground = Rgba::new(step(ground.r), step(ground.g), step(ground.b), 1.0);
            contrast_unrounded(ink, ground) >= wanted[0] && contrast(ink, ground) >= wanted[1]
        }

        /// Whether a primary button that is lighter by `share`, for the line inside it, has its text
        /// below 4.5:1.
        fn button_text_would_fade(&self, sent: &Self, share: f32) -> bool {
            let text = sent.contrast(&on(Name::PrimaryText, Name::Primary), Rounding::Never);
            self.has_text_at_the_end(Name::Primary) && text / share < TEXT_CONTRAST
        }
    }

    /// In every place, of every theme, with and without Reduce Transparency: what is sent has no
    /// less contrast than the theme's own colours had, and text on the page at least 4.5:1.
    ///
    /// Main text alone may have less, and only by calculation: where nothing is new but the card's
    /// colour, even white has less. In a theme where that is so on the page itself (the owner chose
    /// white there), main text on other surfaces may lose the same share, so that lines need not.
    #[test]
    fn panel_colours_keep_their_contrast_in_every_place_of_every_theme() {
        let mut lost = Vec::new();
        let mut places = 0;
        for (id, tokens) in every_look() {
            let own = PanelColours::designed(&tokens);
            let sent = PanelColours::on_card(&tokens);
            for name in MOVING {
                let wanted = own.reachable(&sent, own.wanted(uses(name, own.dark)));
                for (place, wanted) in wanted {
                    places += 1;
                    if own.shortfall(&sent, &place, &wanted) <= 0.0 {
                        continue;
                    }
                    let was = own.contrast(&place, Rounding::Nearest);
                    let is = sent.contrast(&place, Rounding::Nearest);
                    let at = format!(
                        "{id} {name:?}: {:?} on {:?}: {was:.4} -> {is:.4}, of {:.4}",
                        place.ink, place.ground, wanted[1]
                    );
                    if own.within_a_step(&sent, &place, &wanted) {
                        println!("a step: {at}");
                    } else if name == Name::Primary && own.button_text_would_fade(&sent, was / is) {
                        println!("for its text: {at}");
                    } else {
                        lost.push(at);
                    }
                }
            }
        }
        println!("{places} places");
        assert!(lost.is_empty(), "{lost:#?}");
    }

    /// A theme whose card is its own opaque colour keeps its own colours. Red alone changes where it
    /// is too faint for text; in dark a stronger red lightens its tint, and what stands on that
    /// follows.
    #[test]
    fn panel_colours_of_an_opaque_card_only_make_red_readable() {
        let mut follow = Vec::new();
        for theme in conn_theme::builtin_themes() {
            let tokens = opaque(Tokens::derive(&theme));
            let own = PanelColours::designed(&tokens);
            let sent = PanelColours::on_card(&tokens);
            assert_eq!(sent.page(), own.page(), "{}", theme.id);
            let readable = contrast(own.destructive(), own.page()) >= TEXT_CONTRAST;
            if own.dark && !readable {
                for name in MOVING {
                    let was = contrast(own.get(name), own.page());
                    let is = contrast(sent.get(name), sent.page());
                    // The text of a primary button is not on the page.
                    let holds = is >= was || name == Name::PrimaryText;
                    assert!(holds, "{} {name:?}: {was:.3} -> {is:.3}", theme.id);
                }
                follow.push(theme.id);
                continue;
            }
            for name in MOVING {
                // The ring is also on that red, in a focused button of a notice, and then on the
                // primary button, which its text is on.
                let follows = [Name::Red, Name::Ring, Name::Primary, Name::PrimaryText];
                if readable || !follows.contains(&name) {
                    assert_eq!(sent.get(name), own.get(name), "{} {name:?}", theme.id);
                }
            }
        }
        assert_eq!(
            follow,
            [
                "chat-dark",
                "grove-dark",
                "ocean-dark",
                "ember-dark",
                "iris-dark"
            ]
        );
    }

    /// Conn Light's card is `shell_card` too: all that changes is the red of deleted lines, which
    /// stays a red, and by a step the ring that is also drawn on its tint.
    #[test]
    fn panel_colours_of_conn_light_change_only_red_and_its_ring() {
        let theme = conn_theme::theme_by_id("conn-light").expect("a built-in theme");
        let tokens = Tokens::derive(&theme);
        let own = PanelColours::designed(&tokens);
        let sent = PanelColours::on_card(&tokens);
        let back = sent
            .with(Name::Red, own.destructive())
            .with(Name::Ring, own.ring());
        assert_eq!(back, own);
        assert!(contrast(sent.destructive(), sent.page()) >= TEXT_CONTRAST);
        for (now, was) in [
            (sent.ring().r, own.ring().r),
            (sent.ring().g, own.ring().g),
            (sent.ring().b, own.ring().b),
        ] {
            assert!((now - was).abs() <= 3.0 / 255.0, "{now} for {was}");
        }
    }

    /// The red that is sent is still the theme's red: at least half as far from grey.
    #[test]
    fn panel_colours_keep_red_red() {
        let vivid = |c: Rgba| c.r.max(c.g).max(c.b) - c.r.min(c.g).min(c.b);
        for (id, tokens) in every_look() {
            let red = PanelColours::on_card(&tokens).destructive();
            let share = vivid(red) / vivid(tokens.destructive);
            assert!(share >= 0.5, "{id}: {share:.2}");
        }
    }
}
