//! One palette: semantic styles and their ANSI codes.

/// Semantic role of a transcript line. Only the drawing layer turns it into ANSI,
/// so wrapping and truncation always count real characters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    Plain,
    User,
    Assistant,
    Tool,
    Error,
    Dim,
    Bold,
    Italic,
    Code,
    Link,
    Heading,
    Quote,
    DiffAdd,
    DiffRemove,
}

pub fn ansi(style: Style) -> &'static str {
    match style {
        Style::Plain | Style::Assistant => "",
        Style::User => "\x1b[1m",
        Style::Tool => "\x1b[2m",
        Style::Error => "\x1b[31m",
        Style::Dim => "\x1b[2m",
        Style::Bold => "\x1b[1m",
        Style::Italic => "\x1b[3m",
        Style::Code => "\x1b[36m",
        Style::Link => "\x1b[4m",
        Style::Heading => "\x1b[1;36m",
        Style::Quote => "\x1b[2m",
        Style::DiffAdd => "\x1b[32m",
        Style::DiffRemove => "\x1b[31m",
    }
}
