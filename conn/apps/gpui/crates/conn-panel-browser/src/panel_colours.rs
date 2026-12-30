//! The colours a web panel gets for the page it stands on.
//!
//! The page is what the card beside it really shows. The theme mixes its colours for the opaque
//! `shell_card`, so on that page they would have less contrast. [`PanelColours::on_card`] moves
//! each of them just far enough to have, in every place the panels use it, the contrast it had.
//!
//! The places are in [`uses`], from the panels' own styles (`panels/*/src`): text and glyphs stand
//! on rows, pills, buttons and menus too, and the fills of those are mixed from the same colours.
//! So a colour is judged with all the others as they are sent. A panel that lays text on a new
//! mix of the host's colours gets a line there.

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
    /// The box that stands out from the page: `--shell-field` in dark, `--card` in light.
    Raised,
    Popover,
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
    Control,
    MutedFill,
}

const COUNT: usize = Name::MutedFill as usize + 1;

/// The colours that move, in the order they are chosen: a fill before what stands on it.
const MOVING: [Name; 17] = [
    Name::Text,
    Name::Red,
    Name::Green,
    Name::Amber,
    Name::Blue,
    Name::Muted,
    Name::RedText,
    Name::GreenText,
    Name::AmberText,
    Name::BlueText,
    Name::Control,
    Name::Border,
    Name::Ring,
    Name::Primary,
    Name::PrimaryText,
    Name::Divider,
    Name::MutedFill,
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

impl Paint {
    /// This with a share of `top` laid over it.
    fn under(self, top: impl Into<Self>, share: f32) -> Self {
        Self::Over(Box::new(top.into()), share, Box::new(self))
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

/// How a screen can get to its 8-bit steps. Under a faint tint one step is a hundredth of the
/// contrast, so a place has to hold in each.
#[derive(Clone, Copy, Debug)]
enum Rounding {
    Never,
    Nearest,
    HalfDown,
    HalfUp,
    EachLayer,
}

const ROUNDINGS: [Rounding; 5] = [
    Rounding::Never,
    Rounding::Nearest,
    Rounding::HalfDown,
    Rounding::HalfUp,
    Rounding::EachLayer,
];

/// What a place needs in each of [`ROUNDINGS`].
type Wanted = [f32; ROUNDINGS.len()];

/// Tips a half of a step to one side.
const TIE: f32 = 0.02 / 255.0;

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
        own
    }

    /// The colours for a panel beside a card.
    pub(crate) fn on_card(tokens: &Tokens) -> Self {
        let own = Self::designed(tokens);
        let mut sent = own;
        sent.set(Name::Page, card_solid_fill(tokens));
        let mut chosen = Vec::new();
        chosen.extend(own.calm_red(sent).map(|red| (Name::Red, red)));
        sent = own.fitted(sent, &chosen);
        // Text that is white already cannot make up for a fill that got lighter. The fill can,
        // where another shade of it serves both. What else stands on that fill is fitted to it.
        let count = |ground: Name| on(Name::Text, Paint::from(ground).under(Name::Blue, 0.14));
        for (fill, over) in [
            (Name::Blue, vec![count(Name::Page), count(Name::Raised)]),
            (Name::Control, vec![on(Name::Text, Name::Control)]),
            (Name::Amber, on_notices(Name::Text, Name::Amber, own.dark)),
        ] {
            let shaded = own.shaded(sent, fill, &over);
            if shaded != sent {
                chosen.push((fill, shaded.get(fill)));
                sent = shaded;
            }
        }
        sent = own.fitted(sent, &chosen);
        own.under_primary_text(sent)
    }

    /// `sent` with every colour but the `chosen` ones moved as far as its places need. A fill
    /// lightens with the text it is mixed from, so what stands on it is moved again, until all fit.
    fn fitted(&self, mut sent: Self, chosen: &[(Name, Rgba)]) -> Self {
        for _ in 0..4 {
            let last = sent;
            for name in MOVING {
                sent = match chosen.iter().find(|(fill, _)| *fill == name) {
                    Some((_, colour)) => sent.with(name, *colour),
                    None => self.kept(sent, name),
                };
            }
            if sent == last {
                break;
            }
        }
        sent
    }

    pub(crate) fn page(&self) -> Rgba {
        self.get(Name::Page)
    }
    pub(crate) fn foreground(&self) -> Rgba {
        self.get(Name::Text)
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

    fn with(mut self, name: Name, colour: Rgba) -> Self {
        self.set(name, colour);
        self
    }

    fn paint(&self, paint: &Paint, rounding: Rounding) -> Rgba {
        let painted = match paint {
            Paint::Plain(name) => self.get(*name),
            Paint::Over(top, share, under) => {
                let top = self.paint(top, rounding);
                composite_over(top.with_alpha(top.a * share), self.paint(under, rounding))
            }
            Paint::Mix(first, share, second) => color_mix_oklab(
                self.paint(first, rounding),
                *share,
                self.paint(second, rounding),
            ),
        };
        match rounding {
            Rounding::EachLayer => stepped(painted),
            _ => painted,
        }
    }

    fn contrast(&self, place: &Use, rounding: Rounding) -> f32 {
        let ground = composite_over(self.paint(&place.ground, rounding), self.page());
        let ink = composite_over(self.paint(&place.ink, rounding), ground);
        let nudged = |by: f32| {
            let nudge = |c: Rgba| Rgba::new(c.r + by, c.g + by, c.b + by, 1.0);
            contrast(nudge(ink), nudge(ground))
        };
        match rounding {
            Rounding::Never => contrast_unrounded(ink, ground),
            Rounding::HalfDown => nudged(-TIE),
            Rounding::HalfUp => nudged(TIE),
            Rounding::Nearest | Rounding::EachLayer => contrast(ink, ground),
        }
    }

    #[cfg(test)]
    /// The least of what `sent` has in a place over what these colours have there, or over what the
    /// place needs: 1 or more where it holds.
    fn kept_share(&self, sent: &Self, place: &Use) -> f32 {
        ROUNDINGS
            .into_iter()
            .map(|rounding| {
                let wanted = self.contrast(place, rounding).max(place.at_least);
                sent.contrast(place, rounding) / wanted
            })
            .fold(f32::INFINITY, f32::min)
    }

    /// Whether `sent` has in every one of `places` the contrast these colours have there.
    fn held_by(&self, sent: &Self, places: &[(Use, Wanted)]) -> bool {
        places.iter().all(|(place, wanted)| {
            ROUNDINGS
                .into_iter()
                .zip(wanted)
                .all(|(rounding, wanted)| sent.contrast(place, rounding) >= *wanted)
        })
    }

    fn wanted(&self, places: Vec<Use>) -> Vec<(Use, Wanted)> {
        places
            .into_iter()
            .map(|place| {
                let wanted =
                    ROUNDINGS.map(|rounding| self.contrast(&place, rounding).max(place.at_least));
                (place, wanted)
            })
            .collect()
    }

    /// Whether a line hardly showed in the theme's own colours: a button does not move for that.
    fn is_faint(&self, place: &Use) -> bool {
        self.contrast(place, Rounding::Never) < 1.5
    }

    /// `sent` with `name` moved from its own colour towards white, or black where it is the darker
    /// one, as far as its places need, or all the way.
    fn kept(&self, sent: Self, name: Name) -> Self {
        let mut places = self.wanted(uses(name, self.dark));
        if name == Name::Primary {
            places.retain(|(place, _)| !self.is_faint(place));
        }
        let own = self.get(name);
        let ground = self.get(match name {
            Name::PrimaryText => Name::Primary,
            _ => Name::Page,
        });
        let away = if is_lighter(own, ground) { 1.0 } else { 0.0 };
        let end = Rgba::new(away, away, away, own.a);
        (0..=u8::MAX)
            .map(|step| match step {
                0 => sent.with(name, own),
                _ => sent.with(name, color_mix_oklab(end, f32::from(step) / 255.0, own)),
            })
            .find(|moved| self.held_by(moved, &places))
            .unwrap_or_else(|| match name {
                // Its text cannot follow it any further.
                Name::Primary => sent.with(name, own),
                _ => sent.with(name, end),
            })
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

    /// `sent` with the fill `name` in a greener shade, if one keeps both its own places and what
    /// stands `over` it. Green gives a small mark the most light for what it adds to a tint. As it
    /// was where there is none.
    fn shaded(&self, sent: Self, name: Name, over: &[Use]) -> Self {
        let over = self.wanted(over.to_vec());
        if self.held_by(&sent, &over) {
            return sent;
        }
        let places = self.wanted(uses(name, self.dark));
        let [red, green, blue] = [sent.get(name).r, sent.get(name).g, sent.get(name).b];
        let step = |count: u8| f32::from(count) / 255.0;
        let most_red = ((red * 255.0).round() as u8).min(RED_SPAN);
        for less_red in 0..=most_red {
            for less_blue in [0, 1, 2, 12, 24, 48] {
                let greener = |more: u8| {
                    let green = green + step(more) - step(GREEN_BACK);
                    let shade = Rgba::new(
                        red - step(less_red),
                        green.clamp(0.0, 1.0),
                        (blue - step(less_blue)).max(0.0),
                        1.0,
                    );
                    sent.with(name, shade)
                };
                // The more green, the more contrast: the least that serves its own places.
                let (mut low, mut high) = (0, GREEN_SPAN);
                while low < high {
                    let middle = low.midpoint(high);
                    if self.held_by(&greener(middle), &places) {
                        high = middle;
                    } else {
                        low = middle + 1;
                    }
                }
                let shade = greener(low);
                if self.held_by(&shade, &over) && self.held_by(&shade, &places) {
                    return shade;
                }
            }
        }
        sent
    }

    /// A hovered primary button is mixed with the text colour. Where its own text is white or black
    /// already, the button moves away from that instead.
    fn under_primary_text(&self, sent: Self) -> Self {
        let places = self.wanted(uses(Name::PrimaryText, self.dark));
        if self.held_by(&sent, &places) {
            return sent;
        }
        let own = self.get(Name::Primary);
        let away = if is_lighter(self.get(Name::PrimaryText), own) {
            0.0
        } else {
            1.0
        };
        let end = Rgba::new(away, away, away, own.a);
        (1..=u8::MAX)
            .map(|step| color_mix_oklab(end, f32::from(step) / 255.0, own))
            .map(|moved| sent.with(Name::Primary, moved))
            .find(|moved| self.held_by(moved, &places))
            .unwrap_or(sent)
    }
}

/// The lightest grey a calm red may be mixed from: with more it would no longer be red.
const CALMEST: u8 = 96;

/// How much less red a shade may have, and how far it may go below the green it had and from there
/// up.
const RED_SPAN: u8 = 56;
const GREEN_BACK: u8 = 8;
const GREEN_SPAN: u8 = 56;

fn is_lighter(colour: Rgba, than: Rgba) -> bool {
    let black = Rgba::new(0.0, 0.0, 0.0, 1.0);
    contrast(composite_over(colour, than), black) >= contrast(than, black)
}

/// Every ground a text or a glyph can have on the page: the page, a hovered and a chosen row, in
/// the wash of white or black (API, MCP, Pull requests) and in that of the text colour (Linked
/// items), and in such a row the button under the pointer.
fn rows(dark: bool) -> Vec<Paint> {
    let page = || Paint::from(Name::Page);
    let (washes, texts, row, chosen, button): (&[f32], &[f32], _, _, _) = if dark {
        (&[0.05, 0.075], &[0.05, 0.075, 0.08], 0.05, 0.075, 0.08)
    } else {
        (
            &[0.03, 0.05, 0.06, 0.09],
            &[0.03, 0.05, 0.06],
            0.03,
            0.05,
            0.06,
        )
    };
    let mut rows = vec![page()];
    rows.extend(washes.iter().map(|share| page().under(Name::Wash, *share)));
    rows.extend(texts.iter().map(|share| page().under(Name::Text, *share)));
    rows.push(page().under(Name::Wash, row).under(Name::Wash, chosen));
    rows.push(page().under(Name::Text, row).under(Name::Text, chosen));
    rows.push(page().under(Name::Text, row).under(Name::Text, button));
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
    let (row, highlight) = if dark { (0.05, 0.08) } else { (0.03, 0.06) };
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
            places.push(on(ink, notice.under(Name::Text, highlight)));
        }
    }
    places
}

/// Where the panels paint with `name`. Text that a stylesheet mixes from two colours is with the
/// one that gives it its hue.
fn uses(name: Name, dark: bool) -> Vec<Use> {
    let page = || Paint::from(Name::Page);
    let highlight = if dark { 0.08 } else { 0.06 };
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
            let menu = Paint::from(Name::Popover).under(Name::Text, highlight);
            places.push(on(name, menu));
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
                // The notices of Pull requests.
                places.push(on(name, page().under(status, 0.08)));
            }
            if name != Name::BlueText {
                places.push(own_pill(Paint::from(name).mixed(0.85, Name::Text)));
            }
            if name == Name::RedText {
                places.push(on(name, Name::Control));
                let menu = || Paint::from(Name::Popover);
                places.push(on(name, menu().under(Name::Red, 0.14)));
                places.push(on(name, menu().under(Name::Text, highlight)));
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
            for fill in [name.into(), faded] {
                places.push(on(fill.clone().under(Name::Ring, 0.7), fill));
            }
            places.extend(uses(Name::PrimaryText, dark));
            places
        }
        Name::PrimaryText => {
            let button = || Paint::from(Name::Primary);
            vec![
                on(name, button()),
                on(name, button().mixed(0.88, Name::Text)),
                on(name, Paint::from(Name::Text).under(Name::Primary, 0.88)),
                on(name, page().under(Name::Primary, 0.9)),
            ]
        }
        // Around a row, a field or a button; in Linked items 70% of it, inside the button.
        Name::Ring => {
            let mut places: Vec<_> = on_rows().collect();
            let notice = page().under(Name::Red, 0.14);
            let mut focused = rows(dark);
            focused.extend([
                Name::Control.into(),
                notice.clone(),
                notice.under(Name::Text, highlight),
            ]);
            for ground in focused {
                places.push(on(ground.clone().under(name, 0.7), ground));
            }
            places
        }
        Name::Divider => {
            // Around the box of a change breakdown, in a row or under the pointer there. Linked
            // items mixes the line of its buttons from it; those lose their fill to a highlight.
            let line = Paint::from(name).mixed(if dark { 0.921_35 } else { 0.933_33 }, Name::Text);
            let fill = Paint::from(Name::Control);
            let mut places = vec![on(name, Name::Page)];
            places.extend(edge(name, 1.0, &fill, &under_pill(dark)));
            places.extend(edge(line.clone(), 1.0, &fill, &under_pill(dark)));
            places.push(on(line, page().under(Name::Text, highlight)));
            places
        }
        Name::Border if !dark => {
            let line = page().under(name, 0.8);
            vec![on(name, Name::Page), on(line, Name::Page)]
        }
        // `Control` is a fill, and in dark the line between the parts of MCP.
        Name::Border | Name::Control | Name::MutedFill => vec![on(name, Name::Page)],
        Name::Page | Name::Wash | Name::Raised | Name::Popover => Vec::new(),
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

    /// In every place, of every theme: what is sent has no less contrast than the theme's own
    /// colours had, and text on the page at least 4.5:1. Main text that is white already is the
    /// one exception, and only where no other shade of what is under it could help.
    #[test]
    fn panel_colours_keep_their_contrast_in_every_place_of_every_theme() {
        let mut lost = Vec::new();
        let mut white = std::collections::BTreeMap::<String, usize>::new();
        let mut places = 0;
        let mut faint = std::collections::BTreeMap::<String, usize>::new();
        for (id, tokens) in every_look() {
            let own = PanelColours::designed(&tokens);
            let sent = PanelColours::on_card(&tokens);
            for name in MOVING {
                for place in uses(name, own.dark) {
                    places += 1;
                    if own.kept_share(&sent, &place) >= 1.0 {
                        continue;
                    }
                    let was = own.contrast(&place, Rounding::HalfUp);
                    let is = sent.contrast(&place, Rounding::HalfUp);
                    let at = format!("{id} {name:?}: {:?} on {:?}", place.ink, place.ground);
                    if name == Name::Text && own.dark {
                        let end = Rgba::new(1.0, 1.0, 1.0, 1.0);
                        assert_eq!(sent.foreground(), end, "{at}: {was:.3} -> {is:.3}");
                        let decided = ["dark-mono", "dark-ocean", "iris-dark"];
                        // A notice's red and amber are text themselves, so they cannot give way.
                        let on_notice = [Name::Red, Name::Amber]
                            .into_iter()
                            .any(|name| place.ground.is_mixed_from(name));
                        assert!(
                            decided.contains(&id.as_str())
                                || on_notice
                                || rows(own.dark).contains(&place.ground),
                            "{at}: {was:.3} -> {is:.3}"
                        );
                        println!("white: {at}: {was:.3} -> {is:.3}");
                        *white.entry(id.clone()).or_default() += 1;
                    } else if name == Name::Primary && own.is_faint(&place) {
                        println!("faint: {at}: {was:.3} -> {is:.3}");
                        *faint.entry(id.clone()).or_default() += 1;
                    } else {
                        lost.push(format!("{at}: {was:.3} -> {is:.3}"));
                    }
                }
            }
        }
        println!("{places} places");
        assert!(lost.is_empty(), "{lost:#?}");
        // Focus lines inside a primary button of nearly their own colour.
        let faint: Vec<_> = faint.iter().map(|(id, n)| (id.as_str(), *n)).collect();
        assert_eq!(
            faint,
            [
                ("conn-dark", 1),
                ("dark-ocean", 1),
                ("ember", 5),
                ("ember-dark", 4),
                ("ember-dark reduced", 4),
                ("grove", 2),
                ("grove-dark", 2),
                ("grove-dark reduced", 2),
                ("iris", 5),
                ("iris reduced", 1),
                ("iris-dark reduced", 2),
                ("ocean", 5),
                ("ocean reduced", 1),
                ("ocean-dark", 1),
                ("ocean-dark reduced", 1)
            ]
        );
        // The owner decided for white in Dark Mono, Dark Ocean and Iris Dark. In the others it is
        // rows and notices that white cannot keep, by a little. The numbers may only go down.
        let white: Vec<_> = white.iter().map(|(id, n)| (id.as_str(), *n)).collect();
        assert_eq!(
            white,
            [
                ("chat-dark", 15),
                ("chat-dark reduced", 5),
                ("conn-dark", 1),
                ("dark-mono", 21),
                ("dark-ocean", 21),
                ("ember-dark", 9),
                ("ember-dark reduced", 3),
                ("grove-dark", 6),
                ("grove-dark reduced", 6),
                ("iris-dark", 20),
                ("ocean-dark", 17),
                ("ocean-dark reduced", 3)
            ]
        );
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
                // primary button.
                if readable || ![Name::Red, Name::Ring, Name::Primary].contains(&name) {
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
