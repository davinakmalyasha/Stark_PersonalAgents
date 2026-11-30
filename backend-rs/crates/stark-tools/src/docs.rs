use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use serde_json::Value;
use zip::write::SimpleFileOptions;

use crate::paths::resolve_workspace_path;
use crate::{ToolContext, ToolErrorClass, ToolOutcome};

const MAX_PDF_PAGE_CHARS: usize = 3_000;
const MAX_PDF_CHARS: usize = 50_000;

pub async fn read_pdf(ctx: &ToolContext, args: &Value) -> ToolOutcome {
    let file_path = args
        .get("file_path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if file_path.is_empty() {
        return ToolOutcome::err_class(ToolErrorClass::Args, "Error: file_path is required");
    }
    let path = match input_path(ctx, file_path) {
        Ok(path) => path,
        Err(error) => {
            return ToolOutcome::err_class(ToolErrorClass::Args, format!("Error: {error}"));
        }
    };
    if !path.is_file() {
        return ToolOutcome::err_class(
            ToolErrorClass::Args,
            format!("Error: File not found: {file_path}"),
        );
    }
    if !path
        .extension()
        .and_then(|value| value.to_str())
        .is_some_and(|value| value.eq_ignore_ascii_case("pdf"))
    {
        return ToolOutcome::err_class(
            ToolErrorClass::Args,
            format!("Error: Not a PDF file: {file_path}"),
        );
    }
    let pages = match pdf_extract::extract_text_by_pages(&path) {
        Ok(pages) => pages,
        Err(error) => {
            return ToolOutcome::err_class(
                ToolErrorClass::Tool,
                format!("Error reading PDF: {error}"),
            );
        }
    };
    let page_numbers = args
        .get("page_numbers")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let max_pages = args.get("max_pages").and_then(Value::as_u64).unwrap_or(20) as usize;
    let selected: Vec<usize> = if page_numbers.is_empty() {
        let limit = if max_pages == 0 {
            pages.len()
        } else {
            max_pages
        };
        (0..pages.len().min(limit)).collect()
    } else {
        match parse_pages(page_numbers) {
            Ok(pages) => pages,
            Err(error) => return ToolOutcome::err_class(ToolErrorClass::Args, error),
        }
    };
    let mut output = vec![format!(
        "PDF: {} ({} pages)",
        path.file_name()
            .and_then(|value| value.to_str())
            .unwrap_or(file_path),
        pages.len()
    )];
    for page in selected {
        let Some(text) = pages.get(page) else {
            break;
        };
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        output.push(format!("--- Page {} ---", page + 1));
        output.push(clip_page(text));
    }
    let mut result = output.join("\n");
    if result.len() > MAX_PDF_CHARS {
        let head: String = result.chars().take(MAX_PDF_CHARS / 2).collect();
        let tail: String = result
            .chars()
            .rev()
            .take(MAX_PDF_CHARS / 2)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        result = format!("{head}\n...[large PDF truncated]...\n{tail}");
    }
    if result.trim()
        == format!(
            "PDF: {} ({} pages)",
            path.file_name()
                .and_then(|value| value.to_str())
                .unwrap_or(file_path),
            pages.len()
        )
    {
        ToolOutcome::ok("(empty PDF)")
    } else {
        ToolOutcome::ok(result)
    }
}

/// Structured document preview for the UI. Text-like files return their
/// source and a language hint; DOCX/XLSX are read from their zip parts without
/// spawning an Office process; PDF pages reuse the same extractor as
/// `read_pdf`. Images and unknown binaries are reported as unsupported so the
/// caller keeps its download path.
pub fn preview_document(path: &Path) -> Result<Value, String> {
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match extension.as_str() {
        "docx" => preview_docx(path),
        "xlsx" => preview_xlsx(path),
        "pdf" => preview_pdf(path),
        "txt" | "md" | "log" | "json" | "csv" | "rs" | "ts" | "tsx" | "js" | "jsx" | "py"
        | "html" | "css" | "yaml" | "yml" | "toml" | "sh" | "ps1" | "sql" | "xml" => {
            preview_text(path, &extension)
        }
        other => Ok(serde_json::json!({
            "kind": "unsupported",
            "extension": other,
        })),
    }
}

fn preview_text(path: &Path, extension: &str) -> Result<Value, String> {
    const MAX_TEXT: usize = 200 * 1024;
    let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
    let (bytes, truncated) = if bytes.len() > MAX_TEXT {
        (&bytes[..MAX_TEXT], true)
    } else {
        (&bytes[..], false)
    };
    let content = String::from_utf8_lossy(bytes).to_string();
    Ok(serde_json::json!({
        "kind": "text",
        "language": language_for(extension),
        "content": content,
        "truncated": truncated,
    }))
}

fn language_for(extension: &str) -> &'static str {
    match extension {
        "rs" => "rust",
        "ts" => "typescript",
        "tsx" => "tsx",
        "js" => "javascript",
        "jsx" => "jsx",
        "py" => "python",
        "json" => "json",
        "html" => "html",
        "css" => "css",
        "yaml" | "yml" => "yaml",
        "toml" => "toml",
        "sh" => "bash",
        "ps1" => "powershell",
        "sql" => "sql",
        "xml" => "xml",
        "md" => "markdown",
        "csv" => "csv",
        _ => "text",
    }
}

fn preview_docx(path: &Path) -> Result<Value, String> {
    let xml = read_zip_text(path, "word/document.xml")?;
    let paragraphs = docx_paragraphs(&xml);
    Ok(serde_json::json!({
        "kind": "docx",
        "paragraphs": paragraphs,
    }))
}

fn preview_xlsx(path: &Path) -> Result<Value, String> {
    let shared = read_zip_text(path, "xl/sharedStrings.xml")
        .map(|xml| string_items(&xml))
        .unwrap_or_default();
    let sheet = read_zip_text(path, "xl/worksheets/sheet1.xml")?;
    let rows = sheet_rows(&sheet, &shared);
    Ok(serde_json::json!({
        "kind": "xlsx",
        "sheet": "Sheet1",
        "rows": rows,
    }))
}

fn preview_pdf(path: &Path) -> Result<Value, String> {
    let pages = pdf_extract::extract_text_by_pages(path).map_err(|error| error.to_string())?;
    let page_count = pages.len();
    let pages: Vec<Value> = pages
        .iter()
        .take(50)
        .enumerate()
        .map(|(index, text)| {
            serde_json::json!({
                "number": index + 1,
                "text": clip_page(text),
            })
        })
        .collect();
    Ok(serde_json::json!({
        "kind": "pdf",
        "pages": pages,
        "page_count": page_count,
    }))
}

fn read_zip_text(path: &Path, name: &str) -> Result<String, String> {
    let file = File::open(path).map_err(|error| error.to_string())?;
    let mut archive = zip::ZipArchive::new(file).map_err(|error| error.to_string())?;
    let mut entry = archive
        .by_name(name)
        .map_err(|_| format!("missing {name}"))?;
    let mut text = String::new();
    entry
        .read_to_string(&mut text)
        .map_err(|error| error.to_string())?;
    Ok(text)
}

/// Paragraph text from `word/document.xml`. Runs are concatenated in order;
/// tabs and line breaks become their text equivalents.
fn docx_paragraphs(xml: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(start) = tag_start(rest, "w:p") {
        rest = &rest[start..];
        let Some(end) = rest.find("</w:p>") else {
            break;
        };
        let block = &rest[..end];
        let mut text = String::new();
        let mut run = block;
        while let Some(start) = tag_start(run, "w:t") {
            run = &run[start..];
            let Some(open) = run.find('>') else { break };
            let after = &run[open + 1..];
            let Some(close) = after.find("</w:t>") else {
                break;
            };
            text.push_str(&xml_unescape(&after[..close]));
            run = &after[close + 6..];
        }
        if text.trim().is_empty() {
            // An explicit break is still a blank line in the document.
            if block.contains("<w:br") {
                out.push(String::new());
            }
        } else {
            out.push(text.trim_end().to_string());
        }
        rest = &rest[end + 6..];
    }
    out
}

/// Shared-string table (`xl/sharedStrings.xml`): each `<si>` may carry several
/// `<t>` runs (rich text), concatenated like Excel displays them.
fn string_items(xml: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(start) = tag_start(rest, "si") {
        rest = &rest[start..];
        let Some(end) = rest.find("</si>") else { break };
        let block = &rest[..end];
        out.push(tag_texts(block, "t").concat());
        rest = &rest[end + 5..];
    }
    out
}

fn sheet_rows(xml: &str, shared: &[String]) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut rest = xml;
    while let Some(start) = tag_start(rest, "row") {
        rest = &rest[start..];
        let Some(end) = rest.find("</row>") else {
            break;
        };
        let block = &rest[..end];
        let mut cells: Vec<(usize, String)> = Vec::new();
        let mut cell_rest = block;
        while let Some(start) = tag_start(cell_rest, "c") {
            cell_rest = &cell_rest[start..];
            let Some(open) = cell_rest.find('>') else {
                break;
            };
            let header = &cell_rest[..open];
            let after = &cell_rest[open + 1..];
            let Some(close) = after.find("</c>") else {
                break;
            };
            let body = &after[..close];
            let column = attribute(header, "r")
                .and_then(column_index)
                .unwrap_or(cells.len());
            let cell_type = attribute(header, "t").unwrap_or("");
            let value = match cell_type {
                "s" => tag_texts(body, "v")
                    .first()
                    .and_then(|index| index.trim().parse::<usize>().ok())
                    .and_then(|index| shared.get(index).cloned())
                    .unwrap_or_default(),
                "inlineStr" => tag_texts(body, "t").concat(),
                _ => tag_texts(body, "v").concat(),
            };
            cells.push((column, value));
            cell_rest = &after[close + 4..];
        }
        if !cells.is_empty() {
            let width = cells
                .iter()
                .map(|(column, _)| *column + 1)
                .max()
                .unwrap_or(0);
            let mut row = vec![String::new(); width.min(50)];
            for (column, value) in cells {
                if column < row.len() {
                    row[column] = value;
                }
            }
            rows.push(row);
        }
        if rows.len() >= 2_000 {
            break;
        }
        rest = &rest[end + 6..];
    }
    rows
}

/// Start of an element named `name`, accepting attributes (`<w:p …>`), but
/// not a longer sibling such as `<w:pPr>`. Index is at the `<`.
fn tag_start(haystack: &str, name: &str) -> Option<usize> {
    let needle = format!("<{name}");
    let mut from = 0;
    while let Some(offset) = haystack[from..].find(&needle) {
        let index = from + offset;
        let after = haystack[index + needle.len()..].chars().next();
        if matches!(
            after,
            Some('>') | Some(' ') | Some('\t') | Some('\n') | Some('\r') | Some('/')
        ) {
            return Some(index);
        }
        from = index + needle.len();
    }
    None
}

fn tag_texts(block: &str, name: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = block;
    while let Some(start) = tag_start(rest, name) {
        rest = &rest[start..];
        let Some(open) = rest.find('>') else { break };
        let after = &rest[open + 1..];
        let close_tag = format!("</{name}>");
        let Some(close) = after.find(&close_tag) else {
            break;
        };
        out.push(xml_unescape(&after[..close]));
        rest = &after[close + close_tag.len()..];
    }
    out
}

fn attribute<'a>(header: &'a str, name: &str) -> Option<&'a str> {
    let needle = format!("{name}=\"");
    let start = header.find(&needle)? + needle.len();
    let end = header[start..].find('"')? + start;
    Some(&header[start..end])
}

fn column_index(reference: &str) -> Option<usize> {
    let letters: String = reference
        .chars()
        .take_while(|character| character.is_ascii_alphabetic())
        .collect();
    if letters.is_empty() {
        return None;
    }
    let mut index = 0usize;
    for character in letters.chars() {
        index = index
            .checked_mul(26)?
            .checked_add(character.to_ascii_uppercase() as usize - 'A' as usize + 1)?;
    }
    Some(index - 1)
}

fn xml_unescape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(index) = rest.find('&') {
        out.push_str(&rest[..index]);
        let after = &rest[index..];
        let Some(end) = after.find(';') else {
            out.push_str(after);
            return out;
        };
        let entity = &after[1..end];
        match entity {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            entity if entity.starts_with("#x") || entity.starts_with("#X") => {
                if let Ok(code) = u32::from_str_radix(&entity[2..], 16)
                    && let Some(character) = char::from_u32(code)
                {
                    out.push(character);
                }
            }
            entity if entity.starts_with('#') => {
                if let Ok(code) = entity[1..].parse::<u32>()
                    && let Some(character) = char::from_u32(code)
                {
                    out.push(character);
                }
            }
            other => {
                out.push('&');
                out.push_str(other);
                out.push(';');
            }
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

pub async fn create_docx(ctx: &ToolContext, args: &Value) -> ToolOutcome {
    let file_path = args
        .get("file_path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if file_path.is_empty() {
        return ToolOutcome::err_class(ToolErrorClass::Args, "Error: file_path is required");
    }
    let path = match resolve_workspace_path(&ctx.workspace, file_path) {
        Ok(path) => path,
        Err(error) => {
            return ToolOutcome::err_class(ToolErrorClass::Args, format!("Error: {error}"));
        }
    };
    if let Some(parent) = path.parent()
        && let Err(error) = std::fs::create_dir_all(parent)
    {
        return ToolOutcome::err_class(ToolErrorClass::Tool, format!("Error: {error}"));
    }
    let title = args
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let content = args.get("content").and_then(Value::as_str).unwrap_or("");
    let mut body = String::new();
    if !title.is_empty() {
        body.push_str(&format!(
            "<w:p><w:pPr><w:jc w:val=\"center\"/></w:pPr><w:r><w:rPr><w:b/><w:sz w:val=\"32\"/></w:rPr><w:t xml:space=\"preserve\">{}</w:t></w:r></w:p>",
            xml_escape(title)
        ));
    }
    for line in content.split('\n') {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        body.push_str(&format!(
            "<w:p><w:r><w:t xml:space=\"preserve\">{}</w:t></w:r></w:p>",
            xml_escape(line)
        ));
    }
    let document = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><w:body>{body}<w:sectPr/></w:body></w:document>"
    );
    let entries = [
        ("[Content_Types].xml", content_types_docx()),
        ("_rels/.rels", root_rels("word/document.xml")),
        ("word/document.xml", document),
    ];
    if let Err(error) = write_zip(&path, &entries) {
        return ToolOutcome::err_class(
            ToolErrorClass::Tool,
            format!("Error creating document: {error}"),
        );
    }
    ToolOutcome::ok(format!("Created Word document: {}", path.to_string_lossy()))
}

pub async fn create_xlsx(ctx: &ToolContext, args: &Value) -> ToolOutcome {
    let file_path = args
        .get("file_path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if file_path.is_empty() {
        return ToolOutcome::err_class(ToolErrorClass::Args, "Error: file_path is required");
    }
    let path = match resolve_workspace_path(&ctx.workspace, file_path) {
        Ok(path) => path,
        Err(error) => {
            return ToolOutcome::err_class(ToolErrorClass::Args, format!("Error: {error}"));
        }
    };
    if let Some(parent) = path.parent()
        && let Err(error) = std::fs::create_dir_all(parent)
    {
        return ToolOutcome::err_class(ToolErrorClass::Tool, format!("Error: {error}"));
    }
    let headers = args
        .get("headers")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let rows = args
        .get("rows")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut sheet_rows = Vec::new();
    let mut row_index = 1;
    if !headers.is_empty() {
        sheet_rows.push(sheet_row(row_index, &headers));
        row_index += 1;
    }
    for row in &rows {
        let cells = row.as_array().cloned().unwrap_or_else(|| vec![row.clone()]);
        sheet_rows.push(sheet_row(row_index, &cells));
        row_index += 1;
    }
    let document = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\"><sheetData>{}</sheetData></worksheet>",
        sheet_rows.join("")
    );
    let entries = [
        ("[Content_Types].xml", content_types_xlsx()),
        ("_rels/.rels", root_rels("xl/workbook.xml")),
        ("xl/workbook.xml", workbook_xml()),
        ("xl/_rels/workbook.xml.rels", workbook_rels()),
        ("xl/worksheets/sheet1.xml", document),
    ];
    if let Err(error) = write_zip(&path, &entries) {
        return ToolOutcome::err_class(
            ToolErrorClass::Tool,
            format!("Error creating spreadsheet: {error}"),
        );
    }
    ToolOutcome::ok(format!(
        "Created Excel: {} ({} cols, {} rows)",
        path.to_string_lossy(),
        headers.len(),
        rows.len()
    ))
}

fn input_path(ctx: &ToolContext, raw: &str) -> Result<PathBuf, String> {
    crate::paths::resolve_workspace_path(&ctx.workspace, raw)
}

fn parse_pages(value: &str) -> Result<Vec<usize>, String> {
    let mut pages = Vec::new();
    for part in value.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((start, end)) = part.split_once('-') {
            let start: usize = start
                .trim()
                .parse()
                .map_err(|_| format!("Error: invalid page range '{part}'"))?;
            let end: usize = end
                .trim()
                .parse()
                .map_err(|_| format!("Error: invalid page range '{part}'"))?;
            if start == 0 || end < start {
                return Err(format!("Error: invalid page range '{part}'"));
            }
            pages.extend(start - 1..end);
        } else {
            let page: usize = part
                .parse()
                .map_err(|_| format!("Error: invalid page '{part}'"))?;
            if page == 0 {
                return Err(format!("Error: invalid page '{part}'"));
            }
            pages.push(page - 1);
        }
    }
    Ok(pages)
}

fn clip_page(text: &str) -> String {
    if text.chars().count() <= MAX_PDF_PAGE_CHARS {
        return text.to_string();
    }
    let head: String = text.chars().take(MAX_PDF_PAGE_CHARS / 2).collect();
    let tail: String = text
        .chars()
        .rev()
        .take(MAX_PDF_PAGE_CHARS / 2)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    format!("{head}\n...[truncated]...\n{tail}")
}

fn write_zip(path: &Path, entries: &[(&str, String)]) -> Result<(), String> {
    let file = File::create(path).map_err(|error| error.to_string())?;
    let mut zip = zip::ZipWriter::new(file);
    for (name, content) in entries {
        zip.start_file(*name, SimpleFileOptions::default())
            .map_err(|error| error.to_string())?;
        zip.write_all(content.as_bytes())
            .map_err(|error| error.to_string())?;
    }
    zip.finish().map_err(|error| error.to_string())?;
    Ok(())
}

fn sheet_row(row: usize, cells: &[Value]) -> String {
    let mut output = format!("<row r=\"{row}\">");
    for (index, value) in cells.iter().enumerate() {
        let cell = format!("{}{}", column(index), row);
        match value {
            Value::Number(number) => {
                output.push_str(&format!("<c r=\"{cell}\"><v>{number}</v></c>"));
            }
            Value::Bool(value) => {
                output.push_str(&format!(
                    "<c r=\"{cell}\" t=\"b\"><v>{}</v></c>",
                    if *value { 1 } else { 0 }
                ));
            }
            _ => {
                output.push_str(&format!(
                    "<c r=\"{cell}\" t=\"inlineStr\"><is><t xml:space=\"preserve\">{}</t></is></c>",
                    xml_escape(value.as_str().unwrap_or(""))
                ));
            }
        }
    }
    output.push_str("</row>");
    output
}

fn column(mut index: usize) -> String {
    let mut name = String::new();
    index += 1;
    while index > 0 {
        let remainder = (index - 1) % 26;
        name.insert(0, (b'A' + remainder as u8) as char);
        index = (index - 1) / 26;
    }
    name
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn root_rels(target: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"{target}\"/></Relationships>"
    )
}

fn content_types_docx() -> String {
    "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\"><Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/><Default Extension=\"xml\" ContentType=\"application/xml\"/><Override PartName=\"/word/document.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml\"/></Types>".to_string()
}

fn content_types_xlsx() -> String {
    "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\"><Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/><Default Extension=\"xml\" ContentType=\"application/xml\"/><Override PartName=\"/xl/workbook.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml\"/><Override PartName=\"/xl/worksheets/sheet1.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml\"/></Types>".to_string()
}

fn workbook_xml() -> String {
    "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><workbook xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\"><sheets><sheet name=\"Sheet1\" sheetId=\"1\" r:id=\"rId1\"/></sheets></workbook>".to_string()
}

fn workbook_rels() -> String {
    "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet\" Target=\"worksheets/sheet1.xml\"/></Relationships>".to_string()
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::sync::Arc;

    use crate::QuestionBroker;

    use super::*;

    #[tokio::test]
    async fn creates_docx_and_xlsx_archives() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path(), "docs", Arc::new(QuestionBroker::new()));
        let docx = create_docx(
            &ctx,
            &serde_json::json!({
                "file_path": "out/doc.docx",
                "title": "Report",
                "content": "one\ntwo"
            }),
        )
        .await;
        assert!(!docx.is_error, "{}", docx.content);
        assert!(dir.path().join("out/doc.docx").is_file());
        let preview = preview_document(&dir.path().join("out/doc.docx")).unwrap();
        assert_eq!(preview["kind"], "docx");
        assert_eq!(preview["paragraphs"][0], "Report");
        assert_eq!(preview["paragraphs"][1], "one");
        assert_eq!(preview["paragraphs"][2], "two");

        let xlsx = create_xlsx(
            &ctx,
            &serde_json::json!({
                "file_path": "out/data.xlsx",
                "headers": ["name", "count"],
                "rows": [["alpha", 2], ["beta", 3]]
            }),
        )
        .await;
        assert!(!xlsx.is_error, "{}", xlsx.content);
        let preview = preview_document(&dir.path().join("out/data.xlsx")).unwrap();
        assert_eq!(preview["kind"], "xlsx");
        assert_eq!(preview["rows"][0][0], "name");
        assert_eq!(preview["rows"][0][1], "count");
        assert_eq!(preview["rows"][1][0], "alpha");
        assert_eq!(preview["rows"][1][1], "2");
        let file = File::open(dir.path().join("out/data.xlsx")).unwrap();
        let mut archive = zip::ZipArchive::new(file).unwrap();
        assert!(archive.by_name("xl/worksheets/sheet1.xml").is_ok());
        let mut sheet = String::new();
        archive
            .by_name("xl/worksheets/sheet1.xml")
            .unwrap()
            .read_to_string(&mut sheet)
            .unwrap();
        assert!(sheet.contains("alpha"));
        assert!(sheet.contains("<v>2</v>"));
    }

    #[test]
    fn previews_text_and_marks_unknown_binaries_unsupported() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("main.rs");
        std::fs::write(&path, "fn main() {}\n").unwrap();
        let preview = preview_document(&path).unwrap();
        assert_eq!(preview["kind"], "text");
        assert_eq!(preview["language"], "rust");
        assert_eq!(preview["content"], "fn main() {}\n");

        let binary = dir.path().join("app.exe");
        std::fs::write(&binary, [0u8, 1, 2]).unwrap();
        assert_eq!(preview_document(&binary).unwrap()["kind"], "unsupported");
    }

    #[tokio::test]
    async fn missing_pdf_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path(), "docs", Arc::new(QuestionBroker::new()));
        let result = read_pdf(&ctx, &serde_json::json!({"file_path": "missing.pdf"})).await;
        assert!(result.is_error);
        assert!(result.content.contains("File not found"));
    }

    #[test]
    fn parses_page_ranges() {
        assert_eq!(parse_pages("1-3,5").unwrap(), vec![0, 1, 2, 4]);
        assert!(parse_pages("0-2").is_err());
    }
}
