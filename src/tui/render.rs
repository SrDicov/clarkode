//! Painting and hit-testing: regions, span wrapping, the frame and the mouse
//! mapping. All the terminal math lives here; `mod.rs` owns state and input.

use super::*;

/// Composer grows from 1 to this many rows.
const MAX_COMPOSER_ROWS: usize = 6;
/// Most command suggestions shown at once.
const MAX_POPUP_ROWS: usize = 6;

/// One row of the viewport, with where it came from so mouse clicks can map
/// screen coordinates back to a block.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct WindowRow {
    pub(super) line: markdown::StyledLine,
    /// (block index, line index) when the row comes from the transcript.
    pub(super) origin: Option<(usize, usize)>,
}

/// Hard-wrap one styled line at `width`, keeping each span's style.
pub(super) fn wrap_styled(line: &markdown::StyledLine, width: usize) -> Vec<markdown::StyledLine> {
    let width = width.max(1);
    let mut out = Vec::new();
    let mut cur: Vec<markdown::Span> = Vec::new();
    let mut cur_w = 0;
    for span in &line.spans {
        let mut chunk = String::new();
        for ch in span.text.chars() {
            let cw = markdown::char_width(ch);
            if cur_w > 0 && cur_w + cw > width {
                if !chunk.is_empty() {
                    cur.push(markdown::Span {
                        link: None,
                        style: span.style,
                        text: std::mem::take(&mut chunk),
                    });
                }
                out.push(markdown::StyledLine {
                    spans: std::mem::take(&mut cur),
                });
                cur_w = 0;
            }
            chunk.push(ch);
            cur_w += cw;
        }
        if !chunk.is_empty() {
            cur.push(markdown::Span {
                link: None,
                style: span.style,
                text: chunk,
            });
        }
    }
    out.push(markdown::StyledLine { spans: cur });
    out
}

/// Send text to the terminal clipboard via OSC 52. Terminals that ignore it
/// leave the user with Shift+drag, which the status line says.
pub(super) fn copy_osc52(text: &str) {
    let mut b64 = Vec::new();
    crate::deepseek::base64_encode_into(text.as_bytes(), &mut b64);
    let seq = format!("\x1b]52;c;{}\x07", String::from_utf8_lossy(&b64));
    let mut out = std::io::stdout();
    let _ = out.write_all(seq.as_bytes());
    let _ = out.flush();
}

/// Display columns of a plain string.
pub(super) fn display_cols(s: &str) -> usize {
    markdown::display_width(s)
}

pub(super) fn truncate(s: &str, width: usize) -> String {
    s.chars().take(width).collect()
}

/// Compact token count for tight status lines: 923, 1.6k, 12.3k, 1.2M.
pub(super) fn fmt_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1e6)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1e3)
    } else {
        n.to_string()
    }
}

/// Header bar: the left text plus a right-aligned PLAN badge.
fn header_row(header: &str, plan: bool, cols: usize) -> markdown::StyledLine {
    let text = if plan {
        let badge = " PLAN ";
        let width = cols.saturating_sub(badge.chars().count());
        let left = truncate(header, width);
        let pad = width.saturating_sub(left.chars().count());
        format!("{left}{}{badge}", " ".repeat(pad))
    } else {
        truncate(header, cols)
    };
    markdown::StyledLine {
        spans: vec![markdown::Span {
            link: None,
            style: Style::Plain,
            text: truncate(&text, cols),
        }],
    }
}

impl Tui {
    /// Logical composer lines: the input split at real newlines.
    pub(super) fn input_lines(&self) -> Vec<String> {
        let text: String = self.input.iter().collect();
        let mut lines: Vec<String> = text.split('\n').map(str::to_string).collect();
        if lines.is_empty() {
            lines.push(String::new());
        }
        lines
    }

    /// (first visible line, number of visible lines): at most 6, following
    /// the cursor.
    pub(super) fn composer_window(&self) -> (usize, usize) {
        let total = self.input_lines().len();
        let n = total.min(MAX_COMPOSER_ROWS);
        let cur = self.cursor_line();
        let start = if cur < n { 0 } else { cur + 1 - n };
        (start, n)
    }

    /// Index of the line that holds the cursor.
    pub(super) fn cursor_line(&self) -> usize {
        self.input[..self.cursor]
            .iter()
            .filter(|c| **c == '\n')
            .count()
    }

    /// Rendered composer rows, one per logical line of the window. Spans are
    /// built directly so the text is moved, never cloned.
    pub(super) fn composer_rows(&self, cols: usize) -> Vec<markdown::StyledLine> {
        let lines = self.input_lines();
        let (start, n) = self.composer_window();
        let avail = cols.saturating_sub(2).max(1);
        (start..start + n)
            .map(|i| {
                let l = &lines[i];
                let mark = if i == 0 {
                    if self.plan { "◈ " } else { "› " }
                } else {
                    "  "
                };
                // A paste token is shown as its label, not as its content.
                let l: String = l
                    .chars()
                    .map(|c| match Self::paste_token(c) {
                        Some(i) if i < self.pastes.len() => {
                            format!("[pasted {} lines]", self.pastes[i].lines().count().max(1))
                        }
                        _ => c.to_string(),
                    })
                    .collect();
                let shown = if display_cols(&l) > avail {
                    l.chars().skip(display_cols(&l) - avail).collect()
                } else {
                    l
                };
                let shown: String = if shown.chars().count() > avail {
                    shown.chars().take(avail).collect()
                } else {
                    shown
                };
                let mut spans = Vec::with_capacity(2);
                spans.push(markdown::Span {
                    link: None,
                    style: if i == 0 { Style::Accent } else { Style::Plain },
                    text: mark.to_string(),
                });
                if !shown.is_empty() {
                    spans.push(markdown::Span {
                        link: None,
                        style: Style::Plain,
                        text: shown,
                    });
                }
                markdown::StyledLine { spans }
            })
            .collect()
    }

    /// The visible transcript rows, bottom-anchored, each tagged with where it
    /// came from (blocks are indexed from the front of the deque).
    pub(super) fn window(&self, height: usize, width: usize) -> Vec<WindowRow> {
        let want = height + self.scroll;
        let mut rev: Vec<WindowRow> = Vec::with_capacity(want);
        if !self.stream.is_empty() {
            // Only the open tail is rendered again each frame.
            for l in markdown::render(&self.stream, width).iter().rev() {
                if rev.len() >= want {
                    break;
                }
                rev.push(WindowRow {
                    line: l.clone(),
                    origin: None,
                });
            }
        }
        'outer: for (bi, block) in self.display.iter().enumerate().rev() {
            let shown = block.shown(self.details);
            if shown < block.lines.len() {
                if rev.len() >= want {
                    break;
                }
                rev.push(WindowRow {
                    line: markdown::StyledLine {
                        spans: vec![markdown::Span {
                            link: None,
                            style: Style::Dim,
                            text: format!("  … {} more (click)", block.lines.len() - shown),
                        }],
                    },
                    origin: Some((bi, shown)),
                });
            }
            for (li, line) in block.lines[..shown].iter().enumerate().rev() {
                for l in wrap_styled(line, width).into_iter().rev() {
                    if rev.len() >= want {
                        break 'outer;
                    }
                    rev.push(WindowRow {
                        line: l,
                        origin: Some((bi, li)),
                    });
                }
            }
        }
        let mut window: Vec<WindowRow> = rev.into_iter().skip(self.scroll).take(height).collect();
        window.reverse();
        while window.len() < height {
            window.insert(
                0,
                WindowRow {
                    line: markdown::StyledLine { spans: Vec::new() },
                    origin: None,
                },
            );
        }
        window
    }

    /// Handle one mouse report. Coordinates are 1-based terminal cells.
    pub(super) fn on_mouse(&mut self, m: Mouse, rows: usize, cols: usize) {
        let rows = rows.max(3);
        let (_, n) = self.composer_window();
        let popup_rows = self.popup().len().min(MAX_POPUP_ROWS);
        let height = rows.saturating_sub(2 + n + popup_rows);
        match m.button {
            MouseButton::WheelUp => self.scroll = self.scroll.saturating_add(3),
            MouseButton::WheelDown => self.scroll = self.scroll.saturating_sub(3),
            MouseButton::Left if m.press => {
                if (2..2 + height).contains(&m.y) {
                    let row = m.y - 2;
                    let window = self.window(height, cols);
                    let Some((bi, li)) = window.get(row).and_then(|w| w.origin) else {
                        return;
                    };
                    let Some(block) = self.display.get_mut(bi) else {
                        return;
                    };
                    if block.head > 0 {
                        block.collapsed = !block.collapsed;
                    }
                    if let Some(text) = block.copy.clone() {
                        copy_osc52(&text);
                        self.status = "copied (OSC 52); otherwise Shift+drag".into();
                    }
                    let _ = li;
                } else if (2 + height..2 + height + popup_rows).contains(&m.y) {
                    let row = m.y - 2 - height;
                    if self.popup().get(row).is_some() {
                        self.popup_sel = row;
                        self.complete_popup();
                    }
                } else if (2 + height + popup_rows..2 + height + popup_rows + n).contains(&m.y) {
                    // Composer click: move the cursor to that cell.
                    let line = self.composer_window().0 + (m.y - 2 - height - popup_rows);
                    let lines = self.input_lines();
                    let Some(text) = lines.get(line) else { return };
                    let avail = cols.saturating_sub(2).max(1);
                    if display_cols(text) > avail {
                        return; // scrolled row: the mapping would lie
                    }
                    let mut idx: usize = lines[..line].iter().map(|l| l.chars().count() + 1).sum();
                    idx += m.x.saturating_sub(3).min(text.chars().count());
                    self.cursor = idx.min(self.input.len());
                }
            }
            _ => {}
        }
    }

    pub(super) fn footer(&self, cols: usize) -> String {
        let m = self.metrics;
        let total = m.cache_hit + m.cache_miss;
        let pct = m
            .cache_hit
            .checked_mul(100)
            .and_then(|n| n.checked_div(total))
            .unwrap_or(0);
        let right = format!(
            "ctx {} · {:.0}t/s · in {} out {} · ${:.4} · cache {}% · {:.1}MiB",
            fmt_tokens(m.context_tokens as u64),
            m.speed_tps,
            fmt_tokens(m.in_tokens),
            fmt_tokens(m.out_tokens),
            m.cost_usd,
            pct,
            self.rss_kb as f64 / 1024.0
        );
        let left = format!(" {}{}", if self.plan { "PLAN · " } else { "" }, self.status);
        // The metrics are the point of the footer: cut the status, not them.
        let left = truncate(&left, cols.saturating_sub(right.chars().count()));
        let pad = cols.saturating_sub(left.chars().count() + right.chars().count());
        truncate(&format!("{left}{}{right}", " ".repeat(pad)), cols)
    }

    #[cfg(test)]
    pub(super) fn frame(&self, rows: usize, cols: usize) -> Vec<String> {
        self.frame_styled(rows, cols)
            .iter()
            .map(|l| l.spans.iter().map(|s| s.text.as_str()).collect())
            .collect()
    }

    pub(super) fn frame_styled(&self, rows: usize, cols: usize) -> Vec<markdown::StyledLine> {
        let rows = rows.max(3);
        let mut out = Vec::with_capacity(rows);
        out.push(header_row(&self.header, self.plan, cols));
        let (_, n) = self.composer_window();
        let popup = self.popup();
        let popup_rows = popup.len().min(MAX_POPUP_ROWS);
        let height = rows - 2 - n - popup_rows;
        out.extend(self.window(height, cols).into_iter().map(|w| w.line));
        for i in 0..popup_rows {
            let Some((name, desc)) = popup.get(i) else {
                break;
            };
            let sel = i == self.popup_sel.min(popup_rows.saturating_sub(1));
            out.push(markdown::StyledLine {
                spans: vec![markdown::Span {
                    style: if sel { Style::Accent } else { Style::Dim },
                    // Argument suggestions carry a short description too.
                    text: truncate(&format!(" /{name}  {desc}"), cols),
                    link: None,
                }],
            });
        }
        for row in self.composer_rows(cols) {
            out.push(row);
        }
        out.push(markdown::StyledLine {
            spans: vec![markdown::Span {
                style: Style::Dim,
                text: truncate(&self.footer(cols), cols),
                link: None,
            }],
        });
        out
    }

    pub(super) fn cursor(&self, rows: usize, cols: usize) -> (usize, usize) {
        let rows = rows.max(3);
        let (start, n) = self.composer_window();
        let line = self.cursor_line();
        let col_in_line = self.input[..self.cursor]
            .iter()
            .rev()
            .take_while(|c| **c != '\n')
            .count();
        // 1-based ANSI row of the composer line that holds the cursor.
        let input_row = rows - n + (line - start);
        (input_row, (3 + col_in_line).min(cols.max(1)))
    }

    pub(super) fn draw(&mut self, term: &mut Terminal) -> io::Result<()> {
        self.refresh_rss();
        let (rows, cols) = term.size();
        let (rows, cols) = (rows as usize, cols as usize);
        self.cols = cols;
        let frame = self.frame_styled(rows, cols);
        // Synchronized output: the terminal paints the frame atomically.
        // Unknown private modes are ignored, so no capability query is needed.
        let sync = std::env::var_os("CLARKODE_SYNC").is_none_or(|v| v != "0");
        let mut out = std::mem::take(&mut self.frame_buf);
        out.clear();
        if sync {
            out.push_str("\x1b[?2026h");
        }
        out.push_str("\x1b[H");
        for (i, line) in frame.iter().enumerate() {
            if i == 0 {
                out.push_str("\x1b[7m");
            }
            for span in &line.spans {
                if let Some(url) = &span.link {
                    out.push_str(&format!("\x1b]8;;{url}\x1b\\"));
                }
                let styled = theme::write_style(span.style, &mut out);
                out.push_str(&span.text);
                if styled {
                    out.push_str("\x1b[0m");
                }
                if span.link.is_some() {
                    out.push_str("\x1b]8;;\x1b\\");
                }
            }
            if i == 0 {
                out.push_str("\x1b[0m");
            }
            out.push_str("\x1b[K");
            if i + 1 < frame.len() {
                out.push_str("\r\n");
            }
        }
        // Clear below: after a resize the old frame may be taller.
        out.push_str("\x1b[J");
        let (r, c) = self.cursor(rows, cols);
        out.push_str(&format!("\x1b[{r};{c}H"));
        if sync {
            out.push_str("\x1b[?2026l");
        }
        let res = term.write_all(out.as_bytes());
        self.frame_buf = out;
        res
    }
}
