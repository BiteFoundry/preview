//! Frame drawing: tab bar, directory browser, content views and status line.

use bitefoundry_runtime::safe_text::sanitize_terminal_inline;
use bitefoundry_theme::{SemanticStyles, ThemeTokens, draw_theme_picker_layout_with_confirm_label};
use bitefoundry_tui_chrome::text::truncate_width;
use bitefoundry_tui_mouse::{ScrollbarGeom, ScrollbarStyle, divider_hit_rect, render_scrollbar};
use bitefoundry_tui_preview::{
    ActivePixelGraphic, HtmlRenderContext, ImageRenderContext, ImageRenderOptions,
    PixelLayerPlacement, TerminalGraphicsCaps, draw_image_preview_modal_with_options,
    render_html_preview_modal,
};
use preview_core::OutlineItem;
use preview_core::code_data::Segment;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph, Wrap};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::app::{App, Body, TextView, is_html};

pub fn draw(
    frame: &mut Frame,
    app: &mut App,
    active: &[ActivePixelGraphic],
    pixels: &mut Vec<PixelLayerPlacement>,
) {
    let area = frame.area();
    app.hits = Default::default();
    let caps = app.caps;
    if area.height <= 2 || area.width == 0 {
        #[cfg(feature = "cdp")]
        if let Some(web) = app.active_web() {
            web.prepare(Rect::ZERO, &caps);
        }
        return;
    }
    let t = app.tokens.clone();
    frame
        .buffer_mut()
        .set_style(area, Style::new().fg(t.fg_primary).bg(t.bg_canvas));
    let [tab_bar, body, status] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Fill(1),
        Constraint::Length(1),
    ])
    .areas(area);
    let (tree, content) = if app.show_tree {
        let [tree, content] = Layout::horizontal([
            Constraint::Length(app.tree_width.min(body.width / 2)),
            Constraint::Fill(1),
        ])
        .areas(body);
        (tree, content)
    } else {
        (Rect::ZERO, body)
    };
    (app.hits.tree, app.hits.content) = (tree, content);
    app.hits.divider = if app.show_tree {
        divider_hit_rect(tree.right().saturating_sub(1), tree.y, tree.height, 0)
    } else {
        Rect::ZERO
    };
    (app.hits.text, app.hits.text_scrollbar) = (Rect::ZERO, None);
    draw_tabs(frame, tab_bar, app, &t);
    if app.show_tree {
        draw_tree(frame, tree, app, &t);
    }

    let semantic = SemanticStyles::new(t.clone());
    let active = if app.modal() { &[][..] } else { active };
    app.prepare_visual(content);
    #[cfg(feature = "cdp")]
    if let Some(web) = app.active_web() {
        web.prepare(content, &caps);
    }
    match app.tabs.get_mut(app.active).map(|tab| &mut tab.body) {
        None => message(
            frame,
            content,
            "No file open.\n\nCtrl+O or b: browse files   q: quit",
            &t,
        ),
        #[cfg(feature = "office")]
        Some(Body::Office {
            view: Some(view), ..
        }) => app.redraw = view.draw(frame, content, &t),
        Some(Body::Message(text) | Body::Office { text, .. }) => message(frame, content, text, &t),
        Some(Body::Html(state)) => {
            let ctx = HtmlRenderContext::new(&semantic)
                .with_graphics_caps(caps)
                .with_active_pixels(active);
            app.hits.html =
                render_html_preview_modal(frame.buffer_mut(), content, state, &ctx, pixels);
            let scroll = usize::from(state.scroll_y());
            app.selection
                .record_and_highlight(frame.buffer_mut(), scroll, Style::default());
        }
        Some(Body::Visual(v)) if v.text.is_some() => {
            if let Some((view, _)) = &mut v.text {
                (app.hits.text, app.hits.text_scrollbar) = draw_text(frame, content, view, &t);
                let buf = frame.buffer_mut();
                app.selection
                    .record_and_highlight(buf, view.top, Style::default());
            }
        }
        Some(Body::Visual(v)) => {
            let caps = TerminalGraphicsCaps {
                protocol: v.state.protocol,
                ..caps
            };
            let (key, rendered) = match &v.rendered {
                Some((key, rendered)) => (key.as_str(), Some(rendered)),
                None => ("", None),
            };
            let ctx = ImageRenderContext::new(&semantic, key, rendered)
                .with_graphics_caps(caps)
                .with_active_pixels(active);
            draw_image_preview_modal_with_options(
                frame,
                content,
                &mut v.state,
                &ctx,
                pixels,
                ImageRenderOptions {
                    show_close_hint: false,
                    protocol_button_enabled: !app.text_mode,
                },
            );
        }
        Some(Body::Text(view)) => {
            (app.hits.text, app.hits.text_scrollbar) = draw_text(frame, content, view, &t);
            let buf = frame.buffer_mut();
            app.selection
                .record_and_highlight(buf, view.top, Style::default());
        }
        // Pixels only: the draw loop streams the page's frames over `content`.
        #[cfg(feature = "cdp")]
        Some(Body::Web(..)) => {}
    }
    if let Some(Body::Visual(v)) = app.tabs.get(app.active).map(|t| &t.body)
        && let Some(selected) = v.toc
    {
        pixels.clear();
        app.hits.outline = Some(draw_outline(frame, content, &v.outline, selected, &t));
    }
    draw_status(frame, status, app, &t);
    if let Some(spec) = &app.confirm {
        pixels.clear();
        app.hits.confirm = bitefoundry_tui_chrome::confirm::render_confirm_modal_with_layout(
            frame.buffer_mut(),
            area,
            spec,
            &semantic,
        );
    } else if let Some(picker) = &mut app.picker {
        pixels.clear();
        app.hits.picker = Some(draw_theme_picker_layout_with_confirm_label(
            frame, area, picker, &t, None, "Apply",
        ));
    }
}

fn draw_tabs(frame: &mut Frame, area: Rect, app: &mut App, t: &ThemeTokens) {
    let labels = app
        .tabs
        .iter()
        .enumerate()
        .map(|(i, tab)| {
            let title = truncate_width(&sanitize_terminal_inline(&tab.title), 24);
            format!(" {}:{title} ", i + 1)
        })
        .collect::<Vec<_>>();
    let room = usize::from(area.width);
    let mut start = 0;
    let mut used = labels
        .iter()
        .take(app.active + 1)
        .map(|l| l.width())
        .sum::<usize>();
    while start < app.active
        && used + usize::from(start > 0) + usize::from(app.active + 1 < labels.len()) > room
    {
        used -= labels[start].width();
        start += 1;
    }
    let mut spans = Vec::new();
    let mut x = area.x;
    if start > 0 && room > 1 {
        spans.push(Span::raw("‹"));
        x += 1;
    }
    for (i, label) in labels.iter().enumerate().skip(start) {
        let left = usize::from(area.right() - x);
        let more = i + 1 < labels.len() && left > 1;
        let available = left - usize::from(more);
        if i > app.active && label.width() > available {
            spans.push(Span::raw("›"));
            break;
        }
        let label = truncate_width(label, available);
        let width = label.width() as u16;
        let style = if i == app.active {
            Style::new()
                .fg(t.selection_fg)
                .bg(t.selection_bg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::new().fg(t.fg_muted).bg(t.bg_header)
        };
        app.hits.tabs.push((i, Rect::new(x, area.y, width, 1)));
        x += width;
        spans.push(Span::styled(label, style));
        if x == area.right() {
            break;
        }
    }
    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(Style::new().bg(t.bg_header)),
        area,
    );
}

fn draw_tree(frame: &mut Frame, area: Rect, app: &mut App, t: &ThemeTokens) {
    let tree = &mut app.tree;
    let rows = usize::from(area.height.saturating_sub(1));
    if tree.selected < tree.top {
        tree.top = tree.selected;
    } else if rows > 0 && tree.selected >= tree.top + rows {
        tree.top = tree.selected + 1 - rows;
    }
    let width = usize::from(area.width.saturating_sub(1));
    let dir = sanitize_terminal_inline(&tree.dir.display().to_string()).into_owned();
    let mut lines = vec![Line::styled(
        truncate_left(&dir, width),
        Style::new().fg(t.accent).add_modifier(Modifier::BOLD),
    )];
    for (i, entry) in tree.entries.iter().enumerate().skip(tree.top).take(rows) {
        let name = if entry.is_dir {
            format!("{}/", entry.name)
        } else {
            entry.name.clone()
        };
        let style = match (i == tree.selected, app.tree_focus) {
            (true, true) => Style::new().fg(t.selection_fg).bg(t.selection_bg),
            (true, false) => Style::new().bg(t.bg_selected),
            _ if entry.is_dir => Style::new().fg(t.accent),
            _ => Style::new().fg(t.fg_primary),
        };
        lines.push(Line::styled(truncate_width(&name, width), style));
    }
    frame.render_widget(
        Paragraph::new(lines).style(Style::new().bg(t.bg_sidebar)),
        area,
    );
}

/// Draws a text view with line numbers and a scrollbar; returns the text pane (without the
/// numbers) and the scrollbar.
fn draw_text(
    frame: &mut Frame,
    area: Rect,
    view: &mut TextView,
    t: &ThemeTokens,
) -> (Rect, Option<ScrollbarGeom>) {
    let height = usize::from(area.height);
    let gutter = view.lines.len().max(1).to_string().len() + 1;
    let width = usize::from(area.width).saturating_sub(gutter + 1).max(1);
    view.reflow(width);
    let (first, offset) = view.position();
    let end = (first + height).min(view.lines.len());
    let segments = view
        .highlighter
        .as_mut()
        .map(|h| h.highlight_until(&view.lines, end));
    let current_hit = view.search.hits.get(view.search.current).copied();
    let mut rows: Vec<Line> = Vec::with_capacity(height);
    for i in first..end {
        let styled: Vec<(&str, Style)> = match segments {
            Some(segments) if i < segments.len() => segments[i]
                .iter()
                .map(|s| (s.text.as_str(), segment_style(s)))
                .collect(),
            _ => vec![(view.lines[i].as_str(), Style::new().fg(t.fg_primary))],
        };
        let number_style = if Some(i) == current_hit {
            Style::new().fg(t.selection_fg).bg(t.selection_bg)
        } else if view.search.hits.binary_search(&i).is_ok() {
            Style::new().fg(t.warning).add_modifier(Modifier::BOLD)
        } else {
            Style::new().fg(t.fg_subtle)
        };
        let start = if i == first { offset } else { 0 };
        let visible = start..start + (height - rows.len());
        for (k, chunk) in cut(&styled, view.left, width, view.wrap, visible)
            .into_iter()
            .enumerate()
        {
            let number = if k + start == 0 {
                format!("{:>w$} ", i + 1, w = gutter - 1)
            } else {
                " ".repeat(gutter)
            };
            let mut spans = vec![Span::styled(number, number_style)];
            spans.extend(chunk);
            rows.push(Line::from(spans));
            if rows.len() == height {
                break;
            }
        }
        if rows.len() == height {
            break;
        }
    }
    frame.render_widget(Paragraph::new(rows).style(Style::new().bg(t.bg_code)), area);
    let track = Rect::new(area.right().saturating_sub(1), area.y, 1, area.height);
    let geom = ScrollbarGeom::new(track, view.total(), height, view.top);
    let style = Style::new().fg(t.fg_subtle);
    render_scrollbar(
        frame.buffer_mut(),
        geom,
        style,
        style,
        ScrollbarStyle::BareHairline,
    );
    let pane = Rect::new(area.x + gutter as u16, area.y, width as u16, area.height);
    (pane, geom.is_scrollable().then_some(geom))
}

/// The PDF bookmark popover: indented titles with their page numbers.
fn draw_outline(
    frame: &mut Frame,
    area: Rect,
    items: &[OutlineItem],
    selected: usize,
    t: &ThemeTokens,
) -> (Rect, usize) {
    let width = area.width.saturating_sub(4).min(64);
    let height = items
        .len()
        .saturating_add(2)
        .min(usize::from(area.height.saturating_sub(2))) as u16;
    let rect = Rect::new(area.x + (area.width - width) / 2, area.y + 1, width, height);
    let rows = usize::from(height.saturating_sub(2));
    let inner = usize::from(width.saturating_sub(2));
    let top = selected.saturating_sub(rows.saturating_sub(1));
    let lines: Vec<Line> = (items.iter().enumerate().skip(top).take(rows))
        .map(|(i, item)| {
            let page = item.page.map_or(String::new(), |p| format!(" {p}"));
            let indent = "  ".repeat(usize::from(item.level.saturating_sub(1)));
            let room = inner.saturating_sub(page.width());
            let title = truncate_width(&format!("{indent}{}", item.title), room);
            let pad = " ".repeat(room.saturating_sub(title.width()));
            let style = if i == selected {
                Style::new().fg(t.selection_fg).bg(t.selection_bg)
            } else {
                Style::new().fg(t.fg_primary)
            };
            Line::styled(format!("{title}{pad}{page}"), style)
        })
        .collect();
    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(lines)
            .block(Block::bordered().title(" Outline "))
            .style(Style::new().fg(t.fg_muted).bg(t.bg_elevated)),
        rect,
    );
    (rect.inner(ratatui::layout::Margin::new(1, 1)), top)
}

fn segment_style(segment: &Segment) -> Style {
    let [r, g, b] = segment.fg;
    let mut style = Style::new().fg(Color::Rgb(r, g, b));
    if segment.bold {
        style = style.add_modifier(Modifier::BOLD);
    }
    if segment.italic {
        style = style.add_modifier(Modifier::ITALIC);
    }
    style
}

fn advance(used: &mut usize, w: usize, width: usize) -> bool {
    let next = *used > 0 && *used + w > width;
    *used = if next { w } else { *used + w };
    next
}

pub fn row_count(s: &str, width: usize) -> usize {
    let mut used = 0;
    1 + s
        .chars()
        .filter(|ch| advance(&mut used, ch.width().unwrap_or(0), width))
        .count()
}

/// Cuts styled text into display rows of `width` columns after skipping `skip` columns; without
/// `wrap` only the first row is kept.
fn cut(
    text: &[(&str, Style)],
    skip: usize,
    width: usize,
    wrap: bool,
    visible: std::ops::Range<usize>,
) -> Vec<Vec<Span<'static>>> {
    let mut rows = vec![Vec::new()];
    let mut row = 0;
    let (mut col, mut used) = (0, 0);
    for &(part, style) in text {
        let mut run = String::new();
        for ch in part.chars() {
            let w = ch.width().unwrap_or(0);
            col += w;
            if col <= skip {
                continue;
            }
            if advance(&mut used, w, width) {
                if !run.is_empty() {
                    rows.last_mut()
                        .unwrap()
                        .push(Span::styled(std::mem::take(&mut run), style));
                }
                row += 1;
                if !wrap || row >= visible.end {
                    return rows;
                }
                if row > visible.start {
                    rows.push(Vec::new());
                }
            }
            if row < visible.start {
                continue;
            }
            run.push(ch);
        }
        if !run.is_empty() {
            rows.last_mut()
                .expect("non-empty")
                .push(Span::styled(run, style));
        }
    }
    rows
}

fn draw_status(frame: &mut Frame, area: Rect, app: &App, t: &ThemeTokens) {
    let tab = app.tabs.get(app.active);
    let body = tab.map(|tab| &tab.body);
    let text = match body {
        Some(Body::Text(view)) => Some(&**view),
        Some(Body::Visual(v)) => v.text.as_ref().map(|(view, _)| &**view),
        _ => None,
    };
    let open = |app: &Option<&str>| app.map(|app| format!("e open in {app}  "));
    let file = tab.is_some_and(|t| t.path.is_some());
    let local = if file { "o open  " } else { "" };
    let left = match body {
        Some(Body::Html(_)) if app.html_search.is_some() => {
            format!("/{}▏", app.html_search.as_deref().unwrap_or_default())
        }
        Some(Body::Html(state)) if state.pending_script_url().is_some() => format!(
            "O open  Esc dismiss  {}",
            sanitize_terminal_inline(state.pending_script_url().unwrap_or_default())
        ),
        Some(Body::Html(state)) if !state.search_query().is_empty() => format!(
            "/{}  {}/{} matches  n/N next/prev  Esc clear",
            state.search_query(),
            state.active_search_match().map_or(0, |i| i + 1),
            state.search_match_count()
        ),
        _ if text.is_some_and(|view| view.search.typing) => {
            format!("/{}▏", text.map_or("", |view| view.search.query.as_str()))
        }
        #[cfg(feature = "office")]
        Some(Body::Office {
            view: Some(view), ..
        }) if view.typing().is_some() => {
            format!("/{}▏", view.typing().unwrap_or_default())
        }
        Some(Body::Visual(v)) if v.jump.is_some() => format!(
            "go to page: {}▏ (1-{})  Enter go  Esc cancel",
            v.jump.as_deref().unwrap_or(""),
            v.state.count
        ),
        Some(Body::Visual(v)) if v.toc.is_some() => "↑↓ select  Enter go to page  Esc close".into(),
        _ if !app.status.is_empty() => app.status.clone(),
        _ if app.tree_focus && app.show_tree => {
            "↑↓ select  Enter open  ⌫ up  . hidden  Tab content  b hide".into()
        }
        Some(Body::Text(view)) if !view.search.query.is_empty() => {
            format!(
                "/{}: {} matches  n/N next/prev  w wrap  Ctrl+T theme  q quit",
                view.search.query,
                view.search.hits.len()
            )
        }
        Some(Body::Text(view)) => format!(
            "/ search  w wrap  {}b files  Ctrl+T theme  q quit",
            if view.is_json() {
                "p pretty JSON  "
            } else {
                ""
            }
        ),
        Some(Body::Visual(v)) if v.text.is_some() => format!(
            "{}g go to page  O outline  / search  w wrap  q quit",
            if app.text_mode { "" } else { "F6 pixels  " }
        ),
        Some(Body::Visual(v)) => format!(
            "{}{}+/- zoom  {}{}r reload  b files  q quit",
            if v.state.count > 1 { "[ ] page  " } else { "" },
            if v.is_pdf() {
                "g go to  O outline  F6 text  "
            } else {
                ""
            },
            if app.text_mode { "" } else { "p protocol  " },
            local
        ),
        #[cfg(feature = "office")]
        Some(Body::Office {
            app,
            view: Some(view),
            ..
        }) => format!(
            "{}{}  r reload  b files  q quit",
            open(app).unwrap_or_default(),
            view.hints()
        ),
        Some(Body::Office { app, .. }) => {
            format!("{}r reload  b files  q quit", open(app).unwrap_or_default())
        }
        #[cfg(feature = "cdp")]
        Some(Body::Web(..)) => format!(
            "F6 rich view  {}Ctrl+R reload  Ctrl+B files  Ctrl+Q quit  [{} · CDP]",
            if file { "Alt+O browser  " } else { "" },
            app.caps.protocol.label()
        ),
        Some(Body::Html(state)) => format!(
            "/ search  {}m rich/raw  Tab links  Enter follow  {local}r reload  q quit",
            if app.web_available() && is_html(state) {
                "F6 web  "
            } else {
                ""
            }
        ),
        _ => "b files  Ctrl+T theme  q quit".into(),
    };
    let right = tab.map_or(String::new(), |_| {
        format!(" {}/{} ", app.active + 1, app.tabs.len())
    });
    let width = usize::from(area.width).saturating_sub(right.width());
    let truncated = truncate_width(&sanitize_terminal_inline(&left), width);
    let pad = " ".repeat(width.saturating_sub(truncated.width()));
    let line = Line::from(vec![
        Span::styled(format!("{truncated}{pad}"), Style::new().fg(t.fg_muted)),
        Span::styled(right, Style::new().fg(t.accent)),
    ]);
    frame.render_widget(
        Paragraph::new(line).style(Style::new().bg(t.bg_header)),
        area,
    );
}

pub(super) fn message(frame: &mut Frame, area: Rect, text: &str, t: &ThemeTokens) {
    let inner = Rect::new(
        area.x + 2,
        area.y + 1,
        area.width.saturating_sub(4),
        area.height.saturating_sub(1),
    );
    frame.render_widget(
        Paragraph::new(text.to_owned())
            .wrap(Wrap { trim: false })
            .style(Style::new().fg(t.fg_muted)),
        inner,
    );
}

fn truncate_left(s: &str, width: usize) -> String {
    if s.width() <= width {
        return s.to_owned();
    }
    let mut tail: Vec<char> = Vec::new();
    let mut used = 1;
    for ch in s.chars().rev() {
        used += ch.width().unwrap_or(0);
        if used > width {
            break;
        }
        tail.push(ch);
    }
    std::iter::once('…').chain(tail.into_iter().rev()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(text: &str, skip: usize, width: usize, wrap: bool) -> Vec<String> {
        cut(&[(text, Style::new())], skip, width, wrap, 0..usize::MAX)
            .into_iter()
            .map(|row| row.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[test]
    fn cut_respects_wide_characters() {
        assert_eq!(rows("가나다라", 0, 4, true), ["가나", "다라"]);
        assert_eq!(rows("가나다라", 2, 4, false), ["나다"]);
        assert_eq!(rows("abcdef", 0, 4, false), ["abcd"]);
        let styled = cut(
            &[("abc한", Style::new()), ("x", Style::new())],
            0,
            4,
            false,
            0..1,
        );
        assert_eq!(styled[0], vec![Span::raw("abc")]);
        assert_eq!(truncate_width("가나다라", 5), "가나…");
        assert_eq!(truncate_left("C:/very/long/path", 8), "…ng/path");
    }
}
