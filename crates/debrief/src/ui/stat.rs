//! The log's stats pane: the commit under the cursor as `git log --stat`
//! shows it: IDs, author, date, the full message, then `path | N ++--`
//! per file and a summary line.

use std::borrow::Cow;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use unicode_width::UnicodeWidthStr;

use crate::app::{App, Row, StatPane, WORKING_ID, age};
use crate::theme::Palette;
use crate::vcs::{CommitStat, FileStat};

/// `(plus, minus)` bar lengths for a file's counts, scaled so the
/// widest count (`max` changed lines) fits `width` columns, as git does:
/// unscaled when it fits; scaled, a non-zero side keeps at least one.
/// Counts are `u64` so two `u32` sides never overflow.
pub fn bar(a: u64, r: u64, max: u64, width: usize) -> (usize, usize) {
    let w = width as u64;
    if max <= w {
        return (a as usize, r as usize);
    }
    let scale = |n: u64| {
        if n == 0 {
            0
        } else {
            (u128::from(n) * u128::from(w) / u128::from(max)).max(1) as u64
        }
    };
    let total = scale(a + r).min(w);
    let plus = scale(a).min(total);
    let minus = total - plus;
    let minus = if r > 0 { minus.max(1) } else { minus };
    let plus = if minus + plus > total {
        total - minus
    } else {
        plus
    };
    (plus as usize, minus as usize)
}

/// Days since 1970-01-01 as (year, month, day) (Howard Hinnant's
/// `civil_from_days`).
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

/// `then` as `2026-10-09 18:02 UTC (3h ago)`.
pub fn date_label(now: i64, then: i64) -> String {
    let (y, mo, d) = civil(then.div_euclid(86_400));
    let s = then.rem_euclid(86_400);
    format!(
        "{y:04}-{mo:02}-{d:02} {:02}:{:02} UTC ({} ago)",
        s / 3600,
        s / 60 % 60,
        age(now, then)
    )
}

/// `N files changed, X insertions(+), Y deletions(-)`.
pub fn summary(files: &[FileStat]) -> String {
    let add: u64 = files.iter().filter_map(|f| f.added).map(u64::from).sum();
    let del: u64 = files.iter().filter_map(|f| f.removed).map(u64::from).sum();
    let s = |n: u64, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
    format!(
        "{}, {}, {}",
        s(files.len() as u64, "file changed", "files changed"),
        s(add, "insertion(+)", "insertions(+)"),
        s(del, "deletion(-)", "deletions(-)")
    )
}

fn file_label(f: &FileStat) -> Cow<'_, str> {
    match &f.old_path {
        Some(o) => Cow::Owned(format!("{o} → {}", f.path)),
        None => Cow::Borrowed(&f.path),
    }
}

/// `s` cut from the left behind `…`, or padded, to `w` columns.
fn fit_start(s: &str, w: usize) -> String {
    let n = s.width();
    if n <= w {
        return format!("{s}{}", " ".repeat(w - n));
    }
    let mut out: Vec<char> = Vec::new();
    let mut used = 1;
    for c in s.chars().rev() {
        let cw = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        if used + cw > w {
            break;
        }
        used += cw;
        out.push(c);
    }
    out.reverse();
    let body: String = out.into_iter().collect();
    format!("…{body}{}", " ".repeat(w.saturating_sub(used)))
}

fn changed(f: &FileStat) -> u64 {
    u64::from(f.added.unwrap_or(0)) + u64::from(f.removed.unwrap_or(0))
}

#[derive(Debug)]
struct FileColumns {
    max: u64,
    num_w: usize,
    path_w: usize,
    bar_w: usize,
}

impl FileColumns {
    fn new(files: &[FileStat], width: usize) -> Self {
        let mut max = 0;
        let mut num_w = 1;
        let mut path_w = 0;
        for f in files {
            let n = changed(f);
            max = max.max(n);
            num_w = num_w.max(if f.added.is_some() {
                n.checked_ilog10().unwrap_or(0) as usize + 1
            } else {
                3
            });
            path_w = path_w.max(file_label(f).width());
        }
        // Leave the bar a third of the pane (or all it needs).
        let reserve = usize::try_from(max).unwrap_or(usize::MAX).min(width / 3);
        let path_w = path_w.min(width.saturating_sub(num_w + 4 + reserve)).max(1);
        let bar_w = width.saturating_sub(path_w + 3 + num_w + 1).max(1);
        Self {
            max,
            num_w,
            path_w,
            bar_w,
        }
    }

    fn line(&self, pal: &Palette, f: &FileStat) -> Line<'static> {
        let Self {
            max,
            num_w,
            path_w,
            bar_w,
        } = *self;
        let text = Style::new().fg(pal.text);
        let mut spans = vec![
            Span::styled(fit_start(&file_label(f), path_w), text),
            Span::styled(" | ", Style::new().fg(pal.muted)),
        ];
        match (f.added, f.removed) {
            (Some(a), Some(r)) => {
                let (p, m) = bar(a.into(), r.into(), max, bar_w);
                spans.push(Span::styled(format!("{:>num_w$} ", changed(f)), text));
                spans.push(Span::styled("+".repeat(p), Style::new().fg(pal.green)));
                spans.push(Span::styled("-".repeat(m), Style::new().fg(pal.red)));
            }
            _ => spans.push(Span::styled(
                format!("{:>num_w$}", "Bin"),
                Style::new().fg(pal.muted),
            )),
        }
        Line::from(spans)
    }
}

const WRAP: Wrap = Wrap { trim: false };

fn row_count(line: Line<'_>, width: u16) -> usize {
    Paragraph::new(line).wrap(WRAP).line_count(width)
}

/// The end of each source line in wrapped row coordinates.
#[derive(Debug)]
struct RowEnds(Vec<usize>);

impl RowEnds {
    fn new(heights: impl Iterator<Item = usize>) -> Self {
        Self(
            heights
                .scan(0, |end, height| {
                    *end += height;
                    Some(*end)
                })
                .collect(),
        )
    }

    fn before(&self, index: usize) -> usize {
        index.checked_sub(1).map_or(0, |i| self.0[i])
    }

    fn total(&self) -> usize {
        self.before(self.0.len())
    }
}

/// Width-dependent layout of the immutable stats. The header's relative
/// date is recomputed at draw time.
#[derive(Debug)]
pub(crate) struct StatLayout {
    columns: FileColumns,
    files: RowEnds,
    message: Vec<String>,
    message_rows: RowEnds,
    footer: String,
    footer_rows: usize,
}

impl StatLayout {
    pub(crate) fn new(stat: &CommitStat, width: u16) -> Self {
        let columns = FileColumns::new(&stat.files, width as usize);
        let fits = columns.path_w + 3 + columns.num_w + 1 + columns.bar_w <= width as usize;
        let files = RowEnds::new(stat.files.iter().map(|f| {
            // Printable ASCII paths fit by construction. Measure other paths
            // and very narrow panes with the same wrapper used to draw them.
            if fits
                && f.old_path.is_none()
                && f.path.bytes().all(|b| b.is_ascii_graphic() || b == b' ')
            {
                return 1;
            }
            row_count(columns.line(&crate::theme::MOCHA, f), width)
        }));
        let message: Vec<String> = stat.message.lines().map(str::to_owned).collect();
        let message_rows = RowEnds::new(message.iter().map(|s| row_count(Line::raw(s), width)));
        let footer = if stat.files.is_empty() {
            "(no files changed)".to_owned()
        } else {
            summary(&stat.files)
        };
        let footer_rows = row_count(Line::raw(&footer), width);
        Self {
            columns,
            files,
            message,
            message_rows,
            footer,
            footer_rows,
        }
    }
}

/// Collect just the source lines that intersect the visible wrapped rows.
struct Viewport<'a> {
    lines: Vec<Line<'a>>,
    skip: usize,
    remaining: usize,
    offset: u16,
}

impl<'a> Viewport<'a> {
    fn push(&mut self, rows: usize, line: impl FnOnce() -> Line<'a>) {
        if self.remaining == 0 {
            return;
        }
        if self.skip >= rows {
            self.skip -= rows;
            return;
        }
        if self.lines.is_empty() {
            self.offset = self.skip as u16;
        }
        self.remaining = self.remaining.saturating_sub(rows - self.skip);
        self.skip = 0;
        self.lines.push(line());
    }

    fn push_indexed(&mut self, rows: &RowEnds, len: usize, line: impl Fn(usize) -> Line<'a>) {
        let start = rows.0[..len].partition_point(|end| *end <= self.skip);
        self.skip -= rows.before(start);
        for i in start..len {
            if self.remaining == 0 {
                break;
            }
            self.push(rows.0[i] - rows.before(i), || line(i));
        }
    }
}

fn stat_header<'a>(row: &'a Row, pal: &Palette, stat: &CommitStat) -> Line<'a> {
    if row.info.commit == WORKING_ID {
        return Line::styled("Working copy (uncommitted)", Style::new().fg(pal.yellow));
    }
    // One header line first, so a short pane reaches the files soon.
    let c = &row.info.commit;
    let mut head = vec![Span::styled(
        c.get(..12).unwrap_or(c),
        Style::new().fg(pal.purple),
    )];
    if let Some(ch) = &row.info.change {
        head.push(Span::styled(
            format!("  change {}", ch.get(..12).unwrap_or(ch)),
            Style::new().fg(pal.pink),
        ));
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    head.extend([
        Span::styled(format!("  {}", stat.author), Style::new().fg(pal.blue)),
        Span::styled(format!(" <{}>", stat.email), Style::new().fg(pal.muted)),
        Span::styled(
            format!("  {}", date_label(now, stat.time)),
            Style::new().fg(pal.green),
        ),
    ]);
    Line::from(head)
}

/// Draw the pane, scrolled by [`App::stat_scroll`]. When it all fits it
/// is shown whole. Otherwise, at the top a long message is cut at half
/// the pane so the files show; scrolled, the whole message is shown, and
/// the scroll range covers every line of it.
pub(super) fn draw(frame: &mut Frame, app: &App, area: Rect, side_by_side: bool) {
    let pal = &app.theme().palette;
    let block = Block::new()
        .borders(if side_by_side {
            Borders::LEFT
        } else {
            Borders::TOP
        })
        .border_style(Style::new().fg(pal.muted));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let inner = Rect {
        x: inner.x + 1,
        width: inner.width.saturating_sub(1),
        ..inner
    };
    let wrap = |lines| Paragraph::new(lines).wrap(WRAP);
    let full = match app.stat_pane() {
        None => return,
        Some(StatPane::Loading) => {
            vec![Line::styled("loading…", Style::new().fg(pal.muted))]
        }
        Some(StatPane::Error(e)) => vec![Line::styled(e, Style::new().fg(pal.red))],
        Some(StatPane::Ready(s)) => {
            let w = inner.width;
            if w == 0 {
                app.set_stat_max_scroll(0);
                return;
            }
            let h = inner.height as usize;
            let layout = app.stat_layout(&s, w);
            let row = &app.rows()[app.cursor()];
            let header = stat_header(row, pal, &s);
            let header_rows = row_count(header.clone(), w);
            let message_len = if row.info.commit == WORKING_ID {
                0
            } else {
                layout.message.len()
            };
            let total = header_rows
                + layout.message_rows.before(message_len)
                + 1 // blank line
                + layout.files.total()
                + layout.footer_rows;
            let max_scroll = total.saturating_sub(h);
            app.set_stat_max_scroll(max_scroll);
            let scroll = app.stat_scroll();
            let mut viewport = Viewport {
                lines: Vec::new(),
                // Keep the scroll range and the original Paragraph's u16 offset.
                skip: if max_scroll == 0 {
                    0
                } else {
                    scroll.min(u16::MAX as usize)
                },
                remaining: h,
                offset: 0,
            };
            viewport.push(header_rows, || header);
            let cap = (h / 2).max(2);
            let capped = max_scroll > 0 && scroll == 0 && !s.files.is_empty() && message_len > cap;
            let visible_message_len = if capped { cap - 1 } else { message_len };
            viewport.push_indexed(&layout.message_rows, visible_message_len, |i| {
                let mut style = Style::new().fg(pal.text);
                if i == 0 {
                    style = style.add_modifier(Modifier::BOLD);
                }
                Line::styled(layout.message[i].as_str(), style)
            });
            if capped {
                viewport.push(1, || Line::styled("…", Style::new().fg(pal.muted)));
            }
            viewport.push(1, || Line::raw(""));
            viewport.push_indexed(&layout.files, s.files.len(), |i| {
                layout.columns.line(pal, &s.files[i])
            });
            viewport.push(layout.footer_rows, || {
                Line::styled(layout.footer.as_str(), Style::new().fg(pal.muted))
            });

            frame.render_widget(wrap(viewport.lines).scroll((viewport.offset, 0)), inner);
            super::scrollbar::draw(frame, app, "stat", inner, total.max(h), scroll);
            return;
        }
    };
    app.set_stat_max_scroll(0);
    frame.render_widget(wrap(full), inner);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file_lines(pal: &Palette, files: &[FileStat], width: usize) -> Vec<Line<'static>> {
        let columns = FileColumns::new(files, width);
        files.iter().map(|f| columns.line(pal, f)).collect()
    }

    #[test]
    fn stat_file_viewport_matches_wrapped_paragraph() {
        use ratatui::buffer::Buffer;
        use ratatui::widgets::Widget;

        let stat = CommitStat {
            author: String::new(),
            email: String::new(),
            message: String::new(),
            time: 0,
            files: vec![
                FileStat {
                    path: "src/deeply/nested/a long filename.rs".into(),
                    old_path: None,
                    added: Some(99),
                    removed: Some(91),
                },
                FileStat {
                    path: "new/目録/👩‍💻/file.rs".into(),
                    old_path: Some("old/dir/file.rs".into()),
                    added: Some(u32::MAX),
                    removed: Some(1),
                },
                FileStat {
                    path: "image.png".into(),
                    old_path: None,
                    added: None,
                    removed: None,
                },
            ],
        };
        let pal = &crate::theme::MOCHA;
        for width in [1, 6, 16, 59, 128] {
            let layout = StatLayout::new(&stat, width);
            let full = Paragraph::new(file_lines(pal, &stat.files, width as usize)).wrap(WRAP);
            let total = full.line_count(width);
            assert_eq!(layout.files.total(), total, "width {width}");
            for skip in 0..=total {
                let area = Rect::new(0, 0, width, 2);
                let mut expected = Buffer::empty(area);
                full.clone()
                    .scroll((skip as u16, 0))
                    .render(area, &mut expected);
                let mut viewport = Viewport {
                    lines: Vec::new(),
                    skip,
                    remaining: area.height as usize,
                    offset: 0,
                };
                viewport.push_indexed(&layout.files, stat.files.len(), |i| {
                    layout.columns.line(pal, &stat.files[i])
                });
                let mut actual = Buffer::empty(area);
                Paragraph::new(viewport.lines)
                    .wrap(WRAP)
                    .scroll((viewport.offset, 0))
                    .render(area, &mut actual);
                assert_eq!(actual, expected, "width {width}, scroll {skip}");
            }
        }
    }

    #[test]
    fn bars_scale_to_the_widest_count() {
        assert_eq!(bar(3, 2, 5, 40), (3, 2), "fits: unscaled");
        assert_eq!(bar(100, 0, 100, 10), (10, 0));
        assert_eq!(bar(50, 50, 100, 10), (5, 5));
        assert_eq!(bar(1, 0, 1000, 10), (1, 0), "non-zero keeps one");
        assert_eq!(bar(0, 1, 1000, 10), (0, 1));
        assert_eq!(bar(999, 1, 1000, 10), (9, 1));
        assert_eq!(bar(0, 0, 1000, 10), (0, 0));
    }

    #[test]
    fn huge_counts_sum_in_u64_and_scale() {
        let f = |p: &str, a, r| FileStat {
            path: p.into(),
            old_path: None,
            added: Some(a),
            removed: Some(r),
        };
        let files = vec![f("a", u32::MAX, 1), f("b", 1, u32::MAX)];
        assert_eq!(
            summary(&files),
            "2 files changed, 4294967296 insertions(+), 4294967296 deletions(-)"
        );
        let text: Vec<String> = file_lines(&crate::theme::MOCHA, &files, 40)
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert!(text[0].starts_with("a | 4294967296 +"), "{text:?}");
        assert!(text[0].ends_with("+-"), "{text:?}");
        assert!(text.iter().all(|l| l.chars().count() <= 40), "{text:?}");
        let big = u64::from(u32::MAX) + 1;
        assert_eq!(bar(big, 0, big, 10), (10, 0));
    }

    #[test]
    fn dates_are_utc_with_age() {
        assert_eq!(date_label(60, 0), "1970-01-01 00:00 UTC (1m ago)");
        assert_eq!(
            date_label(1_791_581_658, 1_791_581_658 - 7200),
            "2026-10-09 19:34 UTC (2h ago)"
        );
        assert_eq!(civil(-1), (1969, 12, 31));
        assert_eq!(civil(11_016), (2000, 2, 29));
    }

    #[test]
    fn summary_and_rows() {
        let f = |p: &str, o: Option<&str>, a, r| FileStat {
            path: p.into(),
            old_path: o.map(str::to_string),
            added: a,
            removed: r,
        };
        let files = vec![
            f("a.rs", None, Some(1), Some(0)),
            f("new.rs", Some("old.rs"), Some(2), Some(2)),
            f("img.png", None, None, None),
        ];
        assert_eq!(
            summary(&files),
            "3 files changed, 3 insertions(+), 2 deletions(-)"
        );
        assert_eq!(
            summary(&files[..1]),
            "1 file changed, 1 insertion(+), 0 deletions(-)"
        );
        let text: Vec<String> = file_lines(&crate::theme::MOCHA, &files, 40)
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert_eq!(
            text,
            [
                "a.rs            |   1 +",
                "old.rs → new.rs |   4 ++--",
                "img.png         | Bin",
            ]
        );
    }
}
