//! Standalone host page for the Files panel's isolated Chromium surface.
//!
//! The panel draws the chart's title and zoom control natively over the page. The page reports
//! its zoom level through the surface's console prefix, and the panel drives it with [`Command`].
//!
//! Annotations: in annotation mode a click on the chart reports an [`Anchor`], a point in the
//! chart's own units with the step and lane under it. The panel asks for the comment natively
//! and saves the pin keyed to the file (`conn-file:<path>`). The page draws the file's pins at
//! their chart points in the same frame as the chart, so they stay on their spot while the
//! canvas pans and zooms.

use conn_contract::support::JsNumber;
use conn_contract::{AnnotationCapture, AnnotationRecord, AnnotationRecordSource};
use conn_state::{AnnotationQueueState, ClaimerTitles, annotation_claimer, annotation_state};
use conn_theme::{Appearance, Rgba, Tokens};
use serde_json::{Map, Value, json};
use std::path::Path;

// The shared sequence and flowchart bundle (`globalThis.OrbitSequenceDiagram`). This is a copy of
// `tools/sequence-diagram/dist/`, so `conn/` builds on its own; `node tools/sequence-diagram/build.mjs
// --check` at the repository root fails when it drifts from the sources.
const STYLE: &str = include_str!("../assets/diagram.css");
pub(crate) const RENDERER: &str = include_str!("../assets/diagram.js");

const CANVAS_STYLE: &str = include_str!("../assets/mermaid-canvas.css");
const CANVAS: &str = include_str!("../assets/mermaid-canvas.js");

/// Space that fit keeps clear around the chart. The top also clears the panel's floating row
/// of title and controls.
const FIT_TOP_PX: f32 = super::TOOLBAR_PAD_PX + super::TOOLBAR_HEIGHT_PX + super::TOOLBAR_PAD_PX;
const FIT_EDGE_PX: f32 = 12.0;

/// What the panel's title shows for a chart, read from its source as Orbit's renderer reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Chart {
    /// Orbit's chart key: `<folder>/<name>`.
    key: String,
    /// The `%% kind:` line, or the file name without one.
    pub kind: String,
    /// The `%% status:` line: `reviewed` or `draft`.
    pub status: Option<&'static str>,
    /// The `%% command:` line: the command the chart describes, such as `instance:create`.
    pub command: Option<String>,
}

impl Chart {
    pub(super) fn read(path: &str, source: &str) -> Self {
        let path = Path::new(path);
        let name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("chart");
        let family = path
            .parent()
            .and_then(Path::file_name)
            .and_then(|s| s.to_str());
        let key = family.map_or_else(|| name.to_owned(), |family| format!("{family}/{name}"));
        let kind = header(source, "kind:").unwrap_or(name).to_owned();
        Self {
            key,
            kind,
            status: status(source),
            command: header(source, "command:").map(str::to_owned),
        }
    }
}

/// The first `%% <name> <value>` comment line's value, such as `%% kind: tool.sync`.
fn header<'a>(source: &'a str, name: &str) -> Option<&'a str> {
    source.lines().find_map(|line| {
        let value = line
            .trim()
            .strip_prefix("%%")?
            .trim_start()
            .strip_prefix(name)?
            .trim();
        (!value.is_empty()).then_some(value)
    })
}

/// Orbit's `/%%\s*status:\s*(reviewed|draft)\b/`.
fn status(source: &str) -> Option<&'static str> {
    source.match_indices("%%").find_map(|(at, _)| {
        let rest = source[at + 2..].trim_start().strip_prefix("status:")?;
        let rest = rest.trim_start();
        ["reviewed", "draft"].into_iter().find(|word| {
            rest.strip_prefix(word).is_some_and(|after| {
                !after
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_alphanumeric() || c == '_')
            })
        })
    })
}

/// The Mermaid diagram types the shared renderer draws.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DiagramKind {
    /// `sequenceDiagram`, drawn as Orbit's lane chart with numbered steps.
    Sequence,
    /// `flowchart` or `graph`, with an optional direction.
    Flowchart,
}

impl DiagramKind {
    /// The kind `source` declares, as the shared renderer reads its header: the first line that
    /// is not blank or a `%%` comment. A flowchart may open with YAML front matter (`---`).
    /// Any other Mermaid diagram type is `None`.
    pub(crate) fn detect(source: &str) -> Option<Self> {
        let mut lines = source
            .split(['\n', '\r', '\u{2028}', '\u{2029}'])
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with("%%"));
        let mut header = lines.next()?;
        let front_matter = header == "---";
        if front_matter {
            lines.by_ref().find(|line| *line == "---")?;
            header = lines.next()?;
        }
        if header == "sequenceDiagram" && !front_matter {
            return Some(Self::Sequence);
        }
        let keyword = header
            .strip_prefix("flowchart")
            .or_else(|| header.strip_prefix("graph"))?;
        keyword
            .chars()
            .next()
            .is_none_or(|c| c.is_whitespace() || c == ';')
            .then_some(Self::Flowchart)
    }

    /// The name the page's mount adapter switches on.
    fn as_str(self) -> &'static str {
        match self {
            Self::Sequence => "sequence",
            Self::Flowchart => "flowchart",
        }
    }
}

/// What the page shows and reports for a Mermaid diagram type the renderer does not draw.
const UNSUPPORTED: &str = "Conn previews Mermaid sequenceDiagram and flowchart files.";

/// What the panel's zoom control asks of the page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    ZoomIn,
    ZoomOut,
    Fit,
}

impl Command {
    /// The page script for this command. The page may still be loading or may have failed to
    /// draw the chart, so a missing canvas does nothing.
    pub fn script(self) -> &'static str {
        match self {
            Self::ZoomIn => "window.__connCanvas?.zoomIn()",
            Self::ZoomOut => "window.__connCanvas?.zoomOut()",
            Self::Fit => "window.__connCanvas?.fit()",
        }
    }
}

/// The zoom level a page message reports, in whole percent. Messages are untrusted.
pub(crate) fn zoom_percent(message: &Value) -> Option<u16> {
    let percent = message.get("zoom")?.as_u64()?;
    u16::try_from(percent)
        .ok()
        .filter(|percent| (1..=10_000).contains(percent))
}

/// Longest text the panel keeps from a page message.
const MAX_TEXT: usize = 300;
/// Largest chart coordinate the panel accepts from a page message.
const MAX_COORD: f64 = 10_000_000.0;

/// A step of the chart: a message or a note, numbered from 1 as Orbit's step panel numbers it.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Step {
    pub number: usize,
    pub label: Option<String>,
    pub detail: Option<String>,
}

/// A participant's lane: its title and subtitle.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Lane {
    pub title: String,
    pub sub: Option<String>,
}

/// Where a click in annotation mode landed, as the page reports it.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Anchor {
    /// The point in the chart's own units (its SVG user space). The pin stays on it.
    pub x: f64,
    pub y: f64,
    /// Where the click was in the pane, in pixels: the comment card opens beside it.
    pub pane_x: f32,
    pub pane_y: f32,
    /// The step under the click, or the nearest one in its row.
    pub step: Option<Step>,
    /// The lane under the click.
    pub lane: Option<Lane>,
}

fn text(value: Option<&Value>) -> Option<String> {
    let text = value?
        .as_str()?
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    (!text.is_empty()).then(|| text.chars().take(MAX_TEXT).collect())
}

fn coord(value: Option<&Value>, max: f64) -> Option<f64> {
    value?.as_f64().filter(|v| v.is_finite() && v.abs() <= max)
}

impl Anchor {
    /// The anchor a page message reports (`{"annotate": {...}}`). Messages are untrusted.
    pub(super) fn from_message(message: &Value) -> Option<Self> {
        let at = message.get("annotate")?;
        let step = at.get("step").filter(|s| s.is_object()).and_then(|step| {
            let index = usize::try_from(step.get("index")?.as_u64()?).ok()?;
            (index < 100_000).then(|| Step {
                number: index + 1,
                label: text(step.get("label")),
                detail: text(step.get("detail")),
            })
        });
        let lane = at.get("lane").filter(|l| l.is_object()).and_then(|lane| {
            Some(Lane {
                title: text(lane.get("title"))?,
                sub: text(lane.get("sub")),
            })
        });
        let pane = |key| coord(at.get(key), 100_000.0).map(|v| v as f32);
        Some(Self {
            x: coord(at.get("x"), MAX_COORD)?,
            y: coord(at.get("y"), MAX_COORD)?,
            pane_x: pane("sx")?,
            pane_y: pane("sy")?,
            step,
            lane,
        })
    }

    /// What the comment card and the queue call the spot: the step, else the lane.
    pub(super) fn element(&self) -> String {
        match (&self.step, &self.lane) {
            (Some(step), _) => match &step.label {
                Some(label) => format!("Step {} · {label}", step.number),
                None => format!("Step {}", step.number),
            },
            (None, Some(lane)) => format!("{} lane", lane.title),
            (None, None) => "Diagram canvas".to_owned(),
        }
    }
}

/// Where the page's annotation pin moved to in the pane (`{"draftAt": [x, y]}`), or `None`
/// when the message is about something else. `Some(None)`: the pin is out of view.
pub(super) fn draft_position(message: &Value) -> Option<Option<(f32, f32)>> {
    let at = message.get("draftAt")?;
    let point = at.as_array().and_then(|xy| match xy.as_slice() {
        [x, y] => Some((
            coord(Some(x), 100_000.0)? as f32,
            coord(Some(y), 100_000.0)? as f32,
        )),
        _ => None,
    });
    Some(point)
}

/// The 1-based line of step `number`, and its text, counted as Orbit's renderer makes steps:
/// every message and `Note over` line after `sequenceDiagram` is the next step.
pub(super) fn step_line(source: &str, number: usize) -> Option<(usize, &str)> {
    let mut started = false;
    let mut steps = 0;
    for (index, raw) in source.split('\n').enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("%%") {
            continue;
        }
        if !started {
            started = line == "sequenceDiagram";
            continue;
        }
        if line == "autonumber"
            || line == "end"
            || is_participant(line)
            || starts_word(line, &["alt", "loop", "opt", "par", "else", "and"])
        {
            continue;
        }
        if is_note(line) || is_message(line) {
            steps += 1;
            if steps == number {
                return Some((index + 1, line));
            }
        }
    }
    None
}

/// JavaScript's `\w`.
fn is_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// `^(<word>)\b`: the line starts with one of `words`, then a non-word character or its end.
fn starts_word(line: &str, words: &[&str]) -> bool {
    words.iter().any(|word| {
        line.strip_prefix(word)
            .is_some_and(|rest| !rest.starts_with(is_word))
    })
}

/// Splits off a leading run of word characters, which must not be empty.
fn word(text: &str) -> Option<(&str, &str)> {
    let end = text.find(|c| !is_word(c)).unwrap_or(text.len());
    (end > 0).then(|| text.split_at(end))
}

/// `^participant\s+(\w+)(?:\s+as\s+(.+))?$`.
fn is_participant(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("participant") else {
        return false;
    };
    let trimmed = rest.trim_start();
    if trimmed.len() == rest.len() {
        return false;
    }
    let Some((_, rest)) = word(trimmed) else {
        return false;
    };
    if rest.is_empty() {
        return true;
    }
    let after = rest.trim_start();
    after.len() < rest.len()
        && after.strip_prefix("as").is_some_and(|alias| {
            let alias_text = alias.trim_start();
            alias_text.len() < alias.len() && !alias_text.is_empty()
        })
}

/// `^Note\s+over\s+([\w,\s]+):\s*(.+)$` on a trimmed line.
fn is_note(line: &str) -> bool {
    fn gap(text: &str) -> Option<&str> {
        let trimmed = text.trim_start();
        (trimmed.len() < text.len()).then_some(trimmed)
    }
    let Some(rest) = line.strip_prefix("Note").and_then(gap) else {
        return false;
    };
    let Some(rest) = rest.strip_prefix("over").and_then(gap) else {
        return false;
    };
    let Some((names, text)) = rest.split_once(':') else {
        return false;
    };
    !names.is_empty()
        && names
            .chars()
            .all(|c| is_word(c) || c == ',' || c.is_whitespace())
        && !text.is_empty()
}

/// Orbit's `MESSAGE`: `^(\w+)\s*(-->>|->>|--x|-x|--\)|-\))\s*(\w+)\s*:\s*(.+)$` on a trimmed line.
fn is_message(line: &str) -> bool {
    let Some((_, rest)) = word(line) else {
        return false;
    };
    let rest = rest.trim_start();
    ["-->>", "->>", "--x", "-x", "--)", "-)"]
        .iter()
        .any(|arrow| {
            rest.strip_prefix(arrow)
                .and_then(|rest| word(rest.trim_start()))
                .and_then(|(_, rest)| rest.trim_start().strip_prefix(':'))
                .is_some_and(|text| !text.is_empty())
        })
}

/// The line of the anchor's step, when it surely is the step's: the line shows its label.
/// Labels with markup are shown decoded, so they cannot be checked against the line.
fn anchor_line<'a>(source: &'a str, anchor: &Anchor) -> Option<(usize, &'a str)> {
    let step = anchor.step.as_ref()?;
    step_line(source, step.number).filter(|(_, text)| {
        step.label
            .as_deref()
            .is_none_or(|label| text.contains(label) || label.contains(['<', '>', '&']))
    })
}

/// Where a pin sits in its file: `<path>:<line>` of its step, else the path.
pub(super) fn location(path: &str, source: &str, anchor: &Anchor) -> String {
    match anchor_line(source, anchor) {
        Some((line, _)) => format!("{path}:{line}"),
        None => path.to_owned(),
    }
}

/// The annotation for a pin at `anchor` on the chart drawn from `path` (from the project root).
pub(super) fn capture(
    id: String,
    comment: String,
    path: &str,
    chart: &Chart,
    source: &str,
    anchor: &Anchor,
) -> AnnotationCapture {
    let mut diagram = Map::new();
    diagram.insert("v".into(), json!(1));
    diagram.insert("file".into(), json!(path));
    diagram.insert("x".into(), json!(anchor.x));
    diagram.insert("y".into(), json!(anchor.y));
    diagram.insert("kind".into(), json!(chart.kind));
    if let Some(command) = &chart.command {
        diagram.insert("command".into(), json!(command));
    }
    if let Some(step) = &anchor.step {
        let mut entry = json!({"number": step.number});
        if let Some(label) = &step.label {
            entry["label"] = json!(label);
        }
        if let Some(detail) = &step.detail {
            entry["detail"] = json!(detail);
        }
        if let Some((line, text)) = anchor_line(source, anchor) {
            entry["line"] = json!(line);
            entry["source"] = json!(text.chars().take(MAX_TEXT).collect::<String>());
        }
        diagram.insert("step".into(), entry);
    }
    if let Some(lane) = &anchor.lane {
        let mut entry = json!({"title": lane.title});
        if let Some(sub) = &lane.sub {
            entry["sub"] = json!(sub);
        }
        diagram.insert("lane".into(), entry);
    }
    let metadata = std::iter::once((DIAGRAM_KEY.to_owned(), Value::Object(diagram))).collect();
    AnnotationCapture {
        id,
        comment,
        source: Some(AnnotationRecordSource::Browser),
        url: Some(conn_state::file_annotation_url(path)),
        pathname: Some(path.to_owned()),
        element: Some(anchor.element()),
        element_path: Some(location(path, source, anchor)),
        x: None,
        y: None,
        width: None,
        height: None,
        bounding_box: None,
        is_fixed: None,
        timestamp: Some(JsNumber(now_ms())),
        component: None,
        components: None,
        controller: None,
        route: None,
        react: None,
        screen_size: None,
        scroll_position: None,
        breakpoint: None,
        appearance: None,
        change: None,
        metadata: Some(metadata),
        screenshot: None,
    }
}

/// The capture's `metadata` key for the pin's place in the chart.
const DIAGRAM_KEY: &str = "connDiagram";
fn now_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_millis() as f64)
}

/// The pins the page draws for the file at `path`: every annotation on it that is not done,
/// and done ones too while the panel annotates, as browser pins show. Each sits at its chart
/// point. A pin in progress names the thread working on it (`claimedBy`).
pub(super) fn pins(
    records: &[AnnotationRecord],
    claimers: &ClaimerTitles,
    path: &str,
    annotating: bool,
) -> Value {
    let url = conn_state::file_annotation_url(path);
    let pins: Vec<Value> = records
        .iter()
        .filter(|record| record.url.as_deref() == Some(url.as_str()))
        .filter_map(|record| {
            let state = annotation_state(record);
            if state == AnnotationQueueState::Done && !annotating {
                return None;
            }
            let at = record.metadata.as_ref()?.get(DIAGRAM_KEY)?;
            let point = (
                coord(at.get("x"), MAX_COORD)?,
                coord(at.get("y"), MAX_COORD)?,
            );
            let number = record.number.0.round() as i64;
            let mut pin = json!({
                "id": record.id,
                "number": number,
                "state": match state {
                    AnnotationQueueState::Waiting => "waiting",
                    AnnotationQueueState::Working => "working",
                    AnnotationQueueState::Done => "done",
                    AnnotationQueueState::Question => "question",
                },
                "x": point.0,
                "y": point.1,
                "comment": record.comment.chars().take(MAX_TEXT).collect::<String>(),
            });
            if let Some(claimer) = annotation_claimer(record, claimers) {
                pin["claimedBy"] = Value::String(claimer.chars().take(MAX_TEXT).collect());
            }
            Some(pin)
        })
        .collect();
    Value::Array(pins)
}

/// Page scripts for the annotation layer. Each runs only once the canvas is up.
pub(super) fn pins_script(pins: &Value) -> String {
    format!("window.__connCanvas?.setPins({pins})")
}

pub(super) fn annotating_script(on: bool) -> String {
    format!("window.__connCanvas?.setAnnotating({on})")
}

pub(super) const CLEAR_DRAFT_SCRIPT: &str = "window.__connCanvas?.clearDraft()";

/// `rgb(r g b / a)` for a theme colour.
fn css(color: Rgba) -> String {
    format!(
        "rgb({} {} {} / {})",
        color.r * 255.0,
        color.g * 255.0,
        color.b * 255.0,
        color.a
    )
}

/// How a page frames and moves its chart.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Framing {
    /// Space fit keeps clear above the chart, and at its other edges.
    pub inset_top: f32,
    pub inset_edge: f32,
    /// Pan, zoom, pinch and keys. Off, the page only shows the chart.
    pub interactive: bool,
    /// The page reports the height that shows the chart whole at its width (`{"height": n}`).
    pub report_height: bool,
}

impl Framing {
    /// The Files panel's: the native title and zoom controls float over the top edge.
    const FILES: Self = Self {
        inset_top: FIT_TOP_PX,
        inset_edge: FIT_EDGE_PX,
        interactive: true,
        report_height: false,
    };
}

pub(super) fn page(chart: &Chart, source: &str, tokens: &Tokens, prefix: &str) -> String {
    page_with(chart, source, tokens, prefix, Framing::FILES)
}

/// The page for `chart` framed as `framing` says. A chart the renderer cannot draw, or a kind it
/// does not draw, shows why as text, and the page reports it (`{"error": "..."}`).
pub(crate) fn page_with(
    chart: &Chart,
    source: &str,
    tokens: &Tokens,
    prefix: &str,
    framing: Framing,
) -> String {
    // Escape the JSON payload for an HTML script element. Leave the renderer's JS regexes intact.
    let data = json!({
        "key": chart.key,
        "kind": chart.kind,
        "src": source,
        "diagram": DiagramKind::detect(source).map(DiagramKind::as_str),
        "unsupported": UNSUPPORTED,
        "prefix": prefix,
        "inset": {"top": framing.inset_top, "edge": framing.inset_edge},
        "interactive": framing.interactive,
        "reportHeight": framing.report_height,
    })
    .to_string()
    .replace('<', "\\u003c");
    let class = if tokens.appearance == Appearance::Dark {
        "dark"
    } else {
        ""
    };
    let bg = tokens.background;
    let (r, g, b) = (bg.r * 255.0, bg.g * 255.0, bg.b * 255.0);
    // Pins take the native pins' colours.
    let pin_colors = format!(
        "--pin:{};--pin-fg:{};--pin-question:{};--pin-question-fg:{};--pin-done:{};\
         --pin-done-fg:{};--pin-ring:{};--pin-card:{};--pin-card-fg:{}",
        css(tokens.primary),
        css(tokens.primary_foreground),
        css(tokens.warning),
        css(tokens.warning_foreground),
        css(tokens.muted),
        css(tokens.muted_foreground),
        css(tokens.background),
        css(tokens.popover),
        css(tokens.popover_foreground),
    );
    // IsolatedSurface supplies a fresh random prefix for each page.
    let nonce = prefix.trim_end_matches(':');
    format!(
        r#"<!doctype html><html class="{class}"><head><meta charset="utf-8">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; script-src 'nonce-{nonce}'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'">
<style>{STYLE}
{CANVAS_STYLE}
body {{background:rgb({r} {g} {b})}}
:root {{{pin_colors}}}
</style></head><body><main class="flow-at"></main>
<script nonce="{nonce}">{RENDERER}</script>
<script nonce="{nonce}">
const {{key, kind, src, diagram, unsupported, prefix, inset, interactive, reportHeight}} = {data};
const send = message => console.log(prefix + JSON.stringify(message));
const host = document.querySelector('.flow-at');
host.dataset.chart = key;
// The mount adapter, as conn/docs/flow.js mounts the shared bundle. A sequence chart gets the
// bundle's own element and step panel. A flowchart's SVG goes in the same frame, so the canvas
// pans, zooms and pins both alike.
function chart(api) {{
    if (diagram === 'sequence') return api.createChart(kind, src);
    if (diagram !== 'flowchart') throw new Error(unsupported);
    const {{svg}} = api.renderFlowchartSvg(src);
    const doc = document.createElement('div');
    doc.className = 'flow-doc not-prose';
    const view = document.createElement('div');
    view.className = 'flow flow-inline';
    view.innerHTML = svg;
    doc.append(view);
    return doc;
}}
try {{
    const api = globalThis.OrbitSequenceDiagram;
    if (!api) throw new Error('The diagram renderer did not load.');
    host.append(chart(api));
    {CANVAS}
}} catch (error) {{
    host.textContent = 'Cannot render this diagram. ' + error.message;
    send({{error: String(error.message)}});
}}
</script></body></html>"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_source_preserves_script_like_labels_and_orbit_regexes() {
        let tokens =
            Tokens::derive(&conn_theme::theme_by_id("dark-ocean").expect("built-in theme"));
        let source = "%% kind: tool.show\nNote over A: </ScRiPt> <br/>";
        let chart = Chart::read("docs/flows/tool/show.mmd", source);
        let page = page(&chart, source, &tokens, "__CONN_DOC_test__:");
        assert!(page.contains(r#""key":"tool/show","kind":"tool.show""#));
        assert!(page.contains(r#""prefix":"__CONN_DOC_test__:""#));
        assert!(page.contains(r"\u003c/ScRiPt> \u003cbr/>"));
        assert!(page.contains(RENDERER));
        assert_eq!(page.to_ascii_lowercase().matches("</script").count(), 2);
        // The panel draws the zoom control natively; the page has none of its own.
        assert!(!page.contains("id=\"controls\""));
        // A source with no diagram header is no kind the renderer draws: the page says why.
        assert!(page.contains(r#""diagram":null"#));
        assert!(page.contains(&format!(r#""unsupported":"{UNSUPPORTED}""#)));
        // The legacy Orbit mount hook is gone; the page mounts the shared bundle itself.
        assert!(!page.contains("orbitMountFlows") && !page.contains("orbitFlows"));
        assert!(page.contains("globalThis.OrbitSequenceDiagram"));
        assert!(page.contains("api.createChart(kind, src)"));
        assert!(page.contains("api.renderFlowchartSvg(src)"));
        // Errors stay text.
        assert!(
            page.contains("host.textContent = 'Cannot render this diagram. ' + error.message;")
        );
        assert!(page.contains("send({error: String(error.message)});"));
    }

    #[test]
    fn pages_name_the_diagram_kind_they_mount() {
        let tokens =
            Tokens::derive(&conn_theme::theme_by_id("dark-ocean").expect("built-in theme"));
        let kind = |source: &str| {
            let chart = Chart::read("docs/a.mmd", source);
            let page = page(&chart, source, &tokens, "__CONN_DOC_k__:");
            ["sequence", "flowchart"]
                .into_iter()
                .find(|kind| page.contains(&format!(r#""diagram":"{kind}""#)))
        };
        assert_eq!(kind(STEPS), Some("sequence"));
        assert_eq!(kind(FLOWCHART), Some("flowchart"));
        assert_eq!(kind("graph LR\nA-->B"), Some("flowchart"));
        for source in [
            "classDiagram\nA <|-- B",
            "stateDiagram\n[*] --> A",
            "pie",
            "",
        ] {
            assert_eq!(kind(source), None, "{source:?}");
            assert_eq!(DiagramKind::detect(source), None, "{source:?}");
        }
    }

    /// The bundle is a byte copy of the shared one, without anything that would end its inline
    /// script or style element early.
    #[test]
    fn the_shared_bundle_is_embedded_whole() {
        assert!(RENDERER.starts_with("// Generated by tools/sequence-diagram/build.mjs."));
        assert!(RENDERER.contains("globalThis.OrbitSequenceDiagram = api;"));
        for entry in [
            "createChart:",
            "parseFlowchart,",
            "renderFlowchartSvg,",
            "FLOWCHART_LIMITS:",
        ] {
            assert!(RENDERER.contains(entry), "{entry}");
        }
        assert!(!RENDERER.to_ascii_lowercase().contains("</script"));
        assert!(!STYLE.to_ascii_lowercase().contains("</style"));
        assert!(
            STYLE.contains(".flow .fc-svg"),
            "the flowchart styles ship too"
        );
    }

    /// The canvas hides the chart's own card and draws its dot pattern across the whole pane,
    /// so both depend on how Orbit's renderer draws that card.
    #[test]
    fn canvas_grid_follows_the_renderers_card() {
        // The card: a filled rect, and a rect filled with the dot pattern. CANVAS_STYLE hides both.
        assert!(RENDERER.contains(r#"<rect class="canvas" width="${W}" height="${H}" rx="14"/>"#));
        assert!(
            RENDERER.contains(r#"<rect width="${W}" height="${H}" rx="14" fill="url(#dots)"/>"#)
        );
        assert!(CANVAS_STYLE.contains(
            r#".flow-inline svg > .canvas, .flow-inline svg > rect[fill="url(#dots)"],"#
        ));
        // A flowchart draws the same card with its own numbered pattern, which is hidden too.
        assert!(RENDERER.contains(
            r#"<rect class="canvas" width="${laid.width}" height="${laid.height}" rx="14"/>"#
        ));
        assert!(RENDERER.contains(r#"fill="url(#${patId})"/>"#));
        assert!(RENDERER.contains("const patId = `fc-dots-${++patternCounter}`;"));
        assert!(RENDERER.contains(
            r#"<pattern id="${patId}" width="18" height="18" patternUnits="userSpaceOnUse"><circle cx="1.5" cy="1.5" r="1" class="dot"/></pattern>"#
        ));
        assert!(
            CANVAS_STYLE
                .contains(r#".flow-inline svg > rect[fill^="url(#fc-dots-"] { display: none; }"#)
        );
        // The canvas sizes the SVG over the flowchart stylesheet's own sizing.
        assert!(STYLE.contains(".flow .fc-svg {"));
        assert!(CANVAS_STYLE.contains(".flow.flow-inline > svg { position: absolute;"));
        // The pattern the canvas grid repeats: one dot at (1.5, 1.5) in every 18-unit tile.
        assert!(RENDERER.contains(
            r#"<pattern id="dots" width="18" height="18" patternUnits="userSpaceOnUse"><circle cx="1.5" cy="1.5" r="1" class="dot"/></pattern>"#
        ));
        assert!(CANVAS.contains("const GRID = 18;\nconst DOT = 1.5;"));
        assert!(STYLE.contains("--canvas:") && STYLE.contains("--dotc:"));
    }

    /// A chart with every statement Orbit draws: lane comments, explanations, blocks, notes
    /// and each arrow. A participant may be named like a block keyword's prefix.
    const STEPS: &str = "sequenceDiagram
%% kind: tool.sync
%% command: tool:sync
autonumber
  %% lane CLI icon=terminal tone=gray
participant CLI as CLI / MCP
participant GW as Gateway<br/>Laravel API
participant altitude
CLI->>GW: Sync the tool
%%> Why it starts.
alt the tool is known
  GW-->>CLI: 200 OK<br/>tool id
else unknown
  Note over GW,CLI: Refuse &lt;it&gt;
end
loop every 2 s
  altitude -x GW: ping
  GW--)altitude: pong
end
CLI-)CLI: done
";

    const FLOWCHART: &str = "%% kind: deploy.flow
flowchart LR
  A[Start] -->|ok| B{Ready?}
  B -- yes --> C([Ship])
  B -- no --> A
";

    /// Runs `body` in Node with the embedded bundle loaded as `api` and `input` parsed from JSON,
    /// and returns the JSON its body returns. Without Node the test is skipped, unless
    /// `CONN_DIAGRAM_TEST_REQUIRE=1` asks for it.
    fn node(input: Value, body: &str) -> Option<Value> {
        use std::io::Write as _;
        use std::process::{Command, Stdio};
        let program = format!(
            "const vm = require('node:vm');
const input = JSON.parse(require('node:fs').readFileSync(0, 'utf8'));
const ctx = {{TextEncoder}};
vm.runInNewContext(input.bundle, ctx, {{filename: 'diagram.js'}});
const api = ctx.OrbitSequenceDiagram;
const attempt = f => {{ try {{ return {{ok: f()}}; }} catch (e) {{ return {{error: String(e.message)}}; }} }};
process.stdout.write(JSON.stringify((() => {{ {body} }})()));"
        );
        let mut input = input;
        input["bundle"] = json!(RENDERER);
        let child = Command::new("node")
            .arg("-e")
            .arg(program)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        let mut child = match child {
            Ok(child) => child,
            Err(error) if std::env::var("CONN_DIAGRAM_TEST_REQUIRE").as_deref() != Ok("1") => {
                eprintln!("skipped: node is not available ({error})");
                return None;
            }
            Err(error) => panic!("node is required: {error}"),
        };
        let mut stdin = child.stdin.take().expect("stdin");
        stdin
            .write_all(input.to_string().as_bytes())
            .expect("write the input");
        drop(stdin);
        let output = child.wait_with_output().expect("node runs");
        assert!(
            output.status.success(),
            "node failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Some(serde_json::from_slice(&output.stdout).expect("node prints JSON"))
    }

    /// Every inline script of every page kind parses, so a typo in the mount adapter cannot
    /// leave the canvas blank.
    #[test]
    fn page_scripts_parse() {
        let tokens =
            Tokens::derive(&conn_theme::theme_by_id("dark-ocean").expect("built-in theme"));
        let scripts: Vec<String> = [STEPS, FLOWCHART, "classDiagram\nA <|-- B"]
            .into_iter()
            .flat_map(|source| {
                let chart = Chart::read("docs/a.mmd", source);
                let page = page(&chart, source, &tokens, "__CONN_DOC_p__:");
                page.split(r#"<script nonce="__CONN_DOC_p__">"#)
                    .skip(1)
                    .map(|part| part.split("</script>").next().expect("a script").to_owned())
                    .collect::<Vec<_>>()
            })
            .collect();
        assert_eq!(scripts.len(), 6);
        let Some(parsed) = node(
            json!({"scripts": scripts}),
            "return input.scripts.map(s => attempt(() => (new vm.Script(s), true)));",
        ) else {
            return;
        };
        for result in parsed.as_array().expect("results") {
            assert_eq!(result, &json!({"ok": true}));
        }
    }

    /// Rust's step numbering is the shared renderer's: step `n` is the group with
    /// `data-step="n - 1"`, and its line shows the label the canvas reports for it.
    #[test]
    fn step_lines_match_the_shared_renderers_data_steps() {
        let Some(out) = node(
            json!({"src": STEPS}),
            "const r = api.renderSvg(input.src);
             return {steps: r.steps.map(s => ({index: s.index, kind: s.kind, main: s.main,
                                                detail: s.detail, from: s.from, to: s.to})),
                     dataSteps: [...r.svg.matchAll(/data-step=\"(\\d+)\"/g)].map(m => Number(m[1]))};",
        ) else {
            return;
        };
        let steps = out["steps"].as_array().expect("steps");
        let data_steps: Vec<u64> = serde_json::from_value(out["dataSteps"].clone()).expect("ids");
        assert_eq!(steps.len(), 6);
        assert_eq!(data_steps, (0..steps.len() as u64).collect::<Vec<_>>());
        for (i, step) in steps.iter().enumerate() {
            assert_eq!(step["index"], json!(i));
            let (line, text) = step_line(STEPS, i + 1).expect("a line for every drawn step");
            match step["kind"].as_str() {
                Some("msg") => {
                    let from = step["from"].as_str().expect("from");
                    let to = step["to"].as_str().expect("to");
                    assert!(text.starts_with(from) && text.contains(to), "{text}");
                }
                Some("note") => assert!(text.starts_with("Note over"), "{text}"),
                other => panic!("step kind {other:?}"),
            }
            // A click on the step's group reports its index and label: the pin gets this line.
            let anchor = annotate(json!({"x": 0, "y": 0, "sx": 0, "sy": 0,
                "step": {"index": i, "label": step["main"], "detail": step["detail"]}}))
            .expect("an anchor");
            assert_eq!(location("f.mmd", STEPS, &anchor), format!("f.mmd:{line}"));
        }
        assert_eq!(step_line(STEPS, steps.len() + 1), None);
    }

    /// Self-message loops and both open arrows draw, labels stay escaped, and the canvas's
    /// DOM hooks are in the SVG.
    #[test]
    fn the_shared_renderer_draws_every_sequence_statement() {
        let src = "sequenceDiagram
participant A as </script><img src=x>
participant B
A->>A: think & <retry>
A-)B: fire
B--)A: progress
A-xB: fail
";
        let Some(out) = node(
            json!({"src": src}),
            "const r = api.renderSvg(input.src);
            return {svg: r.svg, steps: r.steps.map(s => [s.kind, s.from, s.to, s.main])};",
        ) else {
            return;
        };
        assert_eq!(
            out["steps"],
            json!([
                ["msg", "A", "A", "think & <retry>"],
                ["msg", "A", "B", "fire"],
                ["msg", "B", "A", "progress"],
                ["msg", "A", "B", "fail"],
            ])
        );
        let svg = out["svg"].as_str().expect("svg");
        // Both open arrows draw an open head.
        assert_eq!(svg.matches(r#"<path class="open""#).count(), 2);
        assert!(svg.contains("&lt;/script&gt;&lt;img src=x&gt;"));
        assert!(svg.contains("think &amp; &lt;retry&gt;"));
        assert!(!svg.to_ascii_lowercase().contains("<img") && !svg.contains("</script"));
        for hook in [
            r#"class="step" data-step="0""#,
            r#"<rect class="lane""#,
            r#"class="ttl""#,
            r#"class="sub""#,
            r#"class="elbl""#,
        ] {
            assert!(svg.contains(hook), "{hook}");
        }
        for step in 0..4 {
            assert_eq!(
                step_line(src, step + 1).map(|(line, _)| line),
                Some(step + 4)
            );
        }
    }

    /// Conn previews arbitrary workspace files: lane options cannot inject style, a lane for no
    /// participant is reported, and every unsupported or malformed input is refused with a
    /// reason, never drawn half-way.
    #[test]
    fn untrusted_sources_are_refused_with_a_reason() {
        let huge = format!(
            "sequenceDiagram\nparticipant A\n{}",
            "A->>A: x\n".repeat(60_000)
        );
        let huge_flow = format!("flowchart TD\n{}", "A-->B\n".repeat(120_000));
        let Some(out) = node(
            json!({"cases": [
                "sequenceDiagram\n%% lane GW icon=nope pill=<b>x</b> tone=blue\nparticipant GW\nGW->>GW: hi",
                "sequenceDiagram\n%% lane GW tone=red;}*{x\nparticipant GW\nGW->>GW: hi",
                "sequenceDiagram\n%% lane Ghost tone=blue\nparticipant GW\nGW->>GW: hi",
                "sequenceDiagram\n%% lane GW novalue\nparticipant GW\nGW->>GW: hi",
                "classDiagram\nA <|-- B",
                "sequenceDiagram\nparticipant A\nloop x\nA->>A: y",
                "sequenceDiagram\nparticipant A\nA->>B: y",
                huge,
            ], "flows": ["flowchart TD\nA-->B", "flowchart XY\nA-->B", huge_flow]}),
            "return {
               seq: input.cases.map(src => attempt(() => api.renderSvg(src).svg)),
               flow: input.flows.map(src => attempt(() => api.renderFlowchartSvg(src).svg)),
             };",
        ) else {
            return;
        };
        let seq = out["seq"].as_array().expect("sequence results");
        let ok = seq[0]["ok"].as_str().expect("lane metadata draws");
        assert!(ok.contains("var(--blue)"));
        assert!(ok.contains("&lt;B&gt;X&lt;/B&gt;") && !ok.contains("<B>"));
        let errors: Vec<_> = seq[1..].iter().map(|r| r["error"].as_str()).collect();
        assert_eq!(
            errors,
            [
                Some("Line 2: Invalid lane tone."),
                Some("Lane Ghost has no declared participant."),
                Some("Line 2: Invalid lane option."),
                Some("Line 1: Expected sequenceDiagram as the first statement."),
                Some("A block is missing its end."),
                Some("Line 3: Declare participant B before using it."),
                Some("Diagram source exceeds the 524288-byte limit."),
            ]
        );
        let flow = out["flow"].as_array().expect("flowchart results");
        assert!(
            flow[0]["ok"]
                .as_str()
                .is_some_and(|svg| svg.contains("fc-svg"))
        );
        assert!(
            flow[1]["error"]
                .as_str()
                .is_some_and(|e| e.contains("Unsupported flowchart direction"))
        );
        assert!(
            flow[2]["error"]
                .as_str()
                .is_some_and(|e| e.contains("limit")),
            "{}",
            flow[2]
        );
    }

    /// A flowchart draws in Files with its card where the canvas hides it, and has no steps,
    /// so a pin on it carries no source line.
    #[test]
    fn flowcharts_draw_and_pin_without_steps() {
        let Some(out) = node(
            json!({"src": FLOWCHART}),
            "return api.renderFlowchartSvg(input.src).svg;",
        ) else {
            return;
        };
        let svg = out.as_str().expect("svg");
        assert!(svg.starts_with("<svg class=") && svg.contains("viewBox=\"0 0 "));
        assert!(svg.contains(r#"<rect class="canvas""#) && svg.contains(r#"fill="url(#fc-dots-"#));
        assert!(!svg.contains("data-step"));
        assert_eq!(step_line(FLOWCHART, 1), None);
        let chart = Chart::read("docs/deploy.mmd", FLOWCHART);
        assert_eq!(chart.kind, "deploy.flow");
        let anchor = annotate(json!({"x": 10, "y": 20, "sx": 1, "sy": 2})).expect("an anchor");
        assert_eq!(anchor.element(), "Diagram canvas");
        assert_eq!(
            location("docs/deploy.mmd", FLOWCHART, &anchor),
            "docs/deploy.mmd"
        );
    }

    #[test]
    fn step_lines_follow_orbits_rows() {
        let line = |n| step_line(STEPS, n);
        assert_eq!(line(1), Some((9, "CLI->>GW: Sync the tool")));
        assert_eq!(line(2), Some((12, "GW-->>CLI: 200 OK<br/>tool id")));
        assert_eq!(line(3), Some((14, "Note over GW,CLI: Refuse &lt;it&gt;")));
        assert_eq!(line(4), Some((17, "altitude -x GW: ping")));
        assert_eq!(line(5), Some((18, "GW--)altitude: pong")));
        assert_eq!(line(6), Some((20, "CLI-)CLI: done")));
        assert_eq!(line(7), None);
        assert_eq!(line(0), None);
        // Before `sequenceDiagram` nothing is a step.
        assert_eq!(
            step_line("A->>B: x\nsequenceDiagram\nA->>B: y", 1),
            Some((3, "A->>B: y"))
        );
        // Not steps: a message without text, a note without a lane.
        assert_eq!(
            step_line("sequenceDiagram\nA->>B:\nNote over : x\nA->>B: y", 1),
            Some((4, "A->>B: y"))
        );
    }

    #[test]
    fn chart_reads_its_command() {
        let chart = Chart::read("docs/flows/tool/sync.mmd", STEPS);
        assert_eq!(chart.kind, "tool.sync");
        assert_eq!(chart.command.as_deref(), Some("tool:sync"));
        assert_eq!(Chart::read("a.mmd", "sequenceDiagram").command, None);
    }

    fn annotate(at: Value) -> Option<Anchor> {
        Anchor::from_message(&json!({ "annotate": at }))
    }

    #[test]
    fn annotate_messages_are_checked() {
        let anchor = annotate(json!({
            "x": 412.5, "y": -30, "sx": 120, "sy": 240,
            "step": {"index": 1, "label": "  200   OK ", "detail": "tool id"},
            "lane": {"title": "Gateway", "sub": "Laravel API"},
        }))
        .expect("a click on a step");
        assert_eq!(
            (anchor.x, anchor.y, anchor.pane_x, anchor.pane_y),
            (412.5, -30.0, 120.0, 240.0)
        );
        assert_eq!(
            anchor.step,
            Some(Step {
                number: 2,
                label: Some("200 OK".into()),
                detail: Some("tool id".into())
            })
        );
        assert_eq!(anchor.element(), "Step 2 · 200 OK");

        let anchor = annotate(
            json!({"x": 1, "y": 2, "sx": 3, "sy": 4, "step": {"index": -1},
            "lane": {"title": "Gateway"}}),
        )
        .expect("a click on a lane");
        assert_eq!(anchor.step, None);
        assert_eq!(anchor.element(), "Gateway lane");
        let anchor = annotate(
            json!({"x": 1, "y": 2, "sx": 3, "sy": 4, "step": {"index": 100_000},
            "lane": {"sub": "only"}}),
        )
        .expect("a click on the canvas");
        assert_eq!((&anchor.step, &anchor.lane), (&None, &None));
        assert_eq!(anchor.element(), "Diagram canvas");
        let long = annotate(json!({"x": 1, "y": 2, "sx": 3, "sy": 4,
            "step": {"index": 0, "label": "x".repeat(1000)}}))
        .expect("a long label");
        assert_eq!(
            long.step.and_then(|s| s.label).map(|l| l.len()),
            Some(MAX_TEXT)
        );

        for junk in [
            json!({"x": "1", "y": 2, "sx": 3, "sy": 4}),
            json!({"y": 2, "sx": 3, "sy": 4}),
            json!({"x": 1e12, "y": 2, "sx": 3, "sy": 4}),
            json!({"x": 1, "y": 2, "sx": 3}),
            json!([1, 2]),
        ] {
            assert_eq!(annotate(junk.clone()), None, "{junk}");
        }
        assert_eq!(Anchor::from_message(&json!({"zoom": 80})), None);
        assert_eq!(
            draft_position(&json!({"draftAt": [10.4, 20]})),
            Some(Some((10.4, 20.0)))
        );
        assert_eq!(draft_position(&json!({"draftAt": null})), Some(None));
        assert_eq!(draft_position(&json!({"draftAt": [1, "2"]})), Some(None));
        assert_eq!(draft_position(&json!({"zoom": 80})), None);
    }

    #[test]
    fn a_pin_is_keyed_to_its_file_with_the_step_and_header() {
        let chart = Chart::read("docs/flows/tool/sync.mmd", STEPS);
        let anchor = annotate(json!({"x": 300, "y": 180, "sx": 5, "sy": 6,
            "step": {"index": 1, "label": "200 OK", "detail": "tool id"},
            "lane": {"title": "Gateway", "sub": "Laravel API"}}))
        .expect("an anchor");
        let capture = capture(
            "diagram-ann-1".into(),
            "Say which tool".into(),
            "docs/flows/tool/sync.mmd",
            &chart,
            STEPS,
            &anchor,
        );
        assert_eq!(
            capture.url.as_deref(),
            Some("conn-file:docs/flows/tool/sync.mmd")
        );
        assert_eq!(
            capture.pathname.as_deref(),
            Some("docs/flows/tool/sync.mmd")
        );
        assert_eq!(capture.element.as_deref(), Some("Step 2 · 200 OK"));
        assert_eq!(
            capture.element_path.as_deref(),
            Some("docs/flows/tool/sync.mmd:12")
        );
        assert_eq!(capture.source, Some(AnnotationRecordSource::Browser));
        let metadata = serde_json::to_value(capture.metadata).expect("metadata");
        assert_eq!(
            metadata,
            json!({"connDiagram": {
                "v": 1, "file": "docs/flows/tool/sync.mmd", "x": 300.0, "y": 180.0,
                "kind": "tool.sync", "command": "tool:sync",
                "step": {"number": 2, "label": "200 OK", "detail": "tool id", "line": 12,
                         "source": "GW-->>CLI: 200 OK<br/>tool id"},
                "lane": {"title": "Gateway", "sub": "Laravel API"},
            }})
        );

        // A line that does not show the step's label is not given as its line.
        let wrong = annotate(json!({"x": 0, "y": 0, "sx": 0, "sy": 0,
            "step": {"index": 1, "label": "Something else"}}))
        .expect("an anchor");
        assert_eq!(location("f.mmd", STEPS, &wrong), "f.mmd");
        // A label with markup is shown decoded, so its line is trusted.
        let note = annotate(json!({"x": 0, "y": 0, "sx": 0, "sy": 0,
            "step": {"index": 2, "label": "Refuse <it>"}}))
        .expect("an anchor");
        assert_eq!(location("f.mmd", STEPS, &note), "f.mmd:14");
    }

    fn record(id: &str, url: &str, status: &str, at: Option<(f64, f64)>) -> AnnotationRecord {
        let mut record = json!({
            "id": id, "comment": format!("about {id}"), "source": "browser", "url": url,
            "projectId": "p", "number": 3, "revision": 1, "status": status,
            "hasScreenshot": false, "createdAt": "2026-12-11T12:00:00Z",
        });
        if let Some((x, y)) = at {
            record["metadata"] = json!({"connDiagram": {"v": 1, "x": x, "y": y}});
        }
        serde_json::from_value(record).expect("a record")
    }

    #[test]
    fn pins_are_the_files_open_annotations_at_their_chart_points() {
        let url = "conn-file:docs/a.mmd";
        let records = [
            record("waiting", url, "todo", Some((10.0, 20.0))),
            record("done", url, "done", Some((1.0, 2.0))),
            record(
                "other-file",
                "conn-file:docs/b.mmd",
                "todo",
                Some((1.0, 2.0)),
            ),
            record(
                "page",
                "http://localhost:3000/a.mmd",
                "todo",
                Some((1.0, 2.0)),
            ),
            record("no-point", url, "todo", None),
        ];
        assert_eq!(
            pins(&records, &ClaimerTitles::new(), "docs/a.mmd", false),
            json!([{"id": "waiting", "number": 3, "state": "waiting", "x": 10.0, "y": 20.0,
                    "comment": "about waiting"}])
        );
        let annotating = pins(&records, &ClaimerTitles::new(), "docs/a.mmd", true);
        let ids: Vec<_> = annotating
            .as_array()
            .expect("pins")
            .iter()
            .map(|pin| pin["id"].as_str().expect("an id"))
            .collect();
        assert_eq!(ids, ["waiting", "done"]);
        // The page script carries the pins as a JS literal.
        assert!(pins_script(&annotating).starts_with("window.__connCanvas?.setPins([{"));
    }

    #[test]
    fn a_pin_in_progress_names_the_thread_working_on_it() {
        let url = "conn-file:docs/a.mmd";
        let mut held = record("held", url, "in_progress", Some((10.0, 20.0)));
        held.claimed_by_thread_id = Some("t-1".to_owned());
        let mut gone = record("gone", url, "in_progress", Some((5.0, 5.0)));
        gone.claimed_by_thread_id = Some("t-gone".to_owned());
        let waiting = record("waiting", url, "todo", Some((1.0, 2.0)));
        let titles = ClaimerTitles::from([("t-1".to_owned(), "Fix the flow".to_owned())]);
        let pins = pins(&[held, gone, waiting], &titles, "docs/a.mmd", false);
        let claimed: Vec<_> = pins
            .as_array()
            .expect("pins")
            .iter()
            .map(|pin| {
                (
                    pin["id"].as_str(),
                    pin.get("claimedBy").and_then(Value::as_str),
                )
            })
            .collect();
        assert_eq!(
            claimed,
            [
                (Some("held"), Some("Fix the flow")),
                (Some("gone"), Some(conn_state::UNKNOWN_CLAIMER)),
                (Some("waiting"), None),
            ]
        );
    }

    #[test]
    fn chart_title_reads_kind_and_status_like_orbit() {
        let chart = Chart::read(
            "docs/flows/tool/sync.mmd",
            "sequenceDiagram\n%% kind: tool.sync\n%%   status:  reviewed\n",
        );
        assert_eq!(chart.kind, "tool.sync");
        assert_eq!(chart.status, Some("reviewed"));

        let chart = Chart::read("diagram.mmd", "sequenceDiagram %%status:draft");
        assert_eq!(chart.kind, "diagram");
        assert_eq!(chart.status, Some("draft"));

        for source in ["%% status: drafted", "%% status: done", "status: draft"] {
            assert_eq!(Chart::read("a.mmd", source).status, None, "{source}");
        }
    }

    #[test]
    fn zoom_messages_are_checked() {
        assert_eq!(zoom_percent(&json!({"zoom": 88})), Some(88));
        assert_eq!(zoom_percent(&json!({"zoom": 1})), Some(1));
        for message in [
            json!({"zoom": 0}),
            json!({"zoom": -5}),
            json!({"zoom": 12.5}),
            json!({"zoom": "88"}),
            json!({"zoom": 70_000}),
            json!({"level": 88}),
            json!([88]),
        ] {
            assert_eq!(zoom_percent(&message), None, "{message}");
        }
    }
}
