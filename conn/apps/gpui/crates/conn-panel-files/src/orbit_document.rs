//! Orbit Project documents in the Files viewer.
//!
//! An `orbit://document/<project>/<entry>` link opens the document read-only in the file tab. The
//! panel does not fetch it itself: `conn-app` hands it an [`OrbitDocumentSource`] that reads the
//! document through the Orbit Hub. The panel shows the result with the same viewer a
//! workspace file gets (Markdown with its source toggle, highlighted text, tables, images),
//! under a read-only header naming the project, the document's path and its revision, with a
//! refresh button.
//!
//! Every open and every refresh reads the document again (nothing comes from `recent_text`), and
//! `preview_generation` makes sure only the newest read lands: a slow answer for document A never
//! replaces document B the user opened after it.
//!
//! A Markdown document can show images inline: a line that is just `![alt](url)`, where the URL
//! is an Orbit document link or an `http(s)` address, draws the picture in place. Clicking an
//! inline picture, or an image document, asks the app to open it in the image viewer.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use conn_state::OrbitDocumentRef;
use conn_ui::a11y::ConnA11yExt as _;
use conn_ui::color::to_hsla;
use gpui_kit::TestSupportExt as _;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Context, ImageSource, IntoElement, MouseButton, ObjectFit, ParentElement,
    RenderImage, Styled, Window, div, img, px,
};

use conn_ui::chrome::{self, BarButtonState, ConnTooltipExt as _};
use conn_ui::icons::superhero_icon;

use super::file_bar::{LOCK_PX, TEXT_PAD_PX, keep_focus, spinning_icon, text_width};
use super::{
    FilesEvent, FilesPanel, PreviewState, UI_LINE_HEIGHT_PX, UI_TEXT_PX, decode_preview_image,
    image_format, muted_message, release_preview_image,
};

/// A future the panel awaits on its own thread.
pub type LocalFuture<T> = Pin<Box<dyn Future<Output = T>>>;

/// Reads Orbit documents for the panel. `conn-app` implements it over the Orbit Hub; tests
/// script it.
pub trait OrbitDocumentSource {
    /// The document, or the message to show in its place.
    fn load(&self, document: OrbitDocumentRef) -> LocalFuture<Result<OrbitDocumentView, String>>;
    /// An image a Markdown document shows inline (an Orbit document link or an `http(s)` URL):
    /// its media type and bytes, or the message to show in its place.
    fn load_image(&self, url: String) -> LocalFuture<Result<(&'static str, Vec<u8>), String>>;
}

/// A document ready to show.
#[derive(Clone, PartialEq, Eq)]
pub struct OrbitDocumentView {
    pub name: String,
    /// Its path in the Project: folders and name.
    pub path: String,
    pub revision: i64,
    /// The media type Hub stored, for a name without an extension.
    pub media_type: String,
    pub content: OrbitDocumentContent,
}

impl std::fmt::Debug for OrbitDocumentView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OrbitDocumentView")
            .field("path", &self.path)
            .field("revision", &self.revision)
            .finish_non_exhaustive()
    }
}

/// What a document holds.
#[derive(Clone, PartialEq, Eq)]
pub enum OrbitDocumentContent {
    Text(String),
    Image { mime: &'static str, bytes: Vec<u8> },
}

impl std::fmt::Debug for OrbitDocumentContent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // A document's contents are private: only their size is printed.
        match self {
            Self::Text(text) => f.debug_tuple("Text").field(&text.len()).finish(),
            Self::Image { mime, bytes } => f
                .debug_struct("Image")
                .field("mime", mime)
                .field("len", &bytes.len())
                .finish(),
        }
    }
}

/// A read document's body for the panel: its text, or its decoded image with the bytes kept for
/// the image viewer, or why the image could not be decoded.
type LoadedBody = Result<String, Result<(Arc<RenderImage>, &'static str, Arc<[u8]>), String>>;

/// Where the open Orbit document stands.
pub(crate) struct OrbitDocumentState {
    pub(crate) reference: OrbitDocumentRef,
    /// The path and revision of the last read that landed.
    pub(crate) shown: Option<(String, i64)>,
    /// A read is on its way.
    pub(crate) loading: bool,
    /// The image document's bytes, for the image viewer.
    pub(crate) image: Option<(&'static str, Arc<[u8]>)>,
    /// Inline pictures of a Markdown document, by URL.
    pub(crate) inline: HashMap<String, InlineImage>,
}

/// The header of an open Orbit document: `project · path · rev N`.
pub(crate) struct OrbitTitle {
    /// All of it, for screen readers.
    pub(crate) label: String,
    project: String,
    /// The separator and the revision, as they are drawn.
    revision_words: Option<String>,
    /// Its path, or `#entry` until it has been read.
    path: String,
    revision: Option<String>,
}

impl OrbitTitle {
    /// The words as they are drawn, one after the other.
    pub(crate) fn words(&self) -> impl Iterator<Item = &str> {
        [self.project.as_str(), SEPARATOR, self.path.as_str()]
            .into_iter()
            .chain(self.revision_words.as_deref())
    }
}

/// One inline picture of a Markdown document.
pub(crate) enum InlineImage {
    Loading,
    Ready {
        image: Arc<RenderImage>,
        mime: &'static str,
        bytes: Arc<[u8]>,
    },
    Failed(String),
}

/// Between a document's project and its path.
const SEPARATOR: &str = "\u{a0}\u{b7}\u{a0}";

/// The most width a document's `project` name gets beside its `path`, in a title that is `short`
/// of the room for both. The path keeps half of what they share, or all of its text.
fn project_room(project: f32, path: f32, short: f32) -> f32 {
    let shared = (project + path - short).max(0.0);
    shared - path.min(shared / 2.0)
}

/// Says that the document cannot be changed here.
pub(crate) const READ_ONLY: &str = "Read-only";

/// The preview path of every Orbit document starts with this, so it never matches a workspace
/// file and never lands in `recent_text`.
pub(crate) const ORBIT_PATH_PREFIX: &str = "orbit-document://";

/// The preview path while `document` loads: `orbit-document://orbit/341`.
pub(crate) fn loading_path(document: &OrbitDocumentRef) -> String {
    format!(
        "{ORBIT_PATH_PREFIX}{}/{}",
        document.project(),
        document.entry()
    )
}

/// The preview path of a loaded document. It ends in the document's name, so the viewer picks
/// the Markdown, table or highlighting it would for a file of that name; a name without an
/// extension takes one from its media type.
pub(crate) fn document_path(document: &OrbitDocumentRef, view: &OrbitDocumentView) -> String {
    let name = view.name.replace('/', "\u{2215}");
    let has_extension = name
        .rsplit_once('.')
        .is_some_and(|(stem, ext)| !stem.is_empty() && !ext.is_empty());
    let suffix = if has_extension {
        ""
    } else {
        extension_for(&view.media_type)
    };
    format!("{}/{name}{suffix}", loading_path(document))
}

fn extension_for(media_type: &str) -> &'static str {
    let media = media_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match media.as_str() {
        "text/markdown" | "text/x-markdown" => ".md",
        "application/json" => ".json",
        "application/yaml" | "application/x-yaml" | "text/yaml" => ".yaml",
        "text/csv" | "application/csv" => ".csv",
        "text/tab-separated-values" => ".tsv",
        "application/xml" | "text/xml" => ".xml",
        "text/html" => ".html",
        _ => "",
    }
}

/// Whether a preview path is an Orbit document's.
pub(crate) fn is_orbit_path(path: &str) -> bool {
    path.starts_with(ORBIT_PATH_PREFIX)
}

/// A run of a Markdown document: Markdown, or a picture on a line of its own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Segment {
    Markdown(String),
    Image { alt: String, url: String },
}

/// Splits a Markdown document around the pictures it shows on lines of their own
/// (`![alt](url)`, with an optional title) whose URL is an Orbit document link or an `http(s)`
/// address. A picture inside a code fence stays code.
pub(crate) fn segments(source: &str) -> Vec<Segment> {
    let mut out = Vec::new();
    let mut markdown = String::new();
    let mut fence: Option<&str> = None;
    for line in source.split_inclusive('\n') {
        let trimmed = line.trim();
        if let Some(marker) = fence {
            if trimmed.starts_with(marker) {
                fence = None;
            }
            markdown.push_str(line);
            continue;
        }
        if trimmed.starts_with("```") {
            fence = Some("```");
        } else if trimmed.starts_with("~~~") {
            fence = Some("~~~");
        }
        if fence.is_none()
            && let Some((alt, url)) = image_line(trimmed)
        {
            if !markdown.trim().is_empty() {
                out.push(Segment::Markdown(std::mem::take(&mut markdown)));
            }
            markdown.clear();
            out.push(Segment::Image { alt, url });
            continue;
        }
        markdown.push_str(line);
    }
    if !markdown.trim().is_empty() {
        out.push(Segment::Markdown(markdown));
    }
    out
}

/// `![alt](url "title")` filling a whole line, with a URL the panel can load.
fn image_line(line: &str) -> Option<(String, String)> {
    let rest = line.strip_prefix("![")?;
    let close = rest.find("](")?;
    let alt = rest[..close].replace("\\[", "[").replace("\\]", "]");
    let target = rest[close + 2..].strip_suffix(')')?.trim();
    let url = target
        .split_once(char::is_whitespace)
        .map_or(target, |(url, _title)| url);
    let url = url
        .strip_prefix('<')
        .and_then(|inner| inner.strip_suffix('>'))
        .unwrap_or(url);
    loads_inline(url).then(|| (alt, url.to_owned()))
}

/// Whether an inline picture's URL is one the panel loads: an Orbit document link or an
/// absolute `http(s)` address.
pub(crate) fn loads_inline(url: &str) -> bool {
    document_ref_of_url(url).is_some() || conn_desktop_web(url)
}

fn conn_desktop_web(url: &str) -> bool {
    url::Url::parse(url)
        .is_ok_and(|parsed| matches!(parsed.scheme(), "http" | "https") && parsed.has_host())
}

/// The Orbit document an inline picture's link names, if it is a document link.
pub fn document_ref_of_url(url: &str) -> Option<OrbitDocumentRef> {
    const PREFIX: &str = "orbit://document/";
    let url = url.trim();
    if !url.get(..PREFIX.len())?.eq_ignore_ascii_case(PREFIX) {
        return None;
    }
    let path = url[PREFIX.len()..]
        .split(['?', '#'])
        .next()
        .unwrap_or_default();
    let path = path.strip_suffix('/').unwrap_or(path);
    let (project, entry) = path.split_once('/')?;
    OrbitDocumentRef::parse(project, entry)
}

impl FilesPanel {
    /// Lets the panel read Orbit documents. Without a source an Orbit document link shows an
    /// inline error.
    pub fn set_orbit_document_source(&mut self, source: std::rc::Rc<dyn OrbitDocumentSource>) {
        self.orbit_source = Some(source);
    }

    /// The Orbit document the file tab shows, if any.
    pub fn orbit_document(&self) -> Option<&OrbitDocumentRef> {
        self.orbit.as_ref().map(|state| &state.reference)
    }

    /// The shell closed the tab of `document`. Its view choice ends with it: opened again, the
    /// document starts rendered.
    pub fn release_closed_orbit_document(
        &mut self,
        document: &OrbitDocumentRef,
        cx: &mut Context<'_, Self>,
    ) {
        if self.orbit_document() == Some(document) {
            self.restore_opening_view(cx);
        }
    }

    /// Opens `document` read-only in the file tab, reading it from Hub again even when it is
    /// already shown. It needs no thread or workspace.
    pub fn show_orbit_document(&mut self, document: OrbitDocumentRef, cx: &mut Context<'_, Self>) {
        self.showing_preview = true;
        let same = self
            .orbit
            .as_ref()
            .is_some_and(|state| state.reference == document);
        if !same {
            self.drop_orbit_document(cx);
            self.orbit = Some(OrbitDocumentState {
                reference: document,
                shown: None,
                loading: false,
                image: None,
                inline: HashMap::new(),
            });
        }
        self.load_orbit_document(cx);
    }

    /// Reads the open Orbit document from Hub again.
    pub fn refresh_orbit_document(&mut self, cx: &mut Context<'_, Self>) {
        if self.orbit.is_some() {
            self.load_orbit_document(cx);
        }
    }

    /// Forgets the Orbit document and frees its pictures; a workspace file is opening instead.
    pub(crate) fn drop_orbit_document(&mut self, cx: &mut Context<'_, Self>) {
        if let Some(state) = self.orbit.take() {
            release_inline(state.inline, cx);
        }
    }

    fn load_orbit_document(&mut self, cx: &mut Context<'_, Self>) {
        self.preview_generation = self.preview_generation.wrapping_add(1);
        let generation = self.preview_generation;
        self.pending_path = None;
        self.reveal = None;
        self.range_error = None;
        let Some(state) = self.orbit.as_mut() else {
            return;
        };
        let reference = state.reference.clone();
        let loading = loading_path(&reference);
        let Some(source) = self.orbit_source.clone() else {
            state.loading = false;
            self.present(
                PreviewState::Error {
                    path: loading,
                    message: "Orbit documents cannot be read in this window.".to_owned(),
                },
                cx,
            );
            return;
        };
        state.loading = true;
        // A refresh keeps the document on screen until the new read lands.
        let shown_here = self
            .preview
            .path()
            .is_some_and(|path| path == loading || path.starts_with(&format!("{loading}/")));
        if !(shown_here && self.preview.has_content()) {
            self.present(PreviewState::Loading(loading), cx);
            self.loading_hint = true;
        }
        let read = source.load(reference.clone());
        let svg_renderer = cx.svg_renderer();
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let result = read.await;
            // Images decode off the UI thread, as a workspace image does.
            let decoded = match result {
                Ok(view) => match view.content.clone() {
                    OrbitDocumentContent::Text(text) => Ok((view, Ok(text))),
                    OrbitDocumentContent::Image { mime, bytes } => {
                        let kept: Arc<[u8]> = Arc::from(bytes.as_slice());
                        let image =
                            match image_format(mime) {
                                Some(format) => executor
                                    .spawn(async move {
                                        decode_preview_image(format, bytes, svg_renderer)
                                    })
                                    .await
                                    .ok_or_else(|| "This image could not be decoded.".to_owned()),
                                None => Err("This image type cannot be shown.".to_owned()),
                            };
                        Ok((view, Err(image.map(|image| (image, mime, kept)))))
                    }
                },
                Err(message) => Err(message),
            };
            let _ = this.update(cx, |panel, cx| {
                if panel.preview_generation != generation {
                    if let Ok((_, Err(Ok((image, ..))))) = decoded {
                        release_preview_image(
                            PreviewState::Image {
                                path: String::new(),
                                image,
                            },
                            cx,
                        );
                    }
                    return;
                }
                panel.finish_orbit_load(reference, decoded, generation, cx);
            });
        })
        .detach();
    }

    fn finish_orbit_load(
        &mut self,
        reference: OrbitDocumentRef,
        decoded: Result<(OrbitDocumentView, LoadedBody), String>,
        generation: u64,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(state) = self.orbit.as_mut() else {
            return;
        };
        state.loading = false;
        state.image = None;
        let (preview, inline_urls) = match decoded {
            Err(message) => {
                state.shown = None;
                (
                    PreviewState::Error {
                        path: loading_path(&reference),
                        message,
                    },
                    Vec::new(),
                )
            }
            Ok((view, content)) => {
                let path = document_path(&reference, &view);
                state.shown = Some((view.path.clone(), view.revision));
                match content {
                    Ok(text) => {
                        let urls = if super::file_kind::preview_kind(&path)
                            == super::file_kind::PreviewKind::Markdown
                        {
                            segments(&text)
                                .into_iter()
                                .filter_map(|segment| match segment {
                                    Segment::Image { url, .. } => Some(url),
                                    Segment::Markdown(_) => None,
                                })
                                .collect()
                        } else {
                            Vec::new()
                        };
                        (
                            PreviewState::Loaded {
                                path,
                                raw_contents: text,
                                truncated: false,
                            },
                            urls,
                        )
                    }
                    Err(Ok((image, mime, bytes))) => {
                        state.image = Some((mime, bytes));
                        (PreviewState::Image { path, image }, Vec::new())
                    }
                    Err(Err(message)) => (PreviewState::Error { path, message }, Vec::new()),
                }
            }
        };
        // A refresh reads the pictures again too.
        let stale = std::mem::take(&mut state.inline);
        release_inline(stale, cx);
        self.present(preview, cx);
        for url in inline_urls {
            self.load_inline_image(url, generation, cx);
        }
        cx.notify();
    }

    fn load_inline_image(&mut self, url: String, generation: u64, cx: &mut Context<'_, Self>) {
        let (Some(state), Some(source)) = (self.orbit.as_mut(), self.orbit_source.clone()) else {
            return;
        };
        if state.inline.contains_key(&url) {
            return;
        }
        state.inline.insert(url.clone(), InlineImage::Loading);
        let read = source.load_image(url.clone());
        let svg_renderer = cx.svg_renderer();
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let picture = match read.await {
                Ok((mime, bytes)) => {
                    let kept: Arc<[u8]> = Arc::from(bytes.as_slice());
                    match image_format(mime) {
                        Some(format) => executor
                            .spawn(async move { decode_preview_image(format, bytes, svg_renderer) })
                            .await
                            .map(|image| InlineImage::Ready {
                                image,
                                mime,
                                bytes: kept,
                            })
                            .unwrap_or_else(|| {
                                InlineImage::Failed("This image could not be decoded.".to_owned())
                            }),
                        None => InlineImage::Failed("This image type cannot be shown.".to_owned()),
                    }
                }
                Err(message) => InlineImage::Failed(message),
            };
            let _ = this.update(cx, |panel, cx| {
                let current = panel.preview_generation == generation;
                match panel.orbit.as_mut().filter(|_| current) {
                    Some(state) => {
                        state.inline.insert(url, picture);
                        cx.notify();
                    }
                    None => release_inline(HashMap::from([(url, picture)]), cx),
                }
            });
        })
        .detach();
    }

    /// What the open Orbit document's header says.
    pub(crate) fn orbit_title(&self) -> Option<OrbitTitle> {
        let state = self.orbit.as_ref()?;
        let (path, revision) = match &state.shown {
            Some((path, revision)) => (Some(path.as_str()), u64::try_from(*revision).ok()),
            None => (None, None),
        };
        Some(OrbitTitle {
            label: conn_state::orbit_document_header(&state.reference, path, revision),
            project: state.reference.project().to_string(),
            path: path
                .map(str::trim)
                .filter(|path| !path.is_empty())
                .map_or_else(|| format!("#{}", state.reference.entry()), str::to_owned),
            revision_words: revision.map(|revision| format!("{SEPARATOR}rev {revision}")),
            revision: revision.map(|revision| format!("rev {revision}")),
        })
    }

    /// The read-only header of an Orbit document: `project · path · rev N` and "Read-only".
    /// It is `short` of the room for all of its words: the path and the project end in an
    /// ellipsis then, the revision stays whole.
    pub(crate) fn render_orbit_title(
        &self,
        narrow: bool,
        short: f32,
        window: &Window,
    ) -> AnyElement {
        let Some(title) = self.orbit_title() else {
            return div().into_any_element();
        };
        let muted = to_hsla(self.tokens.muted_foreground);
        let width = |text: &str| text_width(text, UI_TEXT_PX, window.text_style().font(), window);
        let project_room = project_room(width(&title.project), width(&title.path), short);
        let words = h_flex()
            .id("files-orbit-title")
            .flex_1()
            .min_w_0()
            .items_center()
            .overflow_hidden()
            .px(px(TEXT_PAD_PX))
            .text_color(to_hsla(self.tokens.foreground))
            // What is cut off is in the tooltip.
            .conn_tooltip(title.label.clone(), &self.tokens)
            .child(
                div()
                    .id("files-orbit-project")
                    .a11y_group("panel.files.orbit-document.project", title.project.clone())
                    .test_support()
                    .flex_shrink_0()
                    .max_w(px(project_room))
                    .truncate()
                    .child(title.project.clone()),
            )
            .child(div().flex_shrink_0().child(SEPARATOR))
            .child(
                div()
                    .id("files-orbit-path")
                    .a11y_group("panel.files.orbit-document.path", title.path.clone())
                    .test_support()
                    .min_w_0()
                    .flex_shrink(1.0)
                    .overflow_hidden()
                    .text_ellipsis()
                    .child(title.path.clone()),
            )
            .children(title.revision.zip(title.revision_words).map(|(revision, words)| {
                div()
                    .id("files-orbit-revision")
                    .a11y_group("panel.files.orbit-document.revision", revision)
                    .test_support()
                    .flex_shrink_0()
                    .child(words)
            }))
            .test_support();
        let read_only = div()
            .id("files-orbit-readonly")
            .a11y_group("panel.files.orbit-document.read-only", READ_ONLY)
            .test_support()
            .conn_tooltip(READ_ONLY, &self.tokens)
            .flex_shrink_0()
            .px(px(TEXT_PAD_PX))
            .text_color(muted)
            .child(if narrow {
                superhero_icon("superhero/lock.svg", LOCK_PX, muted).into_any_element()
            } else {
                READ_ONLY.into_any_element()
            });
        h_flex()
            .id("files-orbit-header")
            .a11y_group("panel.files.orbit-document.header", title.label)
            .test_support()
            .flex_1()
            .min_w_0()
            .items_center()
            .whitespace_nowrap()
            .text_size(px(UI_TEXT_PX))
            .line_height(px(UI_LINE_HEIGHT_PX))
            .child(words)
            .child(read_only)
            .into_any_element()
    }

    /// Reads the open Orbit document again; it turns while a read is on its way.
    pub(crate) fn render_orbit_refresh(&self, cx: &mut Context<'_, Self>) -> Option<AnyElement> {
        let loading = self.orbit.as_ref()?.loading;
        let label = if loading {
            "Refreshing from Orbit\u{2026}"
        } else {
            "Refresh from Orbit"
        };
        const ID: &str = "files-orbit-refresh";
        let state = BarButtonState::Idle;
        Some(
            chrome::bar_button(ID, &self.tokens, state)
                .test_support()
                .a11y_button("panel.files.orbit-document.refresh", label)
                .conn_tooltip(label, &self.tokens)
                .on_mouse_down(MouseButton::Left, keep_focus)
                .on_click(cx.listener(|this, _, _, cx| this.refresh_orbit_document(cx)))
                .child(spinning_icon(
                    "files-orbit-refresh-spin",
                    chrome::bar_icon(ID, "superhero/refresh.svg", &self.tokens, state),
                    loading,
                ))
                .into_any_element(),
        )
    }

    /// An image document, which opens in the image viewer when clicked.
    pub(crate) fn render_orbit_image(
        &self,
        image: &Arc<RenderImage>,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let name = self
            .orbit
            .as_ref()
            .and_then(|state| state.shown.as_ref())
            .map(|(path, _)| file_name(path))
            .unwrap_or_default();
        div()
            .id("files-orbit-image")
            .a11y_button(
                "panel.files.orbit-document.image",
                format!("Preview {name}"),
            )
            .test_support()
            .cursor_pointer()
            .max_w_full()
            .max_h_full()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    let Some((mime, bytes)) =
                        this.orbit.as_ref().and_then(|state| state.image.clone())
                    else {
                        return;
                    };
                    cx.emit(FilesEvent::OpenImage {
                        name: name.clone(),
                        mime: mime.to_owned(),
                        bytes,
                    });
                }),
            )
            .child(
                img(ImageSource::Render(image.clone()))
                    .object_fit(ObjectFit::Contain)
                    .max_w_full()
                    .max_h_full(),
            )
            .into_any_element()
    }

    /// A Markdown Orbit document with its inline pictures drawn in place.
    pub(crate) fn render_orbit_markdown(
        &self,
        path: &str,
        source: &str,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let muted = to_hsla(self.tokens.muted_foreground);
        let mut column = v_flex().w_full().min_w_0().gap(px(8.0));
        for (index, segment) in segments(source).into_iter().enumerate() {
            column = column.child(match segment {
                Segment::Markdown(text) => {
                    self.render_markdown(&format!("file-preview-{path}-{index}"), &text, cx)
                }
                Segment::Image { alt, url } => {
                    let picture = self.orbit.as_ref().and_then(|state| state.inline.get(&url));
                    let name = if alt.trim().is_empty() {
                        url.rsplit('/').next().unwrap_or(&url).to_owned()
                    } else {
                        alt.clone()
                    };
                    match picture {
                        Some(InlineImage::Ready { image, mime, bytes }) => {
                            let (mime, bytes, opened) = (*mime, bytes.clone(), name.clone());
                            div()
                                .id(("files-orbit-inline-image", index))
                                .a11y_button(
                                    format!("panel.files.orbit-document.inline-image.{index}"),
                                    format!("Preview {name}"),
                                )
                                .test_support()
                                .cursor_pointer()
                                .max_w_full()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |_, _, _, cx| {
                                        cx.stop_propagation();
                                        cx.emit(FilesEvent::OpenImage {
                                            name: opened.clone(),
                                            mime: mime.to_owned(),
                                            bytes: bytes.clone(),
                                        });
                                    }),
                                )
                                .child(
                                    img(ImageSource::Render(image.clone()))
                                        .object_fit(ObjectFit::Contain)
                                        .max_w_full()
                                        .max_h(px(480.0)),
                                )
                                .into_any_element()
                        }
                        Some(InlineImage::Failed(message)) => {
                            let text = format!("Image {name} is unavailable: {message}");
                            div()
                                .id(("files-orbit-inline-image-error", index))
                                .a11y_group(
                                    format!(
                                        "panel.files.orbit-document.inline-image-error.{index}"
                                    ),
                                    text.clone(),
                                )
                                .test_support()
                                .child(muted_message(&text, muted))
                                .into_any_element()
                        }
                        Some(InlineImage::Loading) | None => {
                            muted_message(&format!("Loading image {name}\u{2026}"), muted)
                                .into_any_element()
                        }
                    }
                }
            });
        }
        column.into_any_element()
    }

    /// Test helper: the header text and whether a read is on its way.
    #[doc(hidden)]
    pub fn orbit_header_for_test(&self) -> Option<(String, bool)> {
        let state = self.orbit.as_ref()?;
        let (path, revision) = match &state.shown {
            Some((path, revision)) => (Some(path.as_str()), u64::try_from(*revision).ok()),
            None => (None, None),
        };
        Some((
            conn_state::orbit_document_header(&state.reference, path, revision),
            state.loading,
        ))
    }

    /// Test helper: what the file tab shows (`loading`, `text`, `image` or `error`) with its
    /// text or message.
    #[doc(hidden)]
    pub fn preview_for_test(&self) -> (&'static str, String) {
        match &self.preview {
            PreviewState::Empty => ("empty", String::new()),
            PreviewState::Loading(path) => ("loading", path.clone()),
            PreviewState::Loaded { raw_contents, .. } => ("text", raw_contents.clone()),
            PreviewState::Image { path, .. } => ("image", path.clone()),
            PreviewState::Error { message, .. } => ("error", message.clone()),
            PreviewState::Document { path } => ("document", path.clone()),
        }
    }

    /// Test helper: whether the file tab draws its rendered view (Markdown) now.
    #[doc(hidden)]
    pub fn renders_preview_for_test(&self) -> bool {
        self.render_preview
    }

    /// Test helper: the inline pictures by URL and whether each is ready.
    #[doc(hidden)]
    pub fn inline_images_for_test(&self) -> Vec<(String, &'static str)> {
        let mut out: Vec<_> = self
            .orbit
            .iter()
            .flat_map(|state| state.inline.iter())
            .map(|(url, picture)| {
                let state = match picture {
                    InlineImage::Loading => "loading",
                    InlineImage::Ready { .. } => "ready",
                    InlineImage::Failed(_) => "failed",
                };
                (url.clone(), state)
            })
            .collect();
        out.sort();
        out
    }
}

fn file_name(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_owned()
}

fn release_inline(inline: HashMap<String, InlineImage>, cx: &mut gpui_kit::App) {
    for (_, picture) in inline {
        if let InlineImage::Ready { image, .. } = picture {
            cx.defer(move |cx| cx.drop_image(image, None));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_markdown_around_inline_pictures() {
        let source = "# Plan\n\nIntro.\n![Diagram](orbit://document/orbit/9)\nMiddle\n\n  ![](https://example.com/a.png \"t\")  \n```\n![code](orbit://document/orbit/1)\n```\n![local](./a.png)\n";
        assert_eq!(
            segments(source),
            vec![
                Segment::Markdown("# Plan\n\nIntro.\n".into()),
                Segment::Image {
                    alt: "Diagram".into(),
                    url: "orbit://document/orbit/9".into()
                },
                Segment::Markdown("Middle\n\n".into()),
                Segment::Image {
                    alt: String::new(),
                    url: "https://example.com/a.png".into()
                },
                Segment::Markdown(
                    "```\n![code](orbit://document/orbit/1)\n```\n![local](./a.png)\n".into()
                ),
            ]
        );
        assert_eq!(segments("plain"), vec![Segment::Markdown("plain".into())]);
        assert!(
            segments("![x](conn://document-start)")
                .iter()
                .all(|segment| matches!(segment, Segment::Markdown(_)))
        );
    }

    #[test]
    fn document_paths_keep_orbit_documents_apart_from_files() {
        let doc = OrbitDocumentRef::parse("orbit", "341").expect("a document");
        assert_eq!(loading_path(&doc), "orbit-document://orbit/341");
        let view = |name: &str, media_type: &str| OrbitDocumentView {
            name: name.into(),
            path: format!("Plans/{name}"),
            revision: 1,
            media_type: media_type.into(),
            content: OrbitDocumentContent::Text(String::new()),
        };
        assert_eq!(
            document_path(&doc, &view("Guide.md", "text/markdown")),
            "orbit-document://orbit/341/Guide.md"
        );
        assert_eq!(
            document_path(&doc, &view("notes", "text/markdown")),
            "orbit-document://orbit/341/notes.md"
        );
        assert_eq!(
            document_path(&doc, &view("data", "application/json; charset=utf-8")),
            "orbit-document://orbit/341/data.json"
        );
        assert!(is_orbit_path(&document_path(
            &doc,
            &view("a/b.md", "text/markdown")
        )));
        assert!(!is_orbit_path("src/lib.rs"));
        assert_eq!(
            document_ref_of_url("orbit://document/42/7?version=1"),
            OrbitDocumentRef::parse("42", "7")
        );
        for other in ["conn", "conn-dev", "orbit-dev", "https"] {
            assert_eq!(
                document_ref_of_url(&format!("{other}://document/42/7")),
                None,
                "{other}"
            );
        }
        assert_eq!(document_ref_of_url("conn://document-start"), None);
    }
}

#[cfg(test)]
mod panel_tests {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::rc::Rc;

    use conn_theme::Tokens;
    use gpui_kit::test::TestQueryExt as _;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{Entity, TestAppContext};

    use super::*;

    type Answer = Result<OrbitDocumentView, String>;

    /// A scripted Hub: an answer per entry, a gate that holds an entry's answer back, and a count
    /// of every read.
    #[derive(Default)]
    struct Hub {
        answers: RefCell<HashMap<u64, Answer>>,
        gates: RefCell<HashMap<u64, tokio::sync::oneshot::Receiver<()>>>,
        images: RefCell<HashMap<String, Result<(&'static str, Vec<u8>), String>>>,
        reads: RefCell<Vec<u64>>,
    }

    impl OrbitDocumentSource for Hub {
        fn load(&self, document: OrbitDocumentRef) -> LocalFuture<Answer> {
            self.reads.borrow_mut().push(document.entry());
            let answer = self
                .answers
                .borrow()
                .get(&document.entry())
                .cloned()
                .unwrap_or_else(|| Err("unscripted".to_owned()));
            let gate = self.gates.borrow_mut().remove(&document.entry());
            Box::pin(async move {
                if let Some(gate) = gate {
                    let _ = gate.await;
                }
                answer
            })
        }

        fn load_image(&self, url: String) -> LocalFuture<Result<(&'static str, Vec<u8>), String>> {
            let answer = self
                .images
                .borrow()
                .get(&url)
                .cloned()
                .unwrap_or_else(|| Err("unscripted".to_owned()));
            Box::pin(async move { answer })
        }
    }

    fn text(name: &str, path: &str, revision: i64, body: &str) -> Answer {
        Ok(OrbitDocumentView {
            name: name.into(),
            path: path.into(),
            revision,
            media_type: "text/markdown".into(),
            content: OrbitDocumentContent::Text(body.into()),
        })
    }

    fn png() -> Vec<u8> {
        let picture = image::RgbaImage::from_pixel(4, 3, image::Rgba([200, 10, 10, 255]));
        let mut out = std::io::Cursor::new(Vec::new());
        picture
            .write_to(&mut out, image::ImageFormat::Png)
            .expect("encodes");
        out.into_inner()
    }

    fn doc(entry: u64) -> OrbitDocumentRef {
        OrbitDocumentRef::new("orbit", entry).expect("a document")
    }

    fn open(
        cx: &mut TestAppContext,
        hub: Option<Rc<Hub>>,
    ) -> (gpui_kit::AnyWindowHandle, Entity<FilesPanel>) {
        open_with(cx, hub, Default::default())
    }

    fn open_with(
        cx: &mut TestAppContext,
        hub: Option<Rc<Hub>>,
        options: gpui_kit::WindowOptions,
    ) -> (gpui_kit::AnyWindowHandle, Entity<FilesPanel>) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            let tokens = Tokens::derive(&conn_theme::theme_by_id("dark-ocean").expect("theme"));
            gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| {
                    let mut files = FilesPanel::new(tokens, None, Default::default(), window, cx);
                    // Toggling the Markdown view must not touch the user's saved choices.
                    files.prefs_path = None;
                    if let Some(hub) = hub {
                        files.set_orbit_document_source(hub);
                    }
                    files
                })
            })
            .expect("a window")
        })
    }

    fn events(cx: &mut TestAppContext, files: &Entity<FilesPanel>) -> Rc<RefCell<Vec<FilesEvent>>> {
        let seen = Rc::new(RefCell::new(Vec::new()));
        let sink = seen.clone();
        cx.update(|cx| {
            cx.subscribe(files, move |_, event: &FilesEvent, _| {
                sink.borrow_mut().push(event.clone());
            })
            .detach();
        });
        seen
    }

    #[gpui_kit::test]
    fn a_long_path_ends_in_an_ellipsis_but_the_revision_stays_visible(cx: &mut TestAppContext) {
        use gpui_kit::{Bounds, Point, WindowBounds, px, size};
        let hub = Rc::new(Hub::default());
        let path = "Orbit - Hub and Conn implementation plan/Migration orchestrator guide.md";
        hub.answers.borrow_mut().insert(
            341,
            text("Migration orchestrator guide.md", path, 1, "# Guide\n"),
        );
        // A panel as narrow as the right panel's default width.
        let (window, files) = open_with(
            cx,
            Some(hub),
            gpui_kit::WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    Point::default(),
                    size(px(420.0), px(700.0)),
                ))),
                ..Default::default()
            },
        );
        files.update(cx, |files, cx| files.show_orbit_document(doc(341), cx));
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let header = window.find("files-orbit-header").bounds();
            let shown = window.find_by_label(path).bounds();
            let rev = window.find_by_label("rev 1").bounds();
            assert!(header.size.width <= px(420.0), "{header:?}");
            assert!(rev.size.width > px(0.0), "the revision is drawn");
            // The path gave up width (it would need far more than the header has) ...
            assert!(shown.size.width < px(300.0), "the path shrinks: {shown:?}");
            // ... and the revision follows it, whole and inside the header.
            assert!(rev.origin.x >= shown.origin.x + shown.size.width - px(0.5));
            assert!(
                rev.origin.x + rev.size.width <= header.origin.x + header.size.width,
                "the revision is not cut off: {rev:?} in {header:?}"
            );
        })
        .expect("window");
    }

    #[gpui_kit::test]
    fn opens_read_only_with_header_markdown_toggle_and_fresh_refresh(cx: &mut TestAppContext) {
        let hub = Rc::new(Hub::default());
        let path = "Orbit - Hub and Conn implementation plan/Migration orchestrator guide.md";
        hub.answers.borrow_mut().insert(
            341,
            text(
                "Migration orchestrator guide.md",
                path,
                1,
                "# Guide\n\nStep **one**.\n",
            ),
        );
        let (window, files) = open(cx, Some(hub.clone()));
        files.update(cx, |files, cx| files.show_orbit_document(doc(341), cx));
        cx.run_until_parked();
        files.read_with(cx, |files, _| {
            assert_eq!(
                files.preview_for_test(),
                ("text", "# Guide\n\nStep **one**.\n".into())
            );
            assert_eq!(
                files.orbit_header_for_test(),
                Some((format!("orbit · {path} · rev 1"), false))
            );
            assert_eq!(files.orbit_document(), Some(&doc(341)));
            assert!(files.recent_text.is_empty());
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find_by_label("Read-only").is_some());
            assert!(window.try_find_by_label("Refresh from Orbit").is_some());
            assert!(window.try_find("files-orbit-header").is_some());
            // No breadcrumbs, explorer toggle or file actions for a document from Hub.
            assert!(window.try_find("files-preview-more-btn").is_none());
            assert!(window.try_find("files-toggle-navigator").is_none());
            // The Markdown source/preview switch works as for any Markdown file.
            let before = files.read(cx).renders_preview_for_test();
            assert!(before, "an Orbit document opens rendered");
            window.click("files.preview-render", cx);
            assert_ne!(files.read(cx).renders_preview_for_test(), before);
            window.render_frame(cx);
            window.click("files.preview-render", cx);
            assert_eq!(files.read(cx).renders_preview_for_test(), before);
            // Show source, then close the tab: the document opened again starts rendered.
            window.render_frame(cx);
            window.click("files.preview-render", cx);
            assert!(!files.read(cx).renders_preview_for_test());
        })
        .expect("window");
        files.update(cx, |files, cx| {
            files.release_closed_orbit_document(&doc(341), cx);
            files.show_orbit_document(doc(341), cx);
        });
        cx.run_until_parked();
        files.read_with(cx, |files, _| {
            assert_eq!(files.orbit_document(), Some(&doc(341)));
            assert!(files.renders_preview_for_test(), "reopened rendered");
        });
        // Reopening after the close reads Hub again.
        assert_eq!(*hub.reads.borrow(), [341, 341]);

        // Refresh reads Hub again and shows the new revision.
        hub.answers.borrow_mut().insert(
            341,
            text("Migration orchestrator guide.md", path, 2, "# Guide v2\n"),
        );
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click("files-orbit-refresh", cx);
        })
        .expect("window");
        cx.run_until_parked();
        files.read_with(cx, |files, _| {
            assert_eq!(files.preview_for_test(), ("text", "# Guide v2\n".into()));
            assert_eq!(
                files.orbit_header_for_test(),
                Some((format!("orbit · {path} · rev 2"), false))
            );
        });
        // Opening it again reads it again too: nothing comes from a cache.
        files.update(cx, |files, cx| files.show_orbit_document(doc(341), cx));
        cx.run_until_parked();
        assert_eq!(*hub.reads.borrow(), [341, 341, 341, 341]);
    }

    #[test]
    fn a_project_and_a_path_share_the_room_that_is_short() {
        assert_eq!(project_room(80.0, 200.0, 0.0), 140.0, "more than its 80");
        assert_eq!(project_room(300.0, 200.0, 400.0), 50.0, "half each");
        assert_eq!(
            project_room(300.0, 20.0, 220.0),
            80.0,
            "a short path is whole"
        );
        assert_eq!(project_room(300.0, 200.0, 600.0), 0.0);
    }

    /// However long the project's name, the revision is whole and in sight in every bar, before
    /// and after a refresh, in both views and both themes, and the project and the path are
    /// both there. What is cut off is in the names for screen readers.
    #[gpui_kit::test]
    fn a_long_project_never_pushes_the_revision_out_of_sight(cx: &mut TestAppContext) {
        use gpui_kit::{Bounds, Point, WindowBounds, px, size};
        let longest = "customer-notifications-platform-services-for-every-region-abcde";
        assert_eq!(longest.len(), 63);
        let path = "Plans/Rollout/Migration orchestrator guide.md";
        for (theme, project) in [
            ("dark-ocean", "customer-notifications-platform-services"),
            ("conn-light", "customer-notifications-platform-services"),
            ("dark-ocean", longest),
            ("conn-light", longest),
        ] {
            let hub = Rc::new(Hub::default());
            let answer = |revision| text("Guide.md", path, revision, "# Guide\n");
            hub.answers.borrow_mut().insert(341, answer(128));
            let options = gpui_kit::WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    Point::default(),
                    size(px(360.0), px(500.0)),
                ))),
                ..Default::default()
            };
            let (window, files) = open_with(cx, Some(hub.clone()), options);
            let document = OrbitDocumentRef::new(project, 341).expect("a valid project");
            files.update(cx, |files, cx| {
                let theme = conn_theme::theme_by_id(theme).expect("theme");
                files.set_tokens(Tokens::derive(&theme), cx);
                files.show_orbit_document(document, cx);
            });
            cx.run_until_parked();
            let in_sight = |cx: &mut TestAppContext, revision: &str, width: f32| {
                cx.simulate_window_resize(window, size(px(width), px(500.0)));
                cx.update_window(window, |_, window, cx| {
                    window.render_frame(cx);
                    let natural = text_width(
                        &format!("{SEPARATOR}{revision}"),
                        UI_TEXT_PX,
                        window.text_style().font(),
                        window,
                    );
                    let bar = window.find("files-path").bounds();
                    let title = window.find("files-orbit-title").bounds();
                    let read_only = window.find("files-orbit-readonly").bounds();
                    let shown = window.find_by_label(revision).bounds();
                    let at = format!("{theme} {width}px: {shown:?} in {title:?}");
                    assert!(shown.size.width >= px(natural - 1.0), "cut: {at}");
                    // Inside the padding of the box that clips the title, before the lock.
                    assert!(
                        shown.right() <= title.right() - px(TEXT_PAD_PX - 0.5),
                        "{at}"
                    );
                    assert!(title.right() <= read_only.left() + px(0.5), "{at}");
                    assert!(read_only.right() <= bar.right(), "{at}");
                    let project_at = window.find_by_label(project).bounds();
                    let path_at = window.find_by_label(path).bounds();
                    assert!(project_at.left() >= title.left(), "{at}");
                    assert!(project_at.right() <= path_at.left(), "{at}");
                    assert!(path_at.right() <= shown.left() + px(0.5), "{at}");
                    if width >= 360.0 {
                        for part in [project_at, path_at] {
                            assert!(part.size.width >= px(30.0), "{part:?} {at}");
                        }
                    }
                    assert!(window.try_find_by_label("Read-only").is_some());
                    let label = format!("{project} · {path} · {revision}");
                    assert!(window.try_find_by_label(&label).is_some());
                })
                .expect("window");
            };
            for (source_view, before, after) in [(false, 128, 12_345), (true, 12_345, 987_654)] {
                cx.update_window(window, |_, window, cx| {
                    window.render_frame(cx);
                    if source_view {
                        window.click("files.preview-render", cx);
                    }
                    assert_ne!(files.read(cx).renders_preview_for_test(), source_view);
                    // At 360px the actions are in the bar, as in the narrowest title.
                    assert!(window.try_find("files-file-controls").is_some());
                })
                .expect("window");
                in_sight(cx, &format!("rev {before}"), 360.0);
                hub.answers.borrow_mut().insert(341, answer(after));
                cx.update_window(window, |_, window, cx| {
                    window.click("files-orbit-refresh", cx);
                })
                .expect("window");
                cx.run_until_parked();
                in_sight(cx, &format!("rev {after}"), 360.0);
            }
            for width in 260..=900 {
                in_sight(cx, "rev 987654", width as f32);
            }
        }
    }

    /// Too narrow for its actions, a document has a menu with those alone: they switch the same
    /// view, and nothing of a workspace file is among them. A refresh that answers after another
    /// document opened changes neither that document nor its menu.
    #[gpui_kit::test]
    fn a_narrow_document_has_only_its_view_actions_and_a_late_refresh_changes_no_other(
        cx: &mut TestAppContext,
    ) {
        use gpui_kit::{Bounds, Point, WindowBounds, px, size};
        let hub = Rc::new(Hub::default());
        let path = "Orbit - Hub and Conn implementation plan/Guide.md";
        hub.answers
            .borrow_mut()
            .insert(1, text("Guide.md", path, 1, "# Guide\n"));
        hub.answers
            .borrow_mut()
            .insert(2, text("Other.md", path, 7, "# Other\n"));
        let options = gpui_kit::WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                Point::default(),
                size(px(300.0), px(500.0)),
            ))),
            ..Default::default()
        };
        let (window, files) = open_with(cx, Some(hub.clone()), options);
        files.update(cx, |files, cx| files.show_orbit_document(doc(1), cx));
        cx.run_until_parked();
        let menu_has_only_view_actions = |window: &gpui_kit::Window| {
            for (id, shown) in [
                ("render", true),
                ("copy", true),
                ("attach", false),
                ("browser", false),
                ("open", false),
                ("reveal", false),
                ("copy-relative", false),
                ("copy-full", false),
                ("copy-mention", false),
                ("add-to-chat", false),
            ] {
                let row = gpui_kit::SharedString::from(format!("files-row-menu-{id}"));
                assert_eq!(window.try_find(row).is_some(), shown, "{id}");
            }
        };
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("files.preview-render").is_none());
            assert!(window.try_find_by_label("Read-only").is_some());
            assert!(window.try_find_by_label("rev 1").is_some());
            window.click("files-preview-more-btn", cx);
            menu_has_only_view_actions(window);
            window.click("files-row-menu-render", cx);
            assert!(!files.read(cx).renders_preview_for_test());
            window.render_frame(cx);
        })
        .expect("window");

        // A refresh of the first document is on its way when the second opens.
        let (release, gate) = tokio::sync::oneshot::channel();
        hub.gates.borrow_mut().insert(1, gate);
        hub.answers
            .borrow_mut()
            .insert(1, text("Guide.md", path, 2, "# Guide v2\n"));
        cx.update_window(window, |_, window, cx| {
            window.click("files-orbit-refresh", cx);
            assert!(!files.read(cx).renders_preview_for_test(), "the view stays");
        })
        .expect("window");
        files.update(cx, |files, cx| files.show_orbit_document(doc(2), cx));
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click("files-preview-more-btn", cx);
        })
        .expect("window");
        release.send(()).expect("the first read still waits");
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(files.read(cx).orbit_document(), Some(&doc(2)));
            assert_eq!(
                files.read(cx).preview_for_test(),
                ("text", "# Other\n".into())
            );
            assert!(files.read(cx).renders_preview_for_test());
            assert!(window.try_find_by_label("rev 7").is_some());
            assert!(files.read(cx).more_menu_open(), "its menu stays open");
            menu_has_only_view_actions(window);
        })
        .expect("window");
    }

    #[gpui_kit::test]
    fn a_slow_answer_for_an_older_click_never_replaces_the_newer_document(cx: &mut TestAppContext) {
        let hub = Rc::new(Hub::default());
        hub.answers
            .borrow_mut()
            .insert(1, text("A.md", "A.md", 1, "document A"));
        hub.answers
            .borrow_mut()
            .insert(2, text("B.md", "B.md", 1, "document B"));
        let (release_a, gate_a) = tokio::sync::oneshot::channel();
        hub.gates.borrow_mut().insert(1, gate_a);
        let (_window, files) = open(cx, Some(hub));
        files.update(cx, |files, cx| files.show_orbit_document(doc(1), cx));
        cx.run_until_parked();
        files.read_with(cx, |files, _| {
            assert_eq!(files.preview_for_test().0, "loading");
            assert_eq!(
                files.orbit_header_for_test(),
                Some(("orbit · #1".into(), true))
            );
        });
        files.update(cx, |files, cx| files.show_orbit_document(doc(2), cx));
        cx.run_until_parked();
        let _ = release_a.send(());
        cx.run_until_parked();
        files.read_with(cx, |files, _| {
            assert_eq!(files.preview_for_test(), ("text", "document B".into()));
            assert_eq!(files.orbit_document(), Some(&doc(2)));
            assert_eq!(
                files.orbit_header_for_test(),
                Some(("orbit · B.md · rev 1".into(), false))
            );
        });
        // A workspace file opening afterwards drops the Orbit document.
        files.update(cx, |files, cx| files.show_preview("src/lib.rs".into(), cx));
        files.read_with(cx, |files, _| assert_eq!(files.orbit_document(), None));
    }

    #[gpui_kit::test]
    fn errors_show_inline_in_the_file_tab(cx: &mut TestAppContext) {
        let hub = Rc::new(Hub::default());
        let missing = "This Orbit document does not exist. It may have been archived or deleted.";
        hub.answers.borrow_mut().insert(999, Err(missing.into()));
        hub.answers.borrow_mut().insert(
            5,
            Err("This Orbit document cannot be shown here (application/gzip).".into()),
        );
        hub.answers.borrow_mut().insert(
            6,
            Err("The Orbit Hub is unreachable: connection refused".into()),
        );
        let (window, files) = open(cx, Some(hub));
        for (entry, message) in [
            (999, missing),
            (
                5,
                "This Orbit document cannot be shown here (application/gzip).",
            ),
            (6, "The Orbit Hub is unreachable: connection refused"),
        ] {
            files.update(cx, |files, cx| files.show_orbit_document(doc(entry), cx));
            cx.run_until_parked();
            files.read_with(cx, |files, _| {
                assert_eq!(files.preview_for_test(), ("error", message.to_owned()));
                assert_eq!(
                    files.orbit_header_for_test(),
                    Some((format!("orbit · #{entry}"), false))
                );
            });
            cx.update_window(window, |_, window, cx| {
                window.render_frame(cx);
                assert!(window.try_find_by_label(message).is_some(), "{message}");
                // The refresh button stays, so a retry is one click away.
                assert!(window.try_find("files-orbit-refresh").is_some());
            })
            .expect("window");
        }
        // A window without an Orbit reader says so rather than doing nothing.
        let (_window, bare) = open(cx, None);
        bare.update(cx, |files, cx| files.show_orbit_document(doc(1), cx));
        bare.read_with(cx, |files, _| {
            assert_eq!(
                files.preview_for_test(),
                (
                    "error",
                    "Orbit documents cannot be read in this window.".into()
                )
            );
        });
    }

    #[gpui_kit::test]
    fn image_documents_and_inline_pictures_open_in_the_image_viewer(cx: &mut TestAppContext) {
        let hub = Rc::new(Hub::default());
        hub.answers.borrow_mut().insert(
            9,
            Ok(OrbitDocumentView {
                name: "shot.png".into(),
                path: "Shots/shot.png".into(),
                revision: 4,
                media_type: "image/png".into(),
                content: OrbitDocumentContent::Image {
                    mime: "image/png",
                    bytes: png(),
                },
            }),
        );
        hub.answers.borrow_mut().insert(
            10,
            text(
                "Plan.md",
                "Plan.md",
                1,
                "# Plan\n\n![Shot](orbit://document/orbit/9)\n\n![Gone](https://example.invalid/x.png)\n",
            ),
        );
        hub.images
            .borrow_mut()
            .insert("orbit://document/orbit/9".into(), Ok(("image/png", png())));
        hub.images.borrow_mut().insert(
            "https://example.invalid/x.png".into(),
            Err("not found".into()),
        );
        let (window, files) = open(cx, Some(hub));
        let seen = events(cx, &files);
        files.update(cx, |files, cx| files.show_orbit_document(doc(9), cx));
        cx.run_until_parked();
        files.read_with(cx, |files, _| {
            assert_eq!(files.preview_for_test().0, "image");
            assert_eq!(
                files.orbit_header_for_test(),
                Some(("orbit · Shots/shot.png · rev 4".into(), false))
            );
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click("files-orbit-image", cx);
        })
        .expect("window");
        let opened = |seen: &Rc<RefCell<Vec<FilesEvent>>>| {
            seen.borrow()
                .iter()
                .filter_map(|event| match event {
                    FilesEvent::OpenImage { name, mime, bytes } => {
                        Some((name.clone(), mime.clone(), bytes.len()))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            opened(&seen),
            [("shot.png".into(), "image/png".into(), png().len())]
        );

        files.update(cx, |files, cx| {
            files.show_orbit_document(doc(10), cx);
        });
        cx.run_until_parked();
        files.update(cx, |files, cx| {
            files.render_preview = true;
            cx.notify();
        });
        files.read_with(cx, |files, _| {
            assert_eq!(
                files.inline_images_for_test(),
                [
                    ("https://example.invalid/x.png".into(), "failed"),
                    ("orbit://document/orbit/9".into(), "ready"),
                ]
            );
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window
                    .try_find_by_label("Image Gone is unavailable: not found")
                    .is_some()
            );
            window.click(("files-orbit-inline-image", 1usize), cx);
        })
        .expect("window");
        assert_eq!(
            opened(&seen).last(),
            Some(&("Shot".into(), "image/png".into(), png().len()))
        );
    }
}
