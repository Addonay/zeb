use std::ops::Range;
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileSyntaxKind {
    Csv { delimiter: u8 },
    Json,
    Log,
    Code,
    Plain,
}

impl FileSyntaxKind {
    pub fn label(&self) -> &'static str {
        match self {
            FileSyntaxKind::Csv { delimiter: b'\t' } => "Rainbow TSV",
            FileSyntaxKind::Csv { .. } => "Rainbow CSV",
            FileSyntaxKind::Json => "JSON / JSONL",
            FileSyntaxKind::Log => "Log",
            FileSyntaxKind::Code => "Viewport Code",
            FileSyntaxKind::Plain => "Plain Text",
        }
    }

    pub fn is_tabular(&self) -> bool {
        matches!(self, FileSyntaxKind::Csv { .. })
    }

    pub fn delimiter(&self) -> Option<u8> {
        match self {
            FileSyntaxKind::Csv { delimiter } => Some(*delimiter),
            _ => None,
        }
    }
}

pub fn detect_syntax_kind(path: &Path) -> FileSyntaxKind {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    match ext.as_deref() {
        Some("csv") => FileSyntaxKind::Csv { delimiter: b',' },
        Some("tsv") => FileSyntaxKind::Csv { delimiter: b'\t' },
        Some("json" | "jsonl" | "ndjson" | "geojson") => FileSyntaxKind::Json,
        Some("log" | "out" | "err") => FileSyntaxKind::Log,
        Some(
            "rs" | "py" | "ts" | "tsx" | "js" | "jsx" | "c" | "h" | "cpp" | "cc" | "hpp" | "go"
            | "java" | "zig" | "sql" | "sh" | "bash" | "zsh" | "toml" | "yaml" | "yml" | "xml"
            | "html" | "css" | "rb" | "php" | "lua",
        ) => FileSyntaxKind::Code,
        _ => FileSyntaxKind::Plain,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenStyle {
    Default,
    Muted,
    Keyword,
    String,
    Number,
    Comment,
    Punctuation,
    Error,
    Warning,
    Info,
    Rainbow(usize),
}

/// Fast viewport-only line highlighter (zero whole-file AST or memory overhead).
pub fn highlight_line(kind: FileSyntaxKind, line: &str) -> Vec<(Range<usize>, TokenStyle)> {
    if line.is_empty() {
        return Vec::new();
    }
    match kind {
        FileSyntaxKind::Csv { delimiter } => highlight_csv_line(line, delimiter),
        FileSyntaxKind::Json => highlight_json_line(line),
        FileSyntaxKind::Log => highlight_log_line(line),
        FileSyntaxKind::Code => highlight_code_line(line),
        FileSyntaxKind::Plain => vec![(0..line.len(), TokenStyle::Default)],
    }
}

fn highlight_csv_line(line: &str, delimiter: u8) -> Vec<(Range<usize>, TokenStyle)> {
    let bytes = line.as_bytes();
    let mut spans = Vec::new();
    let mut column = 0usize;
    let mut start = 0usize;
    let mut in_quotes = false;
    let mut i = 0usize;

    while i < bytes.len() {
        let byte = bytes[i];
        if byte == b'"' {
            if in_quotes && i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                i += 2;
                continue;
            }
            in_quotes = !in_quotes;
            i += 1;
        } else if byte == delimiter && !in_quotes {
            if i > start {
                spans.push((start..i, TokenStyle::Rainbow(column)));
            }
            spans.push((i..i + 1, TokenStyle::Punctuation));
            column += 1;
            start = i + 1;
            i += 1;
        } else {
            i += 1;
        }
    }
    if start < bytes.len() {
        spans.push((start..bytes.len(), TokenStyle::Rainbow(column)));
    }
    spans
}

fn highlight_json_line(line: &str) -> Vec<(Range<usize>, TokenStyle)> {
    let bytes = line.as_bytes();
    let mut spans = Vec::new();
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                } else if bytes[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            let mut lookahead = i;
            while lookahead < bytes.len() && bytes[lookahead].is_ascii_whitespace() {
                lookahead += 1;
            }
            let style = if lookahead < bytes.len() && bytes[lookahead] == b':' {
                TokenStyle::Keyword
            } else {
                TokenStyle::String
            };
            spans.push((start..i, style));
        } else if b.is_ascii_digit() || (b == b'-' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit()) {
            let start = i;
            i += 1;
            while i < bytes.len()
                && (bytes[i].is_ascii_digit() || matches!(bytes[i], b'.' | b'e' | b'E' | b'+' | b'-'))
            {
                i += 1;
            }
            spans.push((start..i, TokenStyle::Number));
        } else if matches!(b, b'{' | b'}' | b'[' | b']' | b':' | b',') {
            spans.push((i..i + 1, TokenStyle::Punctuation));
            i += 1;
        } else if b.is_ascii_alphabetic() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
            let word = &line[start..i];
            let style = if matches!(word, "true" | "false" | "null") {
                TokenStyle::Keyword
            } else {
                TokenStyle::Default
            };
            spans.push((start..i, style));
        } else {
            let start = i;
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            spans.push((start..i, TokenStyle::Default));
        }
    }
    spans
}

fn highlight_log_line(line: &str) -> Vec<(Range<usize>, TokenStyle)> {
    let bytes = line.as_bytes();
    let mut spans = Vec::new();
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            let start = i;
            i += 1;
            while i < bytes.len() && bytes[i] != b'"' {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if i < bytes.len() {
                i += 1;
            }
            spans.push((start..i, TokenStyle::String));
        } else if b.is_ascii_alphanumeric() || b == b'_' {
            let start = i;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'_' | b'-' | b':' | b'.'))
            {
                i += 1;
            }
            let word = &line[start..i];
            let style = if word.eq_ignore_ascii_case("error")
                || word.eq_ignore_ascii_case("fatal")
                || word.eq_ignore_ascii_case("panic")
                || word.eq_ignore_ascii_case("crit")
            {
                TokenStyle::Error
            } else if word.eq_ignore_ascii_case("warn") || word.eq_ignore_ascii_case("warning") {
                TokenStyle::Warning
            } else if word.eq_ignore_ascii_case("info") || word.eq_ignore_ascii_case("debug") {
                TokenStyle::Info
            } else if word.len() >= 10
                && word.as_bytes().get(4) == Some(&b'-')
                && word.as_bytes().get(7) == Some(&b'-')
                && word.as_bytes()[0].is_ascii_digit()
            {
                TokenStyle::Muted
            } else if word.bytes().all(|c| c.is_ascii_digit() || c == b'.') {
                TokenStyle::Number
            } else {
                TokenStyle::Default
            };
            spans.push((start..i, style));
        } else {
            let start = i;
            i += 1;
            while i < bytes.len() && !(bytes[i].is_ascii_alphanumeric() || bytes[i] == b'"' || bytes[i] == b'_') {
                i += 1;
            }
            spans.push((start..i, TokenStyle::Punctuation));
        }
    }
    spans
}

fn highlight_code_line(line: &str) -> Vec<(Range<usize>, TokenStyle)> {
    let bytes = line.as_bytes();
    let mut spans = Vec::new();
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if (b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/')
            || (b == b'#' && (i == 0 || bytes[i - 1].is_ascii_whitespace()))
            || (b == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-')
        {
            spans.push((i..bytes.len(), TokenStyle::Comment));
            break;
        } else if b == b'"' || b == b'\'' {
            let quote = b;
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                } else if bytes[i] == quote {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            spans.push((start..i, TokenStyle::String));
        } else if b.is_ascii_digit() {
            let start = i;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'.' | b'_'))
            {
                i += 1;
            }
            spans.push((start..i, TokenStyle::Number));
        } else if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let word = &line[start..i];
            let style = if is_common_keyword(word) {
                TokenStyle::Keyword
            } else {
                TokenStyle::Default
            };
            spans.push((start..i, style));
        } else {
            let start = i;
            i += 1;
            while i < bytes.len()
                && !bytes[i].is_ascii_alphanumeric()
                && !matches!(bytes[i], b'"' | b'\'' | b'/' | b'#' | b'-' | b'_')
            {
                i += 1;
            }
            spans.push((start..i, TokenStyle::Punctuation));
        }
    }
    spans
}

fn is_common_keyword(word: &str) -> bool {
    matches!(
        word,
        "fn" | "pub"
            | "let"
            | "mut"
            | "const"
            | "struct"
            | "enum"
            | "impl"
            | "trait"
            | "use"
            | "mod"
            | "if"
            | "else"
            | "for"
            | "while"
            | "loop"
            | "match"
            | "return"
            | "async"
            | "await"
            | "def"
            | "class"
            | "import"
            | "from"
            | "function"
            | "export"
            | "default"
            | "type"
            | "interface"
            | "SELECT"
            | "FROM"
            | "WHERE"
            | "INSERT"
            | "INTO"
            | "VALUES"
            | "CREATE"
            | "TABLE"
            | "true"
            | "false"
            | "null"
            | "None"
            | "Some"
            | "Ok"
            | "Err"
    )
}

/// Parses a single CSV/TSV row respecting RFC-4180 quoted fields and escaped `""`.
pub fn parse_csv_row(line: &str, delimiter: u8) -> Vec<String> {
    let bytes = line.as_bytes();
    let mut fields = Vec::new();
    let mut current = Vec::new();
    let mut in_quotes = false;
    let mut i = 0usize;

    while i < bytes.len() {
        let byte = bytes[i];
        if in_quotes {
            if byte == b'"' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                    current.push(b'"');
                    i += 2;
                } else {
                    in_quotes = false;
                    i += 1;
                }
            } else {
                current.push(byte);
                i += 1;
            }
        } else if byte == b'"' && current.is_empty() {
            in_quotes = true;
            i += 1;
        } else if byte == delimiter {
            fields.push(String::from_utf8_lossy(&current).into_owned());
            current.clear();
            i += 1;
        } else {
            current.push(byte);
            i += 1;
        }
    }
    fields.push(String::from_utf8_lossy(&current).into_owned());
    fields
}
