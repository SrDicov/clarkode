//! One palette: semantic styles and their ANSI codes.

/// Semantic role of a transcript line. Only the drawing layer turns it into ANSI,
/// so wrapping and truncation always count real characters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    Plain,
    User,
    Tool,
    Error,
    Dim,
    Accent,
    Bold,
    Italic,
    Code,
    Link,
    Heading,
    Quote,
    DiffAdd,
    DiffRemove,
    /// Truecolor cell: foreground and background set together (half blocks).
    Cell {
        fg: (u8, u8, u8),
        bg: (u8, u8, u8),
    },
    Keyword,
    Str,
    Comment,
    Number,
}

pub fn ansi(style: Style) -> &'static str {
    match style {
        Style::Plain => "",
        Style::User => "\x1b[1m",
        Style::Tool => "\x1b[2m",
        Style::Error => "\x1b[31m",
        Style::Dim => "\x1b[2m",
        Style::Accent => "\x1b[36m",
        Style::Bold => "\x1b[1m",
        Style::Italic => "\x1b[3m",
        Style::Code => "\x1b[36m",
        Style::Link => "\x1b[4m",
        Style::Heading => "\x1b[1;36m",
        Style::Quote => "\x1b[2m",
        Style::DiffAdd => "\x1b[32m",
        Style::DiffRemove => "\x1b[31m",
        Style::Cell { .. } => "",
        Style::Keyword => "\x1b[35m",
        Style::Str => "\x1b[32m",
        Style::Comment => "\x1b[2m",
        Style::Number => "\x1b[33m",
    }
}

/// Write the escape for `style` into `out`. Returns true when something was
/// written (the caller then owes a reset).
pub fn write_style(style: Style, out: &mut String) -> bool {
    match style {
        Style::Cell { fg, bg } => {
            use std::fmt::Write;
            let _ = write!(
                out,
                "\x1b[38;2;{};{};{}m\x1b[48;2;{};{};{}m",
                fg.0, fg.1, fg.2, bg.0, bg.1, bg.2
            );
            true
        }
        other => {
            let code = ansi(other);
            out.push_str(code);
            !code.is_empty()
        }
    }
}
