//! OpenCode `CodeModeInputBlocks` (`packages/core/src/codemode/input-blocks.ts`,
//! MIT): `// @input: name <<'TAG'` blocks are lifted out of the program and
//! exposed as `inputs.<name>` bindings, so multi-line text needs no escaping.

use std::collections::BTreeMap;

/// The result of parsing input blocks out of a program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parsed {
    /// The program with each block replaced by empty lines, so line numbers
    /// in errors still match the source.
    pub code: String,
    /// Block texts by name. `None` without blocks, so a program without any
    /// sees no `inputs`.
    pub inputs: Option<BTreeMap<String, String>>,
    /// A program line equal to a block's tag: if the program fails to parse,
    /// that block may have ended there early. `(line, opener)` 1-based.
    pub collision: Option<(usize, usize)>,
}

fn strip_cr(line: &str) -> &str {
    line.strip_suffix('\r').unwrap_or(line)
}

fn is_ident_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_' || byte == b'$'
}

fn is_ident_continue(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$'
}

/// Lenient about spacing and the tag's quotes, as shell heredocs are: a near
/// miss would otherwise run its text as code. Matches upstream
/// `^\s*\/\/\s*@input:\s*(ident)\s*<<\s*(['"]?)(ident)\2\s*$`
/// (`\s` approximated with ASCII whitespace, which covers program text).
fn parse_opener(line: &str) -> Option<(String, String)> {
    let bytes = line.as_bytes();
    let mut pos = 0usize;
    let skip_space = |pos: &mut usize| {
        while *pos < bytes.len() && bytes[*pos].is_ascii_whitespace() {
            *pos += 1;
        }
    };
    let ident = |pos: &mut usize| -> Option<String> {
        if *pos >= bytes.len() || !is_ident_start(bytes[*pos]) {
            return None;
        }
        let start = *pos;
        *pos += 1;
        while *pos < bytes.len() && is_ident_continue(bytes[*pos]) {
            *pos += 1;
        }
        Some(line[start..*pos].to_string())
    };
    skip_space(&mut pos);
    if bytes.get(pos) != Some(&b'/') || bytes.get(pos + 1) != Some(&b'/') {
        return None;
    }
    pos += 2;
    skip_space(&mut pos);
    if !line[pos..].starts_with("@input:") {
        return None;
    }
    pos += "@input:".len();
    skip_space(&mut pos);
    let name = ident(&mut pos)?;
    skip_space(&mut pos);
    if bytes.get(pos) != Some(&b'<') || bytes.get(pos + 1) != Some(&b'<') {
        return None;
    }
    pos += 2;
    skip_space(&mut pos);
    let quote = match bytes.get(pos) {
        Some(&byte @ (b'\'' | b'"')) => {
            pos += 1;
            Some(byte)
        }
        _ => None,
    };
    let tag = ident(&mut pos)?;
    if let Some(quote) = quote {
        if bytes.get(pos) != Some(&quote) {
            return None;
        }
        pos += 1;
    }
    skip_space(&mut pos);
    if pos != bytes.len() {
        return None;
    }
    Some((name, tag))
}

fn diagnostic(line: usize, message: &str) -> String {
    // Upstream `CodeMode.formatLocation`: ` (line X, col Y)`.
    format!("SyntaxError: {message} (line {line}, col 1)")
}

/// Removes input blocks from a program and returns their text by name. A
/// block's text runs up to the first line equal to its tag. Blocks may stand
/// anywhere, though the description asks for them before the program. Once
/// program code has started, an opener without a closing line is a plain
/// comment. Err carries the upstream diagnostic message.
pub fn parse(source: &str) -> Result<Parsed, String> {
    let lines: Vec<&str> = source.split('\n').collect();
    let mut inputs: BTreeMap<String, String> = BTreeMap::new();
    let mut openers: Vec<(String, usize)> = Vec::new();
    let mut program: Vec<String> = Vec::new();
    let mut started = false;
    let mut index = 0usize;
    while index < lines.len() {
        let line = lines[index];
        let matched = parse_opener(strip_cr(line));
        let close = matched.as_ref().and_then(|(_, tag)| {
            (index + 1..lines.len()).find(|&at| strip_cr(lines[at]) == tag.as_str())
        });
        match (&matched, close) {
            (Some((name, tag)), Some(close)) => {
                if inputs.contains_key(name) {
                    return Err(diagnostic(
                        index + 1,
                        &format!("duplicate input block name \"{name}\""),
                    ));
                }
                // The last body line's \r belongs to the line break before
                // the closing tag.
                let body = strip_cr(&lines[index + 1..close].join("\n")).to_string();
                inputs.insert(name.clone(), body);
                openers.push((tag.clone(), index));
                program.extend(std::iter::repeat_n(String::new(), close - index + 1));
                index = close + 1;
                continue;
            }
            (Some((name, tag)), None) if !started => {
                if inputs.contains_key(name) {
                    return Err(diagnostic(
                        index + 1,
                        &format!("duplicate input block name \"{name}\""),
                    ));
                }
                return Err(diagnostic(
                    index + 1,
                    &format!("input block \"{name}\" has no closing {tag} line"),
                ));
            }
            _ => {}
        }
        if !line.trim().is_empty() {
            started = true;
        }
        program.push(line.to_string());
        index += 1;
    }
    // First program line equal to an earlier opener's tag (1-based pair).
    let mut collision = None;
    for (line_index, line) in program.iter().enumerate() {
        if let Some((_, opener)) = openers
            .iter()
            .rev()
            .find(|(tag, opener)| *opener < line_index && tag == strip_cr(line))
        {
            collision = Some((line_index + 1, opener + 1));
            break;
        }
    }
    Ok(Parsed {
        code: program.join("\n"),
        inputs: (!inputs.is_empty()).then_some(inputs),
        collision,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_crlf_and_empty_match_upstream() {
        // Upstream codemode.test.ts input-block case.
        let body = "line one\nline ${two}\nquotes \"and\" 'here'";
        let source = [
            "// @input: note <<'END'",
            body,
            "END",
            "",
            "// @input: crlf <<'CR'\r",
            "a\r",
            "b\r",
            "CR\r",
            "// @input: empty <<'X'",
            "X",
            "return { note: inputs.note }",
        ]
        .join("\n");
        let parsed = parse(&source).unwrap();
        let inputs = parsed.inputs.unwrap();
        assert_eq!(inputs["note"], body);
        assert_eq!(inputs["crlf"], "a\r\nb");
        assert_eq!(inputs["empty"], "");
        // Blocks replaced by empty lines: line count preserved.
        assert_eq!(parsed.code.lines().count(), source.lines().count());
    }

    #[test]
    fn spacing_and_quote_variants_are_lenient() {
        let source = [
            "// @input: double <<\"EOF\"",
            "d",
            "EOF",
            "// @input: bare <<EOF",
            "b",
            "EOF",
            "  // @input: indented <<'EOF'",
            "i",
            "EOF",
            "//@input:tight<<'EOF'",
            "t",
            "EOF",
            "return [inputs.double, inputs.bare, inputs.indented, inputs.tight].join()",
        ]
        .join("\n");
        let parsed = parse(&source).unwrap();
        let inputs = parsed.inputs.unwrap();
        assert_eq!(inputs["double"], "d");
        assert_eq!(inputs["bare"], "b");
        assert_eq!(inputs["indented"], "i");
        assert_eq!(inputs["tight"], "t");
    }

    #[test]
    fn late_block_after_code_and_unclosed_comment() {
        let source = [
            "const before = 1",
            "// @input: late <<'EOF'",
            "late `x` ${y}",
            "EOF",
            "return inputs.late",
        ]
        .join("\n");
        let parsed = parse(&source).unwrap();
        assert_eq!(parsed.inputs.unwrap()["late"], "late `x` ${y}");

        // Once code started, an opener without a closing line is a comment.
        let source = ["const x = 1;", "// @input: never <<'EOF'", "return x;"].join("\n");
        let parsed = parse(&source).unwrap();
        assert!(parsed.inputs.is_none());
        assert!(parsed.code.contains("@input: never"));
    }

    #[test]
    fn duplicate_and_unclosed_diagnostics_match_upstream() {
        let source = [
            "// @input: a <<'EOF'",
            "x",
            "EOF",
            "// @input: a <<'EOF'",
            "y",
            "EOF",
        ]
        .join("\n");
        assert_eq!(
            parse(&source).unwrap_err(),
            "SyntaxError: duplicate input block name \"a\" (line 4, col 1)"
        );
        let source = ["// @input: a <<'EOF'", "x"].join("\n");
        assert_eq!(
            parse(&source).unwrap_err(),
            "SyntaxError: input block \"a\" has no closing EOF line (line 1, col 1)"
        );
    }

    #[test]
    fn collision_reports_tag_line_after_block() {
        // Upstream explain fixture shape: block body contains its own tag
        // line as program text after the real close.
        let source = [
            "// @input: script <<'EOF'",
            "cat <<EOF",
            "EOF",
            "echo done",
            "EOF",
        ]
        .join("\n");
        let parsed = parse(&source).unwrap();
        assert_eq!(parsed.collision, Some((5, 1)));
        assert_eq!(parsed.inputs.unwrap()["script"], "cat <<EOF");
    }
}
