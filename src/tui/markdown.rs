//! Streaming Markdown -> styled lines. Pure: no terminal state, no I/O.
//!
//! Security rule: model text can contain raw escape bytes, so everything is
//! sanitized before it reaches a line. A reply can never move the cursor.

use super::theme::Style;

/// One styled run inside a line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Span {
    pub style: Style,
    pub text: String,
    /// OSC 8 target: the terminal makes the text clickable.
    pub link: Option<String>,
}

/// One rendered line: spans that together fit the requested width.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StyledLine {
    pub spans: Vec<Span>,
}

impl StyledLine {
    fn plain(text: impl Into<String>) -> StyledLine {
        StyledLine {
            spans: vec![Span {
                link: None,
                style: Style::Plain,
                text: text.into(),
            }],
        }
    }

    #[cfg(test)]
    pub fn width(&self) -> usize {
        self.spans.iter().map(|s| display_width(&s.text)).sum()
    }
}

/// Display width of one char: 0 for combining/zero-width, 2 for wide, 1 else.
/// A compact wcwidth; the ranges are the classic East-Asian-wide set.
pub fn char_width(c: char) -> usize {
    let cp = c as u32;
    match cp {
        0 => 0,
        cp if cp < 0x20 || (0x7f..0xa0).contains(&cp) => 0, // controls are rendered as ^X
        cp if (0x0300..=0x036f).contains(&cp)
            || (0x200b..=0x200f).contains(&cp)
            || (0x20d0..=0x20ff).contains(&cp)
            || (0xfe00..=0xfe0f).contains(&cp)
            || cp == 0xfeff =>
        {
            0
        }
        cp if (0x1100..=0x115f).contains(&cp)
            || (0x2e80..=0xa4cf).contains(&cp)
            || (0xac00..=0xd7a3).contains(&cp)
            || (0xf900..=0xfaff).contains(&cp)
            || (0xfe30..=0xfe4f).contains(&cp)
            || (0xff00..=0xff60).contains(&cp)
            || (0xffe0..=0xffe6).contains(&cp)
            || (0x1f300..=0x1faff).contains(&cp)
            || (0x20000..=0x3fffd).contains(&cp) =>
        {
            2
        }
        _ => 1,
    }
}

pub fn display_width(s: &str) -> usize {
    s.chars().map(char_width).sum()
}

/// Make control bytes visible (`\x1b` -> `^[`) so model or tool output can
/// never emit terminal sequences. Newlines and tabs survive.
pub fn sanitize(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\n' | '\t' => out.push(c),
            c if c.is_control() => {
                let cp = c as u32;
                if cp < 0x80 {
                    out.push('^');
                    out.push(char::from_u32(cp ^ 0x40).unwrap_or('?'));
                } else {
                    out.push('?');
                }
            }
            c => out.push(c),
        }
    }
    out
}

fn push_span(out: &mut Vec<Span>, style: Style, text: &str) {
    if text.is_empty() {
        return;
    }
    match out.last_mut() {
        Some(last) if last.style == style => last.text.push_str(text),
        _ => out.push(Span {
            link: None,
            style,
            text: text.to_string(),
        }),
    }
}

/// Inline rules: `code`, **bold**, *italic* / _italic_, [label](url).
pub fn inline(text: &str, base: Style) -> Vec<Span> {
    let mut out = Vec::new();
    let mut plain = String::new();
    let mut rest = text;
    while !rest.is_empty() {
        let next = ["**", "`", "*", "_", "["]
            .iter()
            .filter_map(|m| rest.find(m).map(|i| (i, *m)))
            // earliest marker; on a tie the longer one wins (** over *)
            .min_by_key(|(i, m)| (*i, std::cmp::Reverse(m.len())));
        let Some((at, marker)) = next else {
            plain.push_str(rest);
            break;
        };
        plain.push_str(&rest[..at]);
        push_span(&mut out, base, &plain);
        plain.clear();
        rest = &rest[at..];
        if marker == "[" {
            let link = rest
                .find(']')
                .and_then(|c| rest[c + 1..].starts_with('(').then_some(c))
                .and_then(|c| rest[c + 2..].find(')').map(|e| (c, c + 2 + e)));
            match link {
                Some((close, end)) => {
                    // A URL from the model must never carry escape bytes into OSC 8.
                    let url: String = rest[close + 2..end]
                        .chars()
                        .filter(|c| !c.is_control())
                        .collect();
                    out.push(Span {
                        link: Some(url.clone()),
                        style: Style::Link,
                        text: rest[1..close].to_string(),
                    });
                    push_span(&mut out, Style::Dim, &format!(" {url}"));
                    rest = &rest[end + 1..];
                }
                None => {
                    plain.push('[');
                    rest = &rest[1..];
                }
            }
            continue;
        }
        let found = match marker {
            "**" => rest[2..].find("**").map(|e| (&rest[2..2 + e], 2 + e + 2)),
            "*" | "_" => rest[1..].find(marker).map(|e| (&rest[1..1 + e], 1 + e + 1)),
            _ => rest[1..].find('`').map(|e| (&rest[1..1 + e], 1 + e + 1)),
        };
        match found {
            Some((inner, after)) => {
                let style = match marker {
                    "**" => Style::Bold,
                    "`" => Style::Code,
                    _ => Style::Italic,
                };
                push_span(&mut out, style, inner);
                rest = &rest[after..];
            }
            None => {
                // Unmatched marker: keep it literal.
                plain.push_str(&rest[..marker.len()]);
                rest = &rest[marker.len()..];
            }
        }
    }
    push_span(&mut out, base, &plain);
    out
}

/// A tiny lexical profile: no grammar, just the shapes that matter.
struct Lang {
    name: &'static str,
    keywords: &'static [&'static str],
    line_comment: &'static str,
    block: Option<(&'static str, &'static str)>,
    quotes: &'static [char],
}

const LANGS: &[Lang] = &[
    Lang {
        name: "rust",
        keywords: &[
            "fn", "let", "mut", "pub", "use", "struct", "enum", "impl", "trait", "match", "if",
            "else", "for", "while", "loop", "return", "self", "Self", "mod", "const", "static",
            "async", "await", "move", "ref", "type", "where", "unsafe", "extern", "crate", "super",
            "in", "as", "break", "continue", "dyn", "true", "false",
        ],
        line_comment: "//",
        block: Some(("/*", "*/")),
        quotes: &['"'],
    },
    Lang {
        name: "c",
        keywords: &[
            "int", "char", "void", "struct", "enum", "union", "static", "const", "unsigned",
            "signed", "long", "short", "float", "double", "if", "else", "for", "while", "do",
            "switch", "case", "default", "return", "break", "continue", "typedef", "sizeof",
            "extern", "inline", "NULL", "true", "false",
        ],
        line_comment: "//",
        block: Some(("/*", "*/")),
        quotes: &['"', '\''],
    },
    Lang {
        name: "sh",
        keywords: &[
            "if", "then", "else", "elif", "fi", "for", "while", "until", "do", "done", "case",
            "esac", "in", "function", "return", "local", "export", "readonly", "set", "unset",
            "shift", "exit", "trap", "true", "false",
        ],
        line_comment: "#",
        block: None,
        quotes: &['"', '\''],
    },
    Lang {
        name: "python",
        keywords: &[
            "def", "class", "import", "from", "as", "if", "elif", "else", "for", "while", "return",
            "yield", "try", "except", "finally", "raise", "with", "lambda", "pass", "break",
            "continue", "global", "nonlocal", "assert", "del", "in", "is", "not", "and", "or",
            "None", "True", "False", "async", "await", "match", "case",
        ],
        line_comment: "#",
        block: None,
        quotes: &['"', '\''],
    },
    Lang {
        name: "js",
        keywords: &[
            "function",
            "const",
            "let",
            "var",
            "if",
            "else",
            "for",
            "while",
            "do",
            "return",
            "class",
            "extends",
            "new",
            "this",
            "super",
            "import",
            "export",
            "from",
            "default",
            "async",
            "await",
            "try",
            "catch",
            "finally",
            "throw",
            "typeof",
            "instanceof",
            "in",
            "of",
            "switch",
            "case",
            "break",
            "continue",
            "null",
            "undefined",
            "true",
            "false",
            "interface",
            "type",
            "enum",
            "implements",
        ],
        line_comment: "//",
        block: Some(("/*", "*/")),
        quotes: &['"', '\'', '`'],
    },
    Lang {
        name: "json",
        keywords: &["true", "false", "null"],
        line_comment: "",
        block: None,
        quotes: &['"'],
    },
    Lang {
        name: "yaml",
        keywords: &["true", "false", "null", "yes", "no"],
        line_comment: "#",
        block: None,
        quotes: &['"', '\''],
    },
    Lang {
        name: "toml",
        keywords: &["true", "false"],
        line_comment: "#",
        block: None,
        quotes: &['"', '\''],
    },
    Lang {
        name: "sql",
        keywords: &[
            "select",
            "from",
            "where",
            "insert",
            "into",
            "values",
            "update",
            "set",
            "delete",
            "create",
            "table",
            "index",
            "drop",
            "alter",
            "join",
            "left",
            "right",
            "inner",
            "outer",
            "on",
            "group",
            "by",
            "order",
            "having",
            "limit",
            "offset",
            "union",
            "and",
            "or",
            "not",
            "null",
            "as",
            "distinct",
            "case",
            "when",
            "then",
            "else",
            "end",
            "primary",
            "key",
            "foreign",
            "references",
        ],
        line_comment: "--",
        block: Some(("/*", "*/")),
        quotes: &['\''],
    },
    Lang {
        name: "zig",
        keywords: &[
            "fn",
            "const",
            "var",
            "pub",
            "struct",
            "enum",
            "union",
            "if",
            "else",
            "for",
            "while",
            "return",
            "break",
            "continue",
            "defer",
            "errdefer",
            "try",
            "catch",
            "switch",
            "comptime",
            "inline",
            "export",
            "extern",
            "usingnamespace",
            "test",
            "true",
            "false",
            "null",
            "undefined",
            "async",
            "await",
        ],
        line_comment: "//",
        block: None,
        quotes: &['"'],
    },
    Lang {
        name: "go",
        keywords: &[
            "func",
            "package",
            "import",
            "var",
            "const",
            "type",
            "struct",
            "interface",
            "map",
            "chan",
            "if",
            "else",
            "for",
            "range",
            "switch",
            "case",
            "default",
            "return",
            "break",
            "continue",
            "go",
            "defer",
            "select",
            "nil",
            "true",
            "false",
            "err",
        ],
        line_comment: "//",
        block: Some(("/*", "*/")),
        quotes: &['"', '`'],
    },
];

/// Resolve a fence language (with common aliases) to a profile.
fn profile(lang: &str) -> Option<&'static Lang> {
    let lower = lang.to_ascii_lowercase();
    let name = match lower.as_str() {
        "rs" => "rust",
        "py" => "python",
        "bash" | "zsh" | "shell" | "console" => "sh",
        "ts" | "tsx" | "jsx" | "javascript" | "typescript" => "js",
        "yml" => "yaml",
        "cpp" | "c++" | "h" | "hpp" => "c",
        other => other,
    };
    LANGS.iter().find(|l| l.name == name)
}

fn starts_with(chars: &[char], at: usize, pat: &str) -> bool {
    for (i, c) in (at..).zip(pat.chars()) {
        if chars.get(i) != Some(&c) {
            return false;
        }
    }
    true
}

/// Lex one line. `in_block` carries an open /* */ across lines of one fence.
fn highlight_line(line: &str, lang: &Lang, in_block: &mut bool) -> Vec<Span> {
    let chars: Vec<char> = line.chars().collect();
    let mut out = Vec::new();
    let mut plain = String::new();
    let mut i = 0;
    while i < chars.len() {
        let flush = |out: &mut Vec<Span>, plain: &mut String| {
            if !plain.is_empty() {
                push_span(out, Style::Plain, &std::mem::take(plain));
            }
        };
        if *in_block {
            let (_, end) = lang.block.unwrap_or(("", ""));
            let start = i;
            while i < chars.len() && !starts_with(&chars, i, end) {
                i += 1;
            }
            if i < chars.len() {
                i += end.chars().count();
                *in_block = false;
            }
            let text: String = chars[start..i].iter().collect();
            push_span(&mut out, Style::Comment, &text);
            continue;
        }
        if let Some((open, _)) = lang.block
            && !open.is_empty()
            && starts_with(&chars, i, open)
        {
            flush(&mut out, &mut plain);
            *in_block = true;
            i += open.chars().count();
            continue;
        }
        if !lang.line_comment.is_empty() && starts_with(&chars, i, lang.line_comment) {
            flush(&mut out, &mut plain);
            let text: String = chars[i..].iter().collect();
            push_span(&mut out, Style::Comment, &text);
            break;
        }
        let c = chars[i];
        if lang.quotes.contains(&c) {
            flush(&mut out, &mut plain);
            let start = i;
            i += 1;
            while i < chars.len() {
                if chars[i] == '\\' {
                    i += 2;
                    continue;
                }
                if chars[i] == c {
                    i += 1;
                    break;
                }
                i += 1;
            }
            let text: String = chars[start..i.min(chars.len())].iter().collect();
            push_span(&mut out, Style::Str, &text);
            continue;
        }
        if c.is_ascii_digit() {
            flush(&mut out, &mut plain);
            let start = i;
            while i < chars.len()
                && (chars[i].is_ascii_alphanumeric() || matches!(chars[i], '.' | '_'))
            {
                i += 1;
            }
            let text: String = chars[start..i].iter().collect();
            push_span(&mut out, Style::Number, &text);
            continue;
        }
        if c.is_alphanumeric() || c == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            if lang.keywords.contains(&word.as_str()) {
                flush(&mut out, &mut plain);
                push_span(&mut out, Style::Keyword, &word);
            } else {
                plain.push_str(&word);
            }
            continue;
        }
        plain.push(c);
        i += 1;
    }
    if !plain.is_empty() {
        push_span(&mut out, Style::Plain, &plain);
    }
    out
}

/// Lines highlighted per code block; the rest stays plain.
const MAX_HIGHLIGHT_LINES: usize = 200;

/// Word-wrap by display width (wide chars count 2).
pub(super) fn wrap_width(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out = Vec::new();
    for raw in text.split('\n') {
        let mut cur = String::new();
        let mut cur_w = 0;
        for word in raw.split_inclusive(' ') {
            let wlen = display_width(word);
            if cur_w > 0 && cur_w + wlen > width {
                out.push(std::mem::take(&mut cur));
                cur_w = 0;
            }
            if wlen > width {
                for ch in word.chars() {
                    let cw = char_width(ch);
                    if cur_w > 0 && cur_w + cw > width {
                        out.push(std::mem::take(&mut cur));
                        cur_w = 0;
                    }
                    cur.push(ch);
                    cur_w += cw;
                }
            } else {
                cur.push_str(word);
                cur_w += wlen;
            }
        }
        out.push(cur);
    }
    out
}

fn is_table_row(line: &str) -> bool {
    let t = line.trim();
    t.starts_with('|') && t.ends_with('|') && t.len() > 1
}

fn render_table(rows: &[&str], width: usize) -> Vec<StyledLine> {
    let cells: Vec<Vec<String>> = rows
        .iter()
        .map(|r| {
            r.trim()
                .trim_matches('|')
                .split('|')
                .map(|c| c.trim().to_string())
                .collect()
        })
        // The alignment row (|---|---|) is not content and must not widen columns.
        .filter(|row: &Vec<String>| {
            !row.iter()
                .all(|c| !c.is_empty() && c.chars().all(|ch| matches!(ch, '-' | ':')))
        })
        .collect();
    let cols = cells.iter().map(Vec::len).max().unwrap_or(0);
    let mut widths = vec![0usize; cols];
    for row in &cells {
        for (i, c) in row.iter().enumerate() {
            widths[i] = widths[i].max(display_width(c));
        }
    }
    // Shrink the widest column until the row fits the terminal.
    let mut total = widths.iter().sum::<usize>() + 3 * cols.saturating_sub(1);
    while total > width && widths.iter().any(|w| *w > 1) {
        let m = widths.iter_mut().max().unwrap();
        *m -= 1;
        total -= 1;
    }
    let mut out = Vec::new();
    for (ri, row) in cells.iter().enumerate() {
        let mut spans = Vec::new();
        for (i, w) in widths.iter().enumerate() {
            let cell = row.get(i).map(String::as_str).unwrap_or("");
            let mut clipped = String::new();
            let mut cw = 0;
            for ch in cell.chars() {
                let k = char_width(ch);
                if cw + k > *w {
                    break;
                }
                clipped.push(ch);
                cw += k;
            }
            let style = if ri == 0 { Style::Bold } else { Style::Plain };
            push_span(&mut spans, style, &clipped);
            push_span(&mut spans, Style::Plain, &" ".repeat(w - cw));
            if i + 1 < widths.len() {
                push_span(&mut spans, Style::Dim, " │ ");
            }
        }
        out.push(StyledLine { spans });
    }
    out
}

fn is_special(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("```")
        || t.starts_with('#')
        || t.starts_with('>')
        || t.starts_with("---")
        || is_table_row(line)
        || list_prefix(t).is_some()
}

/// `- `, `* `, `+ ` or `N. ` at the start: returns (marker, rest).
fn list_prefix(line: &str) -> Option<(String, &str)> {
    let t = line.trim_start();
    let indent = line.len() - t.len();
    if let Some(rest) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")) {
        return Some((format!("{}• ", " ".repeat(indent)), rest));
    }
    let digits = t.chars().take_while(char::is_ascii_digit).count();
    if digits > 0
        && let Some(rest) = t[digits..].strip_prefix(". ")
    {
        return Some((format!("{}{}. ", " ".repeat(indent), &t[..digits]), rest));
    }
    None
}

/// Render Markdown to at most-`width`-wide styled lines.
pub fn render(text: &str, width: usize) -> Vec<StyledLine> {
    let width = width.max(1);
    let text = sanitize(text);
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let t = line.trim_start();
        if let Some(lang) = t.strip_prefix("```") {
            let lang = lang.trim();
            let diff = lang.eq_ignore_ascii_case("diff");
            out.push(StyledLine {
                spans: vec![Span {
                    link: None,
                    style: Style::Dim,
                    text: if lang.is_empty() {
                        "│".into()
                    } else {
                        format!("│ {lang}")
                    },
                }],
            });
            i += 1;
            let lexer = profile(lang);
            let mut in_block = false;
            let mut code_lines = 0usize;
            while i < lines.len() && !lines[i].trim_start().starts_with("```") {
                let mut spans = vec![Span {
                    link: None,
                    style: Style::Dim,
                    text: "│ ".into(),
                }];
                if diff {
                    let style = match lines[i].trim_start().chars().next() {
                        Some('+') => Style::DiffAdd,
                        Some('-') => Style::DiffRemove,
                        _ => Style::Dim,
                    };
                    spans.push(Span {
                        link: None,
                        style,
                        text: lines[i].to_string(),
                    });
                } else {
                    match lexer {
                        Some(l) if code_lines < MAX_HIGHLIGHT_LINES => {
                            spans.extend(highlight_line(lines[i], l, &mut in_block));
                        }
                        _ => spans.push(Span {
                            link: None,
                            style: Style::Code,
                            text: lines[i].to_string(),
                        }),
                    }
                }
                out.push(StyledLine { spans });
                code_lines += 1;
                i += 1;
            }
            if code_lines > MAX_HIGHLIGHT_LINES {
                out.push(StyledLine {
                    spans: vec![Span {
                        link: None,
                        style: Style::Dim,
                        text: format!(
                            "│ … {} lines not highlighted",
                            code_lines - MAX_HIGHLIGHT_LINES
                        ),
                    }],
                });
            }
            i += 1;
            continue;
        }
        if t.trim().is_empty() {
            out.push(StyledLine::plain(""));
            i += 1;
            continue;
        }
        if let Some(h) = t.strip_prefix('#') {
            let level = h.chars().take_while(|c| *c == '#').count() + 1;
            let title = h.trim_start_matches('#').trim();
            let prefix = if level <= 2 { "" } else { "  " };
            out.push(StyledLine {
                spans: inline(&format!("{prefix}{title}"), Style::Heading),
            });
            i += 1;
            continue;
        }
        if t.starts_with("---") && t.chars().all(|c| c == '-' || c.is_whitespace()) {
            out.push(StyledLine {
                spans: vec![Span {
                    link: None,
                    style: Style::Dim,
                    text: "─".repeat(width),
                }],
            });
            i += 1;
            continue;
        }
        if t.starts_with('>') {
            let mut body = String::new();
            while i < lines.len() && lines[i].trim_start().starts_with('>') {
                body.push_str(lines[i].trim_start().trim_start_matches('>').trim());
                body.push(' ');
                i += 1;
            }
            for w in wrap_width(&body, width.saturating_sub(2)) {
                let mut spans = vec![Span {
                    link: None,
                    style: Style::Quote,
                    text: "│ ".into(),
                }];
                spans.extend(inline(&w, Style::Quote));
                out.push(StyledLine { spans });
            }
            continue;
        }
        if is_table_row(line) {
            let mut rows = Vec::new();
            while i < lines.len() && is_table_row(lines[i]) {
                rows.push(lines[i]);
                i += 1;
            }
            out.extend(render_table(&rows, width));
            continue;
        }
        if let Some((marker, rest)) = list_prefix(line) {
            let indent = display_width(&marker);
            let wrapped = wrap_width(rest, width.saturating_sub(indent));
            for (k, w) in wrapped.iter().enumerate() {
                let mut spans = vec![Span {
                    link: None,
                    style: Style::Plain,
                    text: if k == 0 {
                        marker.clone()
                    } else {
                        " ".repeat(indent)
                    },
                }];
                spans.extend(inline(w, Style::Plain));
                out.push(StyledLine { spans });
            }
            i += 1;
            continue;
        }
        // Paragraph: consecutive plain lines, joined and wrapped.
        let mut body = String::new();
        while i < lines.len() && !lines[i].trim().is_empty() && !is_special(lines[i]) {
            body.push_str(lines[i].trim());
            body.push(' ');
            i += 1;
        }
        for w in wrap_width(body.trim_end(), width) {
            out.push(StyledLine {
                spans: inline(&w, Style::Plain),
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn joined(l: &StyledLine) -> String {
        l.spans.iter().map(|s| s.text.as_str()).collect()
    }

    #[test]
    fn width_counts_wide_and_zero() {
        assert_eq!(display_width("abc"), 3);
        assert_eq!(display_width("ñ"), 1);
        assert_eq!(display_width("日本語"), 6);
        assert_eq!(display_width("e\u{0301}"), 1, "combining accent is zero");
        assert_eq!(display_width("😀"), 2);
        assert_eq!(char_width('\u{200b}'), 0);
    }

    #[test]
    fn control_bytes_never_reach_the_line() {
        let evil = "hola\u{1b}[31mrojo\u{7}fin";
        let clean = sanitize(evil);
        assert!(!clean.contains('\u{1b}'), "{clean:?}");
        assert!(clean.contains("^[[31m"), "{clean:?}");
        let out = render("hola\u{1b}]0;title\u{7} mundo", 40);
        for line in &out {
            for span in &line.spans {
                assert!(
                    !span.text.chars().any(|c| c.is_control()),
                    "{:?}",
                    span.text
                );
            }
        }
    }

    #[test]
    fn inline_styles_and_links() {
        let spans = inline("a **b** *i* `c` [x](http://u)", Style::Plain);
        let styles: Vec<Style> = spans.iter().map(|s| s.style).collect();
        assert!(styles.contains(&Style::Bold));
        assert!(styles.contains(&Style::Italic));
        assert!(styles.contains(&Style::Code));
        assert!(styles.contains(&Style::Link));
        let text: String = spans.iter().map(|s| s.text.as_str()).collect();
        assert!(text.contains("http://u"), "{text}");
        // Unmatched markers stay literal.
        let spans = inline("a **b", Style::Plain);
        let text: String = spans.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(text, "a **b");
    }

    #[test]
    fn headings_lists_quotes_and_rules() {
        let out = render("# Title\n- uno\n> cita\n---", 20);
        assert_eq!(out[0].spans[0].style, Style::Heading);
        assert_eq!(joined(&out[0]), "Title");
        assert_eq!(joined(&out[1]), "• uno");
        assert!(joined(&out[2]).starts_with("│ cita"));
        assert!(joined(&out[3]).starts_with('─'));
    }

    #[test]
    fn tables_align_columns() {
        let out = render("| a | b |\n|---|---|\n| x | y |", 20);
        assert_eq!(out.len(), 2, "separator row is skipped");
        assert_eq!(joined(&out[0]), "a │ b");
        assert_eq!(joined(&out[1]), "x │ y");
        assert_eq!(out[0].spans[0].style, Style::Bold, "header is bold");
        for line in &out {
            assert!(line.width() <= 20);
        }
    }

    #[test]
    fn fences_and_diffs() {
        let out = render("```rust\nlet x = 1;\n```", 30);
        assert!(joined(&out[0]).contains("rust"));
        assert!(joined(&out[1]).ends_with("let x = 1;"));
        let out = render("```diff\n-a\n+b\n c\n```", 30);
        let styles: Vec<Style> = out.iter().map(|l| l.spans.last().unwrap().style).collect();
        assert!(styles.contains(&Style::DiffRemove));
        assert!(styles.contains(&Style::DiffAdd));
    }

    #[test]
    fn paragraphs_wrap_to_width() {
        let text = "palabra ".repeat(20);
        for line in render(&text, 20) {
            assert!(line.width() <= 20, "{line:?}");
        }
        let wide = "日本語 ".repeat(10);
        for line in render(&wide, 12) {
            assert!(line.width() <= 12, "{line:?}");
        }
    }

    #[test]
    fn links_carry_a_sanitized_osc8_target() {
        let spans = inline("mira [docs](http://x/a) ya", Style::Plain);
        let link = spans.iter().find(|s| s.style == Style::Link).unwrap();
        assert_eq!(link.text, "docs");
        assert_eq!(link.link.as_deref(), Some("http://x/a"));
        // Escape bytes from the model never reach the OSC 8 payload.
        let spans = inline("[x](http://a\u{1b}]0;pwn\u{7}b)", Style::Plain);
        let link = spans.iter().find(|s| s.style == Style::Link).unwrap();
        let url = link.link.as_deref().unwrap();
        assert!(!url.chars().any(|c| c.is_control()), "{url:?}");
        assert!(url.contains("http://a"));
    }

    #[test]
    fn lexer_marks_tokens_by_language() {
        let styles = |l: &StyledLine| l.spans.iter().map(|s| s.style).collect::<Vec<_>>();
        let out = render("```rust\nfn main() { let x = 1; // fin\n```", 60);
        let st = styles(&out[1]);
        assert!(st.contains(&Style::Keyword), "{st:?}");
        assert!(st.contains(&Style::Number), "{st:?}");
        assert!(st.contains(&Style::Comment), "{st:?}");

        let out = render("```python\nx = \"hola\"\n```", 60);
        assert!(styles(&out[1]).contains(&Style::Str));

        // An open block comment carries into the next line.
        let out = render("```c\n/* uno\ndos */ int x;\n```", 60);
        assert!(styles(&out[1]).contains(&Style::Comment));
        assert!(styles(&out[2]).contains(&Style::Comment));
        assert!(styles(&out[2]).contains(&Style::Keyword));

        // Unknown language stays plain.
        let out = render("```nope\nfn main()\n```", 60);
        assert!(out[1].spans.iter().all(|s| s.style != Style::Keyword));

        // Aliases resolve.
        assert!(profile("ts").is_some());
        assert!(profile("yml").is_some());
        assert!(profile("nope").is_none());
    }

    #[test]
    fn lexer_caps_lines_per_block() {
        let body = "let x = 1;\n".repeat(205);
        let out = render(&format!("```rust\n{body}```"), 60);
        let last = out.last().unwrap();
        assert!(
            last.spans
                .last()
                .unwrap()
                .text
                .contains("5 lines not highlighted"),
            "{:?}",
            last.spans
        );
    }

    #[test]
    fn wrap_respects_width_and_newlines() {
        assert_eq!(wrap_width("hola mundo", 5), vec!["hola ", "mundo"]);
        assert_eq!(wrap_width("a\nb", 10), vec!["a", "b"]);
        assert_eq!(wrap_width("abcdefgh", 3), vec!["abc", "def", "gh"]);
        for line in wrap_width("una línea bastante larga con palabras", 7) {
            assert!(display_width(&line) <= 7, "{line:?}");
        }
    }

    #[test]
    fn fuzz_wrap_respects_width() {
        let mut st = 0xabcdef01_23456789;
        for _ in 0..5000 {
            let width = (crate::core::test_rand(&mut st) % 40 + 1) as usize;
            let len = (crate::core::test_rand(&mut st) % 200) as usize;
            let text: String = (0..len)
                .map(|_| {
                    char::from_u32((crate::core::test_rand(&mut st) % 0x10ffff) as u32)
                        .unwrap_or('x')
                })
                .collect();
            for line in wrap_width(&text, width) {
                let w = display_width(&line);
                // A single 2-column glyph cannot fit in 1 column.
                let unavoidable = w == 2 && width == 1 && line.chars().count() == 1;
                assert!(w <= width || unavoidable, "{line:?} > {width}");
            }
        }
    }

    #[test]
    fn fuzz_markdown_never_panics() {
        let mut st = 0x5eed_1234_abcd_0001u64;
        for _ in 0..5000 {
            let len = (crate::core::test_rand(&mut st) % 300) as usize;
            let bytes: Vec<u8> = (0..len)
                .map(|_| (crate::core::test_rand(&mut st) & 0xff) as u8)
                .collect();
            let text = String::from_utf8_lossy(&bytes);
            let width = (crate::core::test_rand(&mut st) % 60 + 1) as usize;
            let _ = render(&text, width);
        }
    }
}
