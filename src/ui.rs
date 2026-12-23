//! Drawing. The list area: each column clipped to its width, a list taller than
//! the body cut to `rows-1` lines and `  +N (+M) more` (open tasks cut, then
//! done and canceled), a second column as wide as its longest line (at most
//! half the pane) flush with the right edge. On top of it: the cursor, the bar,
//! the move, priority and view prompts, and the create and rename forms.

use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Widget};

use crate::app::{App, Description, Form, FormFocus, FormKind, MOVES, Mode, char_width};
use crate::listing::{Row, Task};

const GUTTER: usize = 2;
const IDLE_HINTS: [&str; 2] = ["(↑↓←→ select, n new, v view, q)", "(↑↓←→ n v q)"];
const CURSOR_HINTS: [&str; 2] = [
    "(⏎ edit, m move, p prio, r rename, n new, v view, esc)",
    "(⏎ m p r n v esc)",
];

/// Draw the pane. Returns where the text cursor belongs, if it shows at all.
pub fn render(area: Rect, buf: &mut Buffer, app: &mut App) -> Option<Position> {
    let foot_height = match app.mode {
        Mode::Form(Form {
            kind: FormKind::Create { .. },
            ..
        }) => 8,
        Mode::Form(_) => 3,
        _ => 1,
    }
    .min(area.height);
    let body = Rect {
        height: area.height - foot_height,
        ..area
    };
    let foot = Rect {
        y: area.y + body.height,
        height: foot_height,
        ..area
    };
    render_body(body, buf, app);
    if matches!(app.mode, Mode::Form(_)) {
        return render_form(foot, buf, app);
    }
    if foot.height > 0 {
        buf.set_line(foot.x, foot.y, &bar(app, foot.width as usize), foot.width);
    }
    None
}

/// Column widths for a pane `cols` wide whose second list's longest line is
/// `longest`: the second takes what it needs up to half the pane less the
/// gutter, the primary the rest.
pub fn split(cols: usize, longest: usize) -> (usize, usize) {
    let right = longest.min(cols.saturating_sub(GUTTER) / 2).max(1);
    let left = cols.saturating_sub(right + GUTTER).max(1);
    (left, right)
}

/// Which rows of a column fit `height` lines: the first shown, how many, and
/// how many rows the `+N more` line stands for (0: none). Without a cursor the
/// column shows its top. With one it scrolls, as little as keeps the cursor
/// in view; `offset` carries the scroll between frames.
pub fn window(
    total: usize,
    height: usize,
    cursor: Option<usize>,
    offset: &mut usize,
) -> (usize, usize, usize) {
    if height == 0 {
        return (0, 0, 0);
    }
    let Some(c) = cursor else {
        *offset = 0;
        return if total > height {
            (0, height - 1, total - height + 1)
        } else {
            (0, total, 0)
        };
    };
    if total <= height {
        *offset = 0;
        return (0, total, 0);
    }
    if height == 1 {
        *offset = c;
        return (c, 1, 0);
    }
    let last_start = total - height;
    // Rows shown from `s`: all the rest at the bottom, else one fewer than the
    // height, the last line being `+N more`.
    let shown = |s: usize| {
        if s >= last_start {
            total - s
        } else {
            height - 1
        }
    };
    let mut s = (*offset).min(last_start).min(c);
    while c >= s + shown(s) {
        s += 1;
    }
    *offset = s;
    (s, shown(s), total - s - shown(s))
}

fn render_body(area: Rect, buf: &mut Buffer, app: &mut App) {
    let cols = area.width as usize;
    let spans: Vec<(u16, usize)> = if app.columns.len() > 1 {
        let longest = app.columns[1]
            .rows
            .iter()
            .map(|r| text_width(&r.text))
            .max()
            .unwrap_or(0);
        let (left, right) = split(cols, longest);
        vec![(area.x, left), (area.x + (left + GUTTER) as u16, right)]
    } else {
        vec![(area.x, cols)]
    };
    let cursor = app.cursor.as_ref().map(|c| (c.col, c.row));
    for (col, (x, width)) in spans.into_iter().enumerate() {
        let here = cursor.filter(|&(c, _)| c == col).map(|(_, r)| r);
        let (start, shown, more) = {
            let column = &mut app.columns[col];
            window(
                column.rows.len(),
                area.height as usize,
                here,
                &mut column.offset,
            )
        };
        let column = &app.columns[col];
        for (i, row) in column.rows[start..start + shown].iter().enumerate() {
            let y = area.y + i as u16;
            let pending = row
                .task
                .as_ref()
                .is_some_and(|t| app.is_pending(col, &t.key()));
            let style = if here == Some(start + i) {
                let style = Style::new().add_modifier(Modifier::REVERSED);
                buf.set_style(Rect::new(x, y, width as u16, 1).intersection(area), style);
                style
            } else if pending {
                Style::new().add_modifier(Modifier::DIM)
            } else {
                Style::new()
            };
            buf.set_stringn(x, y, &row.text, width, style);
        }
        if more > 0 {
            buf.set_stringn(
                x,
                area.y + shown as u16,
                more_line(&column.rows[start + shown..]),
                width,
                Style::new(),
            );
        }
    }
}

/// The count of the tasks among the `cut` rows: `  +N more`, or
/// `  +N (+M) more` when M of them are done or canceled.
fn more_line(cut: &[Row]) -> String {
    let tasks = cut.iter().filter_map(|r| r.task.as_ref());
    let closed = tasks.clone().filter(|t| t.status.is_closed()).count();
    let open = tasks.count() - closed;
    if closed == 0 {
        format!("  +{open} more")
    } else {
        format!("  +{open} (+{closed}) more")
    }
}

fn bar(app: &App, width: usize) -> Line<'static> {
    match &app.mode {
        Mode::Move(task) => move_menu(task),
        Mode::Prio(task) => {
            let mut spans = vec![Span::raw(format!("priority for {}: ", task.name()))];
            spans.push(Span::styled(
                "a-z",
                Style::new().add_modifier(Modifier::BOLD),
            ));
            spans.push(Span::raw("  esc"));
            Line::from(spans)
        }
        Mode::View { recent } => view_menu(app, *recent, width),
        _ => status_bar(app, width),
    }
}

/// The view menu: the pending done window, then the toggles and their state.
/// A narrow pane loses `esc`, then `⏎`; past that the bar clips its right end.
fn view_menu(app: &App, recent: u32, width: usize) -> Line<'static> {
    let bold = Style::new().add_modifier(Modifier::BOLD);
    let state = |on: bool| if on { "on" } else { "off" };
    let menu = |enter: bool, esc: bool| {
        let mut spans = vec![
            Span::raw(format!("view: {} ", done_between(app, recent))),
            Span::styled("←→", bold),
        ];
        if enter {
            spans.extend([Span::raw(" "), Span::styled("⏎", bold)]);
        }
        spans.extend([
            Span::raw("  "),
            Span::styled("d", bold),
            Span::raw(format!(" dates:{}", state(app.opts.dates))),
            Span::raw("  "),
            Span::styled("s", bold),
            Span::raw(format!(" stale:{}", state(app.opts.stale))),
        ]);
        if esc {
            spans.push(Span::raw("  esc"));
        }
        Line::from(spans)
    };
    [menu(true, true), menu(true, false)]
        .into_iter()
        .find(|line| line.width() <= width)
        .unwrap_or_else(|| menu(false, false))
}

/// The done window as the bar words it: `recent` days back to today.
fn done_between(app: &App, recent: u32) -> String {
    format!(
        "done between {} and {}",
        app.today.minus_days(recent).marker(),
        app.today.dd_mm()
    )
}

/// The move menu: every target, the ones the move would refuse dimmed.
fn move_menu(task: &Task) -> Line<'static> {
    let mut spans = vec![Span::raw(format!("move {} to", task.name()))];
    for (key, to) in MOVES {
        let style = if task.status.can_move_to(to) {
            Style::new()
        } else {
            Style::new().add_modifier(Modifier::DIM)
        };
        spans.push(Span::raw("  "));
        spans.push(Span::styled(
            key.to_string(),
            style.add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(format!(" {}", to.dir()), style));
    }
    spans.push(Span::raw("  esc"));
    Line::from(spans)
}

/// The primary's name and the done window on the left, the second project's
/// name at the right edge when it fits, and between them a running job, the
/// last result, or key hints. Hints yield to the right name; a result
/// outranks it.
fn status_bar(app: &App, width: usize) -> Line<'static> {
    let left = format!(
        "{}, {}",
        app.columns[0].project,
        done_between(app, app.opts.recent)
    );
    let right = app.columns.get(1).map(|c| c.project.clone());
    let dim = Style::new().add_modifier(Modifier::DIM);
    // Queued with nothing reported yet, there is no count to show.
    let syncing = match app.progress {
        Some(p) => format!("syncing {}/{}…", p.done, p.total),
        None => "syncing…".to_string(),
    };
    let (mids, style, outranks): (Vec<&str>, Style, bool) = if app.in_flight > 0 {
        (vec![syncing.as_str()], Style::new(), true)
    } else if let Some(m) = &app.message {
        let style = if m.error {
            Style::new().fg(Color::Red)
        } else {
            Style::new()
        };
        (vec![m.text.as_str()], style, true)
    } else if app.cursor.is_some() {
        (CURSOR_HINTS.to_vec(), dim, false)
    } else {
        (IDLE_HINTS.to_vec(), dim, false)
    };

    let lw = text_width(&left);
    let rw = right.as_deref().map(text_width);
    let room = |with_right: bool| {
        width.saturating_sub(
            lw + if with_right {
                rw.map_or(0, |w| w + 1)
            } else {
                0
            },
        )
    };
    let mut with_right = rw.is_some_and(|w| lw + 1 + w <= width);
    let mut mid = mids
        .iter()
        .find(|m| text_width(m) < room(with_right))
        .map(|m| m.to_string());
    if mid.is_none() && outranks {
        with_right = false;
        mid = Some(clip(mids[0], room(false).saturating_sub(1))).filter(|m| !m.is_empty());
    }

    let mut used = lw;
    let mut spans = vec![Span::raw(left)];
    if let Some(m) = mid {
        used += 1 + text_width(&m);
        spans.push(Span::raw(" "));
        spans.push(Span::styled(m, style));
    }
    if let (true, Some(r), Some(rw)) = (with_right, right, rw) {
        spans.push(Span::raw(" ".repeat(width.saturating_sub(used + rw))));
        spans.push(Span::raw(r));
    }
    Line::from(spans)
}

fn render_form(area: Rect, buf: &mut Buffer, app: &mut App) -> Option<Position> {
    let Mode::Form(f) = &mut app.mode else {
        return None;
    };
    let focus = Style::new().add_modifier(Modifier::BOLD).fg(Color::Cyan);
    let focused = f.focus;
    let border = |field| {
        if focused == field {
            focus
        } else {
            Style::new()
        }
    };
    let top = Rect {
        height: area.height.min(3),
        ..area
    };
    let prio = Rect {
        width: if matches!(f.kind, FormKind::Create { .. }) {
            6.min(area.width)
        } else {
            0
        },
        ..top
    };
    let title = Rect {
        x: top.x + prio.width,
        width: top.width - prio.width,
        ..top
    };

    let mut prio_cursor = None;
    let mut desc_cursor = None;
    let title_block = Block::bordered().border_style(border(FormFocus::Title));
    let title_block = match &mut f.kind {
        FormKind::Rename(task) => title_block
            .title(format!("rename {}", task.name()))
            .title_bottom(Line::from(" ⏎ rename, esc ").right_aligned()),
        FormKind::Create {
            letter,
            description,
        } => {
            Block::bordered()
                .title("prio")
                .border_style(border(FormFocus::Prio))
                .render(prio, buf);
            if prio.height >= 3 && prio.width >= 3 {
                let inner = Position::new(prio.x + 1, prio.y + 1);
                buf.set_stringn(inner.x, inner.y, letter.to_string(), 1, Style::new());
                prio_cursor = Some(inner);
            }
            let desc = Rect {
                y: top.bottom(),
                height: area.height - top.height,
                ..area
            };
            let hints = if app.columns.len() > 1 {
                " ⏎ create, tab project, esc "
            } else {
                " ⏎ create, esc "
            };
            desc_cursor = render_description(
                desc,
                buf,
                description,
                border(FormFocus::Description),
                hints,
            );
            title_block.title(format!("title ({})", app.columns[f.col].project))
        }
    };
    title_block.render(title, buf);
    let title_cursor = if title.height >= 3 && title.width >= 3 {
        let inner = Position::new(title.x + 1, title.y + 1);
        let width = (title.width - 2) as usize;
        let (start, cursor_x) = title_window(f, width);
        let shown: String = f.title[start..].iter().collect();
        buf.set_stringn(inner.x, inner.y, shown, width, Style::new());
        Some(Position::new(inner.x + cursor_x as u16, inner.y))
    } else {
        None
    };
    match focused {
        FormFocus::Prio => prio_cursor,
        FormFocus::Title => title_cursor,
        FormFocus::Description => desc_cursor,
    }
}

fn render_description(
    area: Rect,
    buf: &mut Buffer,
    description: &mut Description,
    border: Style,
    hints: &str,
) -> Option<Position> {
    let block = Block::bordered()
        .title("description")
        .title_bottom(Line::from(hints).right_aligned())
        .border_style(border);
    let inner = block.inner(area);
    block.render(area, buf);
    let width = inner.width as usize;
    let height = inner.height as usize;
    description.width = width.max(1);
    if width == 0 || height == 0 {
        return None;
    }
    let (rows, row, column) = description.layout();
    description.scroll = description
        .scroll
        .min(rows.len().saturating_sub(height))
        .clamp((row + 1).saturating_sub(height), row);
    for (visible, &start) in rows
        .iter()
        .skip(description.scroll)
        .take(height)
        .enumerate()
    {
        let end = rows
            .get(description.scroll + visible + 1)
            .copied()
            .unwrap_or(description.text.len());
        let shown: String = description.text[start..end].iter().collect();
        buf.set_stringn(
            inner.x,
            inner.y + visible as u16,
            shown,
            width,
            Style::new(),
        );
    }
    Some(Position::new(
        inner.x + column as u16,
        inner.y + (row - description.scroll) as u16,
    ))
}

/// The first title character shown, scrolled so the text cursor stays in a box
/// `width` cells wide, and the cursor's cell within it.
fn title_window(f: &Form, width: usize) -> (usize, usize) {
    let width_of = |s: &[char]| text_width(&s.iter().collect::<String>());
    let mut start = 0;
    while start < f.pos && width_of(&f.title[start..f.pos]) >= width.max(1) {
        start += 1;
    }
    (start, width_of(&f.title[start..f.pos]))
}

pub fn text_width(s: &str) -> usize {
    s.chars().filter(|c| !c.is_control()).map(char_width).sum()
}

/// `s` cut to `width` cells, an ellipsis marking the cut.
fn clip(s: &str, width: usize) -> String {
    if text_width(s) <= width {
        return s.to_string();
    }
    let mut out = String::new();
    let mut w = 0;
    for c in s.chars().filter(|c| !c.is_control()) {
        let cw = char_width(c);
        if w + cw + 1 > width {
            break;
        }
        out.push(c);
        w += cw;
    }
    if width > 0 {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Message;
    use crate::tasks::Progress;
    use crate::testutil::{PROJ, app, app_on, bar, check, draw, job, keys, lines, put};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::time::Instant;

    const LEFT: &str = "proj, done between Mo 09-11 and 16-11";

    fn has(t: &Terminal<TestBackend>, x: u16, y: u16, modifier: Modifier) -> bool {
        let buf = t.backend().buffer();
        buf[(x, y)].modifier.contains(modifier)
    }

    /// Whether the last line's cell where `part` starts has `modifier`.
    fn bar_has(t: &Terminal<TestBackend>, part: &str, modifier: Modifier) -> bool {
        let lines = lines(t);
        let line = lines.last().unwrap();
        let x = text_width(&line[..line.find(part).unwrap()]);
        has(t, x as u16, lines.len() as u16 - 1, modifier)
    }

    fn text_cursor(t: &mut Terminal<TestBackend>) -> (u16, u16) {
        let at = t.get_cursor_position().unwrap();
        (at.x, at.y)
    }

    // --- the list area

    #[test]
    fn the_idle_frame_is_the_listing_and_the_bar() {
        let (mut a, _tmp) = app(false);
        let got = lines(&draw(&mut a, 60, 12));
        assert_eq!(got[..9], PROJ.lines().collect::<Vec<_>>());
        assert_eq!(got[9..11], ["", ""]);
        assert!(got[11].starts_with(&format!("{LEFT} (")), "{}", got[11]);
    }

    #[test]
    fn a_second_project_sits_flush_right_and_names_itself_in_the_bar() {
        let (mut a, _tmp) = app(true);
        let got = lines(&draw(&mut a, 80, 12));
        let beside = |left, right| format!("{left:<64}{right}");
        assert_eq!(got[1], beside("  H010 busy", "  N007 left-pad"));
        assert_eq!(got[2], beside("TODO (3)", "  N008 right-pad"));
        assert_eq!(got[2].len(), 80, "the widest line ends in the last cell");
        assert_eq!(got[3], "  N001 alpha", "no padding past the second list");
        assert!(got[11].ends_with(" widget"), "{}", got[11]);
        assert_eq!(text_width(&got[11]), 80);
    }

    #[test]
    fn every_line_is_clipped_and_the_second_column_capped_at_half() {
        let (mut a, tmp) = app(true);
        let file = |id: &str, c: &str, n| format!("{id}-{}.md", c.repeat(n));
        put(tmp.path(), "proj", "todo", &file("N004", "y", 90), "");
        put(tmp.path(), "widget", "todo", &file("N009", "x", 70), "");
        a.relist();
        let got = lines(&draw(&mut a, 80, 12));
        assert_eq!(got[1].find("  N007"), Some(41), "starts at 80 - 39");
        assert_eq!(got[3].len(), 80);
    }

    #[test]
    fn the_second_column_takes_what_it_needs_up_to_half() {
        let cases = [
            ((80, 17), (61, 17)),
            ((80, 100), (39, 39)),
            ((80, 0), (77, 1)),
            ((3, 5), (1, 1)),
        ];
        check(cases, |&(cols, longest)| split(cols, longest));
    }

    #[test]
    fn a_tall_list_ends_in_a_count_of_what_is_cut() {
        let (mut a, _tmp) = app(false);
        let got = lines(&draw(&mut a, 40, 6));
        assert_eq!(got[..4], PROJ.lines().take(4).collect::<Vec<_>>());
        assert_eq!(
            got[4], "  +2 (+1) more",
            "open tasks, then done and canceled"
        );

        let (mut a, _tmp) = app(true);
        let got = lines(&draw(&mut a, 80, 3));
        assert!(
            got[1].ends_with("  +2 more"),
            "no closed one is cut: {got:?}"
        );
    }

    #[test]
    fn the_cursor_row_is_reversed_across_its_column() {
        let (mut a, _tmp) = app_on(true, "H010");
        let t = draw(&mut a, 80, 12);
        let reversed = |x, y| has(&t, x, y, Modifier::REVERSED);
        assert!(reversed(0, 1));
        assert!(reversed(61, 1), "to the column's edge");
        assert!(!reversed(64, 1), "not into the second column");
        assert!(!reversed(0, 3));
        let bar = &lines(&t)[11];
        assert!(bar.contains("(⏎ m p r n v esc)"), "the row keys: {bar}");
    }

    #[test]
    fn only_the_cursors_column_scrolls() {
        let (mut a, _tmp) = app_on(true, "N050");
        let t = draw(&mut a, 80, 6);
        let got = lines(&t);
        assert!(got[4].starts_with("  N050 shipped"), "{got:?}");
        assert!(has(&t, 0, 4, Modifier::REVERSED));
        assert!(got[0].starts_with("  N002 beta"), "no further than it must");

        keys(&mut a, "→");
        let got = lines(&draw(&mut a, 80, 6));
        assert!(got[0].starts_with("ACTIVE (1)"), "back to its top: {got:?}");
        assert!(got[4].starts_with("  +2 (+1) more"));
    }

    #[test]
    fn the_window_scrolls_as_little_as_it_must() {
        let mut offset = 0;
        // Each case scrolls on from the one before.
        let cases = [
            ((9, 5, None), (0, 4, 5)),
            ((3, 5, None), (0, 3, 0)),
            ((9, 5, Some(3)), (0, 4, 5)),
            ((9, 5, Some(4)), (1, 4, 4)),
            ((9, 5, Some(8)), (4, 5, 0)),
            ((9, 5, Some(6)), (4, 5, 0)),
            ((9, 5, Some(2)), (2, 4, 3)),
            ((9, 1, Some(6)), (6, 1, 0)),
            ((9, 0, Some(6)), (0, 0, 0)),
        ];
        check(cases, |&(total, height, cursor)| {
            window(total, height, cursor, &mut offset)
        });
    }

    // --- the bar

    #[test]
    fn the_bar_gives_up_hints_then_the_second_name() {
        let (one, two) = (false, true);
        let cases = [
            ((two, "", 64), format!("{LEFT} (↑↓←→ n v q)        widget")),
            ((two, "", 45), format!("{LEFT}  widget")),
            ((two, "", 30), LEFT[..30].into()),
            (
                (one, "", 100),
                format!("{LEFT} (↑↓←→ select, n new, v view, q)"),
            ),
            (
                (one, "↓", 100),
                format!("{LEFT} (⏎ edit, m move, p prio, r rename, n new, v view, esc)"),
            ),
        ];
        check(cases, |&(second, presses, width)| {
            let (mut a, _tmp) = app(second);
            keys(&mut a, presses);
            bar(&mut a, width)
        });
    }

    #[test]
    fn a_narrow_view_menu_drops_esc_then_enter_then_clips() {
        let menu = "view: done between Mo 09-11 and 16-11 ←→";
        let toggles = "  d dates:off  s stale:off";
        let cases = [
            (73, format!("{menu} ⏎{toggles}  esc")),
            (72, format!("{menu} ⏎{toggles}")),
            (67, format!("{menu}{toggles}")),
            (50, format!("{menu}  d dates:")),
            (30, "view: done between Mo 09-11 an".into()),
        ];
        let (mut a, _tmp) = app(false);
        keys(&mut a, "v");
        check(cases, |&width| bar(&mut a, width));
    }

    #[test]
    fn the_view_menu_takes_the_bar_with_the_pending_date() {
        let (mut a, _tmp) = app(true);
        keys(&mut a, "v");
        let t = draw(&mut a, 80, 4);
        let bold = [
            ("←→", true),
            ("⏎", true),
            ("d dates", true),
            ("s stale", true),
            ("view", false),
            ("dates:", false),
            ("esc", false),
        ];
        check(bold, |part| bar_has(&t, part, Modifier::BOLD));
        keys(&mut a, "←");
        a.opts.dates = true;
        a.opts.stale = true;
        assert_eq!(
            bar(&mut a, 80),
            "view: done between Su 08-11 and 16-11 ←→ ⏎  d dates:on  s stale:on  esc",
            "the pending date, not the applied one"
        );
    }

    #[test]
    fn a_result_outranks_the_second_name() {
        let (mut a, _tmp) = app(true);
        a.message = Some(Message::test(
            "error: a long line from git's stderr, cut to fit",
            true,
        ));
        let t = draw(&mut a, 80, 4);
        let bar = &lines(&t)[3];
        assert!(bar.starts_with(&format!("{LEFT} error: a long")), "{bar}");
        assert!(bar.ends_with('…') && !bar.contains("widget"), "{bar}");
        assert_eq!(t.backend().buffer()[(40, 3)].fg, Color::Red);
    }

    #[test]
    fn the_bar_counts_the_running_batch_until_its_results() {
        let (mut a, _tmp) = app_on(false, "N001");
        // Moved away, N001 leaves the cursor on N002.
        let batch = [job(keys(&mut a, "md")), job(keys(&mut a, "md"))];
        let says = |a: &mut App, want: &str| {
            assert_eq!(bar(a, 80), format!("{LEFT} {want}"));
        };
        says(&mut a, "syncing…");
        for (done, want) in [(0, "syncing 0/5…"), (4, "syncing 4/5…")] {
            a.on_progress(Progress { done, total: 5 });
            says(&mut a, want);
        }
        // A result clears the count; the bar syncs on until the last one.
        for (job, want) in batch.into_iter().zip(["syncing…", "moved N002 to done"]) {
            a.on_job_done(job, Ok(String::new()), Instant::now());
            assert_eq!(a.progress, None);
            says(&mut a, want);
        }
    }

    #[test]
    fn the_move_menu_dims_what_the_move_would_refuse() {
        let (mut a, _tmp) = app_on(false, "N001");
        keys(&mut a, "m");
        let t = draw(&mut a, 80, 12);
        let menu = "move N001 to  t todo  p planned  s stale  d done  c canceled  esc";
        assert_eq!(lines(&t)[11], menu);
        let dimmed = [
            ("t todo", true),
            ("p planned", false),
            ("s stale", true),
            ("d done", false),
            ("c canceled", false),
        ];
        check(dimmed, |target| bar_has(&t, target, Modifier::DIM));
    }

    #[test]
    fn the_priority_prompt_takes_the_bar() {
        let (mut a, _tmp) = app_on(false, "H010");
        keys(&mut a, "p");
        assert_eq!(bar(&mut a, 80), "priority for H010: a-z  esc");
    }

    // --- the forms

    #[test]
    fn the_create_form_uses_eight_rows_at_the_bottom() {
        let (mut a, _tmp) = app(true);
        keys(&mut a, "nfix the sensor");
        let mut t = draw(&mut a, 48, 17);
        let got = lines(&t);
        assert_eq!(got[8], "  N050 shipped", "the list keeps the rows above");
        assert!(got[9].starts_with("┌prio┐┌title (proj)─"), "{}", got[9]);
        assert_eq!(got[10], format!("│N   ││{:<40}│", "fix the sensor"));
        assert_eq!(got[11], format!("└────┘└{}┘", "─".repeat(40)));
        assert_eq!(got[12], format!("┌{:─<46}┐", "description"));
        assert_eq!(got[13..16], vec![format!("│{:46}│", ""); 3]);
        assert!(got[16].ends_with(" ⏎ create, tab project, esc ┘"));
        assert_eq!(text_cursor(&mut t), (21, 10));

        // Each field's border corner, bold only on the focused one.
        let corners = [(0, 9), (6, 9), (0, 12)];
        let focused =
            |t: &Terminal<TestBackend>| corners.map(|(x, y)| has(t, x, y, Modifier::BOLD));
        assert_eq!(focused(&t), [false, true, false]);

        keys(&mut a, "⇱←⇥");
        let mut t = draw(&mut a, 48, 17);
        assert!(lines(&t)[9].starts_with("┌prio┐┌title (widget)─"));
        assert_eq!(text_cursor(&mut t), (1, 10));
        assert_eq!(focused(&t), [true, false, false]);

        keys(&mut a, "↓");
        let mut t = draw(&mut a, 48, 17);
        assert_eq!(text_cursor(&mut t), (1, 13));
        assert_eq!(focused(&t), [false, false, true]);
        assert_eq!(t.backend().buffer()[(0, 12)].fg, Color::Cyan);
    }

    #[test]
    fn the_rename_form_shows_one_box_with_the_task_id() {
        let (mut a, _tmp) = app_on(true, "H010");
        keys(&mut a, "r");
        let mut t = draw(&mut a, 32, 12);
        let got = lines(&t);
        assert!(got[9].starts_with("┌rename H010─"), "{}", got[9]);
        assert_eq!(got[10], format!("│{:<30}│", "busy"));
        assert!(got[11].ends_with(" ⏎ rename, esc ┘"), "{}", got[11]);
        assert_eq!(text_cursor(&mut t), (5, 10));
    }

    #[test]
    fn a_long_title_scrolls_to_keep_the_text_cursor_in_its_box() {
        let (mut a, _tmp) = app(false);
        keys(&mut a, "nabcdefghijklmnopqrstuvwxyz");
        let mut t = draw(&mut a, 20, 6);
        assert_eq!(lines(&t)[1], "│N   ││pqrstuvwxyz │");
        assert_eq!(text_cursor(&mut t), (18, 1));
    }

    /// What a description's box shows: its three rows, then the text cursor's
    /// cell in them.
    type Shown = ([&'static str; 3], (u16, u16));

    /// Press each step's keys in a new description, its box `width` cells wide
    /// inside, comparing what it shows after each.
    #[track_caller]
    fn describing<const N: usize>(width: u16, steps: [(&str, Shown); N]) {
        let (mut a, _tmp) = app(false);
        keys(&mut a, "n↓");
        let boxed = steps.map(|(presses, (rows, cursor))| {
            let row = |r| format!("│{r}{}│", " ".repeat(usize::from(width) - text_width(r)));
            (presses, (rows.map(row).to_vec(), cursor))
        });
        check(boxed, |presses| {
            keys(&mut a, presses);
            let mut t = draw(&mut a, width + 2, 8);
            let (x, y) = text_cursor(&mut t);
            (lines(&t)[4..7].to_vec(), (x - 1, y - 4))
        });
    }

    #[test]
    fn the_description_scrolls_one_row_when_the_cursor_leaves_the_window() {
        let end = ["333333", "444444", "zz"];
        describing(
            6,
            [
                ("aaaaa界bcde333333444444zz", (end, (2, 2))),
                ("↑↑", (end, (2, 0))),
                ("↑", (["界bcde", "333333", "444444"], (2, 0))),
                ("↑", (["aaaaa", "界bcde", "333333"], (2, 0))),
                // Past a short row, on its last character.
                ("↓→→→↑", (["aaaaa", "界bcde", "333333"], (4, 0))),
            ],
        );
    }

    #[test]
    fn the_description_breaks_rows_between_words() {
        let rows = ["hello", "world foo", ""];
        describing(
            10,
            [
                ("hello world foo", (rows, (9, 1))),
                // On the trailing space, just after the word.
                ("↑", (rows, (5, 0))),
            ],
        );
    }

    #[test]
    fn home_end_span_the_text_and_scroll_shrinks_with_it() {
        let end = ["333333", "444444", "zz"];
        describing(
            6,
            [
                ("aaaaa界bcde333333444444zz", (end, (2, 2))),
                ("↑⇱", (["aaaaa", "界bcde", "333333"], (0, 0))),
                ("⇲", (end, (2, 2))),
                ("⌫⌫⌫⌫⌫⌫⌫⌫⌫", (["aaaaa", "界bcde", "33333"], (5, 2))),
            ],
        );
    }

    #[test]
    fn vertical_motion_uses_cells_and_never_lands_after_a_full_row() {
        let rows = ["123456", "界abcd", "Q"];
        describing(
            6,
            [
                ("123456界abcd", (["123456", "界abcd", ""], (0, 2))),
                ("Q↓", (rows, (1, 2))),
                ("↑", (rows, (0, 1))),
                ("↑→→→→→↓", (rows, (5, 1))),
                ("↓", (rows, (1, 2))),
            ],
        );
    }

    #[test]
    fn an_overwide_character_takes_one_row_and_is_clipped() {
        let rows = ["", "a", ""];
        describing(1, [("界a", (rows, (0, 2))), ("↑↑", (rows, (0, 0)))]);
    }

    #[test]
    fn a_short_create_form_keeps_its_hints_and_shows_only_the_text_rows_that_fit() {
        let (mut a, _tmp) = app(false);
        keys(&mut a, "n↓");
        draw(&mut a, 22, 6);
        keys(&mut a, "12345678901234567890abc");
        let mut t = draw(&mut a, 22, 6);
        assert_eq!(lines(&t)[4], format!("│{:<20}│", "abc"));
        assert_eq!(text_cursor(&mut t), (4, 4));
        let mut buf = Buffer::empty(Rect::new(0, 0, 22, 5));
        assert_eq!(render(buf.area, &mut buf, &mut a), None);
        let got = lines(&draw(&mut a, 22, 5));
        assert!(got[3].starts_with("┌description"));
        assert!(got[4].ends_with(" ⏎ create, esc ┘"));
    }
}
