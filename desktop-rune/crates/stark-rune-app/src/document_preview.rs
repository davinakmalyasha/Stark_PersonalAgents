//! Document preview for uploaded attachments.
//!
//! Office files are parsed by the server (`stark-tools::preview_document`), so
//! the UI only receives structured text: DOCX paragraphs, XLSX rows, PDF pages
//! or plain source. The sheet follows the settings/modal language and keeps
//! code and spreadsheet rows virtualized, the same way the transcript does.

use rune::{col, row, text, El, ScrollSpec, TextStyle};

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
    Docx {
        paragraphs: Vec<String>,
    },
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

fn extension(name: &str) -> String {
    name.rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .unwrap_or_default()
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
            DocumentBody::Docx { paragraphs } => docx_body(paragraphs),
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
}
