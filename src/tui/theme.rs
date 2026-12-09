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
}

pub fn ansi(style: Style) -> &'static str {
    match style {
        Style::Plain | Style::Assistant => "",
        Style::User => "\x1b[1m",
        Style::Tool => "\x1b[2m",
        Style::Error => "\x1b[31m",
    }
}
