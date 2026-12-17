//! Document preview for uploaded attachments.
//!
//! Office files are parsed by the server (`stark-tools::preview_document`), so
//! the UI only receives structured text: DOCX paragraphs, XLSX rows, PDF pages
//! or plain source. The sheet follows the settings/modal language and keeps
//! code and spreadsheet rows virtualized, the same way the transcript does.

use std::rc::Rc;

use rune::{col, row, text, El, GrowthSpec, ScrollSpec, TextStyle};

use crate::chats::ChatAttachment;
use crate::rune_transcript::{RuneTranscriptState, Thread, TranscriptHost};

/// One parsed attachment.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DocumentPreview {
    pub name: String,
    pub mime: String,
    pub body: DocumentBody,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub enum DocumentBody {
    #[default]
    Unsupported,
    Text {
        content: String,
        language: String,
        truncated: bool,
    },
    Docx {
        paragraphs: Vec<String>,
    },
    Xlsx {
        sheet: String,
        rows: Vec<Vec<String>>,
    },
    Pdf {
        pages: Vec<DocumentPage>,
        page_count: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DocumentPage {
    pub number: usize,
    pub text: String,
}

/// Per-thread preview request. `file` is present from the first frame so the
/// sheet can show its header while the server parses.
#[derive(Default)]
pub struct AttachmentDocumentState {
    pub file: Option<ChatAttachment>,
    pub preview: Option<DocumentPreview>,
    pub loading: bool,
    pub error: Option<String>,
    pub inbox: Option<std::sync::mpsc::Receiver<Result<DocumentPreview, String>>>,
}

impl std::fmt::Debug for AttachmentDocumentState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AttachmentDocumentState")
            .field("file", &self.file.as_ref().map(|file| file.name.as_str()))
            .field("preview", &self.preview)
            .field("loading", &self.loading)
            .field("error", &self.error)
            .field("inbox", &self.inbox.is_some())
            .finish()
    }
}

impl Clone for AttachmentDocumentState {
    fn clone(&self) -> Self {
        Self {
            file: self.file.clone(),
            preview: self.preview.clone(),
            loading: self.loading,
            error: self.error.clone(),
            inbox: None,
        }
    }
}

impl AttachmentDocumentState {
    pub fn is_open(&self) -> bool {
        self.file.is_some()
    }

    pub fn close(&mut self) {
        *self = Self::default();
    }
}

/// Formats the preview understands. Unknown binaries keep the download chip.
pub fn is_previewable(file: &ChatAttachment) -> bool {
    matches!(
        extension(&file.name).as_str(),
        "docx"
            | "xlsx"
            | "pdf"
            | "txt"
            | "md"
            | "log"
            | "json"
            | "csv"
            | "rs"
            | "ts"
            | "tsx"
            | "js"
            | "jsx"
            | "py"
            | "html"
            | "css"
            | "yaml"
            | "yml"
            | "toml"
            | "sh"
            | "ps1"
            | "sql"
            | "xml"
    )
}

fn extension(name: &str) -> String {
    name.rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .unwrap_or_default()
}

/// Start one preview fetch. The result lands in `document.inbox` for [`poll`].
#[cfg_attr(target_arch = "wasm32", allow(unused_variables))]
pub fn start(thread: &mut RuneTranscriptState, file: ChatAttachment) {
    if thread.document.inbox.is_some() {
        return;
    }
    let mut state = AttachmentDocumentState {
        file: Some(file.clone()),
        loading: true,
        ..Default::default()
    };
    if file.id.trim().is_empty()
        || thread.workspace_id.trim().is_empty()
        || thread.chat_id.trim().is_empty()
    {
        state.loading = false;
        state.error = Some("This file has not finished uploading yet.".to_string());
        thread.document = state;
        return;
    }
    let path = format!(
        "/api/workspaces/{}/chats/{}/attachments/{}/preview",
        thread.workspace_id, thread.chat_id, file.id
    );
    let host = thread.api_host.clone();
    let port = thread.api_port;
    let fallback_name = file.name.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    state.inbox = Some(rx);
    thread.document = state;
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || {
        let result = crate::transport::get_json(&host, port, &path)
            .and_then(|value| parse(value, &fallback_name));
        let _ = tx.send(result);
    });
    #[cfg(target_arch = "wasm32")]
    wasm_bindgen_futures::spawn_local(async move {
        let result = crate::transport::fetch_json(&path)
            .await
            .and_then(|value| parse(value, &fallback_name));
        let _ = tx.send(result);
    });
}

/// Drain one thread's preview request.
pub fn poll(thread: &mut RuneTranscriptState, tx: &mut rune::Tx) -> bool {
    let Some(rx) = thread.document.inbox.as_ref() else {
        return false;
    };
    match rx.try_recv() {
        Ok(result) => {
            thread.document.inbox = None;
            thread.document.loading = false;
            match result {
                Ok(preview) => {
                    thread.document.preview = Some(preview);
                    thread.document.error = None;
                }
                Err(message) => thread.document.error = Some(message),
            }
            true
        }
        Err(std::sync::mpsc::TryRecvError::Empty) => {
            tx.wake_after(std::time::Duration::from_millis(100));
            false
        }
        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
            thread.document.inbox = None;
            thread.document.loading = false;
            thread.document.error = Some("The preview request stopped.".to_string());
            true
        }
    }
}

fn parse(value: serde_json::Value, fallback_name: &str) -> Result<DocumentPreview, String> {
    if let Some(error) = value.get("error").and_then(serde_json::Value::as_str) {
        return Err(error.to_string());
    }
    let name = value
        .get("name")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(fallback_name)
        .to_string();
    let mime = value
        .get("mime")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string();
    let body = match value
        .get("kind")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unsupported")
    {
        "text" => DocumentBody::Text {
            content: value
                .get("content")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string(),
            language: value
                .get("language")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("text")
                .to_string(),
            truncated: value
                .get("truncated")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
        },
        "docx" => DocumentBody::Docx {
            paragraphs: strings(value.get("paragraphs")),
        },
        "xlsx" => DocumentBody::Xlsx {
            sheet: value
                .get("sheet")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("Sheet1")
                .to_string(),
            rows: value
                .get("rows")
                .and_then(serde_json::Value::as_array)
                .map(|rows| rows.iter().map(|row| strings(Some(row))).collect())
                .unwrap_or_default(),
        },
        "pdf" => {
            let pages = value
                .get("pages")
                .and_then(serde_json::Value::as_array)
                .map(|pages| {
                    pages
                        .iter()
                        .filter_map(|page| {
                            Some(DocumentPage {
                                number: page
                                    .get("number")
                                    .and_then(serde_json::Value::as_u64)
                                    .unwrap_or(0) as usize,
                                text: page.get("text")?.as_str()?.to_string(),
                            })
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let page_count = value
                .get("page_count")
                .and_then(serde_json::Value::as_u64)
                .map(|count| count as usize)
                .unwrap_or(pages.len());
            DocumentBody::Pdf { pages, page_count }
        }
        _ => DocumentBody::Unsupported,
    };
    Ok(DocumentPreview { name, mime, body })
}

fn strings(value: Option<&serde_json::Value>) -> Vec<String> {
    value
        .and_then(serde_json::Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|item| item.as_str().unwrap_or_default().to_string())
                .collect()
        })
        .unwrap_or_default()
}

fn ink(hex: &'static str) -> rune::Color {
    rune::color::hex(hex).unwrap_or(rune::Color::BLACK)
}

fn rgba(r: f32, g: f32, b: f32, a: f32) -> rune::Color {
    rune::Color { r, g, b, a }
}

fn style(size: f32, weight: f32) -> TextStyle {
    TextStyle::new(size, weight)
}

fn document_kind(file: &ChatAttachment) -> &'static str {
    match extension(&file.name).as_str() {
        "docx" => "Word document",
        "xlsx" => "Excel workbook",
        "pdf" => "PDF document",
        "md" => "Markdown",
        "csv" => "CSV",
        "json" => "JSON",
        "rs" | "ts" | "tsx" | "js" | "jsx" | "py" | "html" | "css" | "yaml" | "yml" | "toml"
        | "sh" | "ps1" | "sql" | "xml" => "Source file",
        _ if file.file_type.starts_with("text/") => "Text",
        _ => "Attachment",
    }
}

fn file_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

/// The full-window preview sheet. Mounted at the shell or transcript root so
/// the card's clipping never cuts it.
pub fn sheet<S: TranscriptHost + 'static>(
    state: &AttachmentDocumentState,
    which: Thread,
    width: f32,
    height: f32,
) -> El {
    let Some(file) = state.file.as_ref() else {
        return rune::el().key("document-preview-empty");
    };
    let card_w = 860.0_f32.min((width - 32.0).max(0.0));
    let desired_h = match state.preview.as_ref().map(|preview| &preview.body) {
        Some(DocumentBody::Docx { paragraphs }) => 190.0 + paragraphs.len() as f32 * 34.0,
        Some(DocumentBody::Unsupported) => 320.0,
        _ => 640.0,
    };
    let card_h = desired_h.clamp(320.0, 640.0).min((height - 40.0).max(0.0));
    let meta = format!(
        "{}{}",
        document_kind(file),
        if file.size > 0 {
            format!(" · {}", file_size(file.size))
        } else {
            String::new()
        }
    );
    let head = row()
        .key("document-preview-head")
        .w_full()
        .items_center()
        .gap(12.0)
        .px(18.0)
        .py(14.0)
        .border_sides([0.0, 0.0, 1.0, 0.0], rgba(1.0, 1.0, 1.0, 0.08))
        .border_layout()
        .child(
            rune::el()
                .key("document-preview-icon-box")
                .size(34.0, 34.0)
                .center()
                .radius(8.0)
                .fill(rgba(1.0, 1.0, 1.0, 0.04))
                .border(1.0, rgba(1.0, 1.0, 1.0, 0.09))
                .border_layout()
                .child(
                    rune::el()
                        .size(17.0, 17.0)
                        .inert()
                        .shape(crate::lucide_file_text(17.0, ink("#d4d4d8"))),
                ),
        )
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .child(
                    text(file.name.clone())
                        .key("document-preview-title")
                        .w_full()
                        .truncate()
                        .help_when_truncated(file.name.clone())
                        .font(style(13.5, 550.0))
                        .color(ink("#f4f4f5")),
                )
                .child(
                    text(meta)
                        .key("document-preview-meta")
                        .mt(2.0)
                        .font(style(10.5, 400.0))
                        .color(ink("#71717a")),
                ),
        )
        .child(
            rune::el()
                .key("document-preview-close")
                .role("button")
                .focusable(true)
                .label("Close preview")
                .size(28.0, 28.0)
                .center()
                .radius(6.0)
                .hover(rgba(1.0, 1.0, 1.0, 0.05))
                .hover_group()
                .on_press(move |s: &mut S| s.thread_mut(which).document.close())
                .child({
                    let mut stack = rune::el().size(16.0, 16.0).inert().child(
                        rune::el().size(16.0, 16.0).inert().shape(crate::lucide_x(
                            16.0,
                            2.0,
                            ink("#a1a1aa"),
                        )),
                    );
                    stack = stack.child(
                        rune::el()
                            .size(16.0, 16.0)
                            .absolute(0.0, 0.0)
                            .inert()
                            .group_opacity(0.0, 1.0)
                            .shape(crate::lucide_x(16.0, 2.0, ink("#e4e4e7"))),
                    );
                    stack
                }),
        );

    let body = if state.loading {
        col()
            .key("document-preview-loading")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .items_center()
            .justify_center()
            .child(
                text("Loading preview…".to_string())
                    .font(style(12.0, 400.0))
                    .color(ink("#71717a")),
            )
    } else if let Some(error) = &state.error {
        col()
            .key("document-preview-error")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .items_center()
            .justify_center()
            .px(24.0)
            .child(
                text(error.clone())
                    .wrap()
                    .font(style(12.0, 400.0))
                    .color(ink("#fca5a5")),
            )
    } else if let Some(preview) = &state.preview {
        match &preview.body {
            DocumentBody::Text {
                content,
                language,
                truncated,
            } => code_body::<S>(content, language, *truncated),
            DocumentBody::Docx { paragraphs } => docx_body(paragraphs),
            DocumentBody::Xlsx { sheet, rows } => xlsx_body::<S>(sheet, rows),
            DocumentBody::Pdf { pages, page_count } => pdf_body::<S>(pages, *page_count),
            DocumentBody::Unsupported => unsupported_body(),
        }
    } else {
        col()
            .key("document-preview-empty-body")
            .w_full()
            .grow(1.0)
            .items_center()
            .justify_center()
            .child(
                text("No preview available.".to_string())
                    .font(style(12.0, 400.0))
                    .color(ink("#71717a")),
            )
    };

    let card = col()
        .key("document-preview-card")
        .w(card_w)
        .h(card_h)
        .radius(16.0)
        .fill(ink("#09090b"))
        .border(1.0, ink("#262626"))
        .border_layout()
        .clip_rounded(16.0)
        .box_shadow(rune::Shadow {
            x: 0.0,
            y: 25.0,
            blur: 50.0,
            spread: -12.0,
            color: rgba(0.0, 0.0, 0.0, 0.5),
            inset: false,
        })
        .hover_motion_within(crate::motion::HOVER, crate::motion::HOVER)
        .modal(true, move |s: &mut S| s.thread_mut(which).document.close())
        .transition(crate::motion::modal_enter())
        .child(head)
        .child(body);

    let backdrop = rune::el()
        .key("document-preview-backdrop")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .fill(rgba(0.0, 0.0, 0.0, 0.70))
        .backdrop_blur(12.0)
        .transition(crate::motion::backdrop_enter());

    rune::el()
        .key("document-preview-overlay")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .center()
        .px(16.0)
        .py(16.0)
        .child(backdrop)
        .child(card)
}

fn code_body<S: 'static>(content: &str, language: &str, truncated: bool) -> El {
    let lines: Rc<Vec<String>> = Rc::new(content.lines().map(str::to_string).collect());
    let count = lines.len().max(1);
    let build_lines = lines.clone();
    let mut body = col()
        .key("document-preview-text")
        .w_full()
        .grow(1.0)
        .min_h(0.0);
    body = body.child(
        row()
            .key("document-preview-text-head")
            .w_full()
            .items_center()
            .justify_between()
            .px(18.0)
            .pt(10.0)
            .pb(6.0)
            .child(
                text(language.to_uppercase())
                    .font({
                        let mut style = style(9.0, 550.0);
                        style.tracking = 0.5;
                        style
                    })
                    .color(ink("#52525b")),
            )
            .child(if truncated {
                text("Preview truncated".to_string())
                    .font(style(10.0, 400.0))
                    .color(ink("#a1a1aa"))
            } else {
                text(String::new()).font(style(10.0, 400.0))
            }),
    );
    let stack = col()
        .key("document-preview-code-stack")
        .w_full()
        .growth(GrowthSpec::default())
        .virtual_rows(
            count,
            18.0,
            move |_s: &S, index| std::borrow::Cow::Owned(format!("document-line-{index}")),
            move |_s: &S, index| {
                let line = build_lines.get(index).cloned().unwrap_or_default();
                row()
                    .key(format!("document-line-{index}"))
                    .w_full()
                    .h(18.0)
                    .items_center()
                    .gap(10.0)
                    .child(
                        text(format!("{:>4}", index + 1))
                            .w(32.0)
                            .font(crate::motion::tabular({
                                let mut style = TextStyle::new(9.5, 400.0).mono();
                                style.line_height = 18.0;
                                style
                            }))
                            .color(ink("#3f3f46")),
                    )
                    .child(
                        text(line)
                            .grow(1.0)
                            .min_w(0.0)
                            .truncate()
                            .font({
                                let mut style = TextStyle::new(11.5, 400.0).mono();
                                style.line_height = 18.0;
                                style
                            })
                            .color(ink("#d4d4d8")),
                    )
            },
        );
    body = body.child(
        col()
            .key("document-preview-code")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .scroll(ScrollSpec {
                stick_bottom: false,
            })
            .scroll_edge_fade(18.0)
            .px(10.0)
            .pb(12.0)
            .child(stack),
    );
    body
}

fn docx_body(paragraphs: &[String]) -> El {
    let mut body = col()
        .key("document-preview-docx")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .scroll_edge_fade(18.0)
        .px(28.0)
        .py(20.0)
        .gap(10.0);
    if paragraphs
        .iter()
        .all(|paragraph| paragraph.trim().is_empty())
    {
        body = body.child(
            text("This document has no text.".to_string())
                .font(style(12.0, 400.0))
                .color(ink("#71717a")),
        );
    } else {
        for (index, paragraph) in paragraphs.iter().enumerate() {
            if paragraph.trim().is_empty() {
                body = body.child(rune::el().key(format!("document-docx-gap-{index}")).h(4.0));
                continue;
            }
            body = body.child(
                text(paragraph.clone())
                    .key(format!("document-docx-p-{index}"))
                    .w_full()
                    .wrap()
                    .font({
                        let mut style = style(13.0, 400.0);
                        style.line_height = 21.0;
                        style
                    })
                    .color(ink("#d4d4d8")),
            );
        }
    }
    body
}

fn xlsx_body<S: 'static>(sheet: &str, rows: &[Vec<String>]) -> El {
    let rows: Rc<Vec<Vec<String>>> = Rc::new(rows.to_vec());
    let count = rows.len().max(1);
    let build_rows = rows.clone();
    let mut body = col()
        .key("document-preview-xlsx")
        .w_full()
        .grow(1.0)
        .min_h(0.0);
    body = body.child(
        row()
            .key("document-preview-xlsx-head")
            .w_full()
            .items_center()
            .justify_between()
            .px(18.0)
            .pt(10.0)
            .pb(6.0)
            .child(
                text(sheet.to_uppercase())
                    .font({
                        let mut style = style(9.0, 550.0);
                        style.tracking = 0.5;
                        style
                    })
                    .color(ink("#52525b")),
            )
            .child(
                text(format!("{} rows", rows.len()))
                    .font(style(10.0, 400.0))
                    .color(ink("#71717a")),
            ),
    );
    let stack = col()
        .key("document-preview-sheet-stack")
        .w_full()
        .growth(GrowthSpec::default())
        .virtual_rows(
            count,
            28.0,
            move |_s: &S, index| std::borrow::Cow::Owned(format!("document-row-{index}")),
            move |_s: &S, index| {
                let cells = build_rows.get(index).cloned().unwrap_or_default();
                let header = index == 0;
                let mut line = row()
                    .key(format!("document-row-{index}"))
                    .w_full()
                    .h(28.0)
                    .items_center()
                    .border_sides([0.0, 0.0, 1.0, 0.0], rgba(1.0, 1.0, 1.0, 0.06))
                    .border_layout()
                    .fill(if header {
                        rgba(1.0, 1.0, 1.0, 0.04)
                    } else {
                        rgba(0.0, 0.0, 0.0, 0.0)
                    });
                for column in 0..8 {
                    let value = cells.get(column).cloned().unwrap_or_default();
                    line = line.child(
                        text(value)
                            .key(format!("document-cell-{index}-{column}"))
                            .grow(1.0)
                            .min_w(0.0)
                            .truncate()
                            .px(8.0)
                            .font(style(10.5, if header { 550.0 } else { 400.0 }))
                            .color(ink(if header { "#e4e4e7" } else { "#c9c9d1" })),
                    );
                }
                line
            },
        );
    body = body.child(
        col()
            .key("document-preview-sheet")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .scroll(ScrollSpec {
                stick_bottom: false,
            })
            .scroll_edge_fade(18.0)
            .px(12.0)
            .pb(12.0)
            .child(stack),
    );
    body
}

fn pdf_body<S: 'static>(pages: &[DocumentPage], page_count: usize) -> El {
    let pages: Rc<Vec<DocumentPage>> = Rc::new(pages.to_vec());
    let count = pages.len().max(1);
    let build_pages = pages.clone();
    let mut body = col()
        .key("document-preview-pdf")
        .w_full()
        .grow(1.0)
        .min_h(0.0);
    body = body.child(
        text(format!(
            "{page_count} page{}",
            if page_count == 1 { "" } else { "s" }
        ))
        .key("document-preview-pdf-count")
        .w_full()
        .px(18.0)
        .pt(10.0)
        .pb(6.0)
        .font(style(10.0, 400.0))
        .color(ink("#71717a")),
    );
    let stack = col()
        .key("document-preview-pages-stack")
        .w_full()
        .growth(GrowthSpec::default())
        .virtual_rows(
            count,
            220.0,
            move |_s: &S, index| std::borrow::Cow::Owned(format!("document-page-{index}")),
            move |_s: &S, index| {
                let page = build_pages.get(index).cloned().unwrap_or_default();
                col()
                    .key(format!("document-page-{index}"))
                    .w_full()
                    .gap(6.0)
                    .pb(16.0)
                    .child(
                        text(format!("Page {}", page.number))
                            .font({
                                let mut style = style(9.5, 550.0);
                                style.tracking = 0.5;
                                style
                            })
                            .color(ink("#52525b")),
                    )
                    .child(
                        text(page.text)
                            .w_full()
                            .wrap()
                            .font({
                                let mut style = style(11.5, 400.0);
                                style.line_height = 18.0;
                                style
                            })
                            .color(ink("#c9c9d1")),
                    )
            },
        );
    body = body.child(
        col()
            .key("document-preview-pages")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .scroll(ScrollSpec {
                stick_bottom: false,
            })
            .scroll_edge_fade(18.0)
            .px(18.0)
            .pb(16.0)
            .child(stack),
    );
    body
}

fn unsupported_body() -> El {
    col()
        .key("document-preview-unsupported")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .items_center()
        .justify_center()
        .px(24.0)
        .child(
            text(
                "This file type has no in-app preview. Download it to open it in its editor."
                    .to_string(),
            )
            .wrap()
            .font(style(12.0, 400.0))
            .color(ink("#71717a")),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Cx, Env, Runtime};

    struct Host {
        transcript: RuneTranscriptState,
    }

    impl TranscriptHost for Host {
        fn thread(&self, _which: Thread) -> &RuneTranscriptState {
            &self.transcript
        }
        fn thread_mut(&mut self, _which: Thread) -> &mut RuneTranscriptState {
            &mut self.transcript
        }
    }

    fn host() -> Host {
        let mut transcript = RuneTranscriptState::empty_home();
        transcript.document = AttachmentDocumentState {
            file: Some(ChatAttachment {
                id: "a1".to_string(),
                name: "report.docx".to_string(),
                file_type:
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
                        .to_string(),
                size: 2048,
                ..ChatAttachment::default()
            }),
            preview: Some(DocumentPreview {
                name: "report.docx".to_string(),
                mime: "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
                    .to_string(),
                body: DocumentBody::Docx {
                    paragraphs: vec!["Report".to_string(), "one".to_string()],
                },
            }),
            ..Default::default()
        };
        Host { transcript }
    }

    fn view(s: &Host, _: &mut Cx<Host>) -> El {
        sheet::<Host>(&s.transcript.document, Thread::Main, 1280.0, 900.0)
    }

    #[test]
    fn parses_office_and_text_payloads() {
        let docx = parse(
            serde_json::json!({
                "kind": "docx",
                "name": "a.docx",
                "mime": "application/docx",
                "paragraphs": ["Title", "Body"]
            }),
            "a.docx",
        )
        .unwrap();
        assert_eq!(
            docx.body,
            DocumentBody::Docx {
                paragraphs: vec!["Title".into(), "Body".into()]
            }
        );

        let xlsx = parse(
            serde_json::json!({
                "kind": "xlsx",
                "rows": [["name", "count"], ["alpha", "2"]],
                "sheet": "Sheet1"
            }),
            "a.xlsx",
        )
        .unwrap();
        assert_eq!(
            xlsx.body,
            DocumentBody::Xlsx {
                sheet: "Sheet1".into(),
                rows: vec![
                    vec!["name".into(), "count".into()],
                    vec!["alpha".into(), "2".into()]
                ],
            }
        );

        let text = parse(
            serde_json::json!({
                "kind": "text",
                "content": "fn main() {}\n",
                "language": "rust",
                "truncated": false
            }),
            "main.rs",
        )
        .unwrap();
        assert_eq!(
            text.body,
            DocumentBody::Text {
                content: "fn main() {}\n".into(),
                language: "rust".into(),
                truncated: false
            }
        );
    }

    #[test]
    fn previewable_extensions_are_case_insensitive() {
        for name in ["a.docx", "B.XLSX", "c.Pdf", "d.rs", "e.md"] {
            let file = ChatAttachment {
                name: name.to_string(),
                ..ChatAttachment::default()
            };
            assert!(is_previewable(&file), "{name}");
        }
        assert!(!is_previewable(&ChatAttachment {
            name: "app.exe".to_string(),
            ..ChatAttachment::default()
        }));
    }

    #[test]
    fn sheet_mounts_header_body_and_close() {
        let env = Env::new(true, 1.0);
        let mut rt = Runtime::new(host(), view, (1280.0, 900.0), env);
        rt.frame(0.0);
        assert!(rt.find("document-preview-card").is_some());
        assert!(rt.find("document-preview-title").is_some());
        assert!(rt.find("document-preview-docx").is_some());
        assert!(rt.find("document-docx-p-0").is_some());
        let (x, y) = rt.find("document-preview-close").expect("close");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert!(!rt.state.transcript.document.is_open());
    }

    #[test]
    fn code_preview_virtualizes_a_large_file() {
        let mut h = host();
        let content = (0..2_000)
            .map(|index| format!("line {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        h.transcript.document.preview = Some(DocumentPreview {
            name: "main.rs".to_string(),
            mime: "text/plain".to_string(),
            body: DocumentBody::Text {
                content,
                language: "rust".to_string(),
                truncated: false,
            },
        });
        let env = Env::new(true, 1.0);
        let mut rt = Runtime::new(h, view, (1280.0, 900.0), env);
        rt.frame(0.0);
        assert!(rt.find("document-preview-code").is_some());
        assert!(rt.find("document-line-0").is_some());
        assert!(
            rt.find("document-line-1999").is_none(),
            "offscreen rows stay unmounted"
        );
    }

    #[test]
    fn start_fetches_preview_over_the_socket() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let timeout = Some(std::time::Duration::from_secs(10));
            let _ = sock.set_read_timeout(timeout);
            let _ = sock.set_write_timeout(timeout);
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                match sock.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        raw.extend_from_slice(&buf[..n]);
                        if let Some(head_end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&raw[..head_end]).to_string();
                            let len = head
                                .lines()
                                .find_map(|line| line.strip_prefix("Content-Length: "))
                                .and_then(|v| v.parse::<usize>().ok())
                                .unwrap_or(0);
                            if raw.len() >= head_end + 4 + len {
                                break;
                            }
                        }
                    }
                }
            }
            let request = String::from_utf8_lossy(&raw).to_string();
            assert!(
                request.contains("/attachments/att-1/preview"),
                "preview endpoint hit: {request}"
            );
            let body = r#"{"kind":"text","name":"main.rs","mime":"text/rust","content":"fn main() {}\n","language":"rust","truncated":false}"#;
            let _ = sock.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            );
        });
        let mut thread = RuneTranscriptState::new_empty();
        thread.workspace_id = "ws-1".to_string();
        thread.chat_id = "chat-1".to_string();
        thread.api_host = "127.0.0.1".to_string();
        thread.api_port = port;
        let file = ChatAttachment {
            id: "att-1".to_string(),
            name: "main.rs".to_string(),
            file_type: "text/rust".to_string(),
            size: 13,
            ..ChatAttachment::default()
        };
        super::start(&mut thread, file);
        let mut tx = rune::Tx::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while thread.document.preview.is_none() {
            super::poll(&mut thread, &mut tx);
            assert!(
                std::time::Instant::now() < deadline,
                "preview fetch never landed (error={:?})",
                thread.document.error
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(thread.document.is_open(), "sheet open with the preview");
        match &thread.document.preview.expect("preview").body {
            DocumentBody::Text { content, .. } => assert_eq!(content, "fn main() {}\n"),
            other => panic!("expected text body, got {other:?}"),
        }
    }
}
