//! 渲染:无边框双栏(ncdu 风格,省空间),列对齐靠手写显示宽度截断。
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::Line;
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use super::{App, Pane, Sort};
use crate::model;

pub fn draw(f: &mut Frame, app: &mut App) {
    let size = f.area();
    let [top_a, body_a, status_a] =
        Layout::vertical([Constraint::Length(1), Constraint::Min(3), Constraint::Length(1)]).areas(size);
    let [tree_a, list_a] = Layout::horizontal([Constraint::Percentage(34), Constraint::Min(0)]).areas(body_a);
    app.layout_tree = tree_a;
    app.layout_list = list_a;

    draw_top(f, app, top_a);
    draw_tree(f, app, tree_a);
    draw_list(f, app, list_a);
    draw_status(f, app, status_a);
}

fn draw_top(f: &mut Frame, app: &App, a: Rect) {
    let mut line = format!("picdu · {} 个扫描根", app.root_paths.len());
    let sortc = match app.sort {
        Sort::Size => "size",
        Sort::Mtime => "mtime",
        Sort::Name => "name",
        Sort::Kind => "kind",
    };
    line.push_str(&format!(
        "  ┃ {} 文件 {} · 排序 {sortc}{} · 筛选 {}",
        app.list.total,
        model::fmt_bytes(app.list.total_bytes.max(0) as u64),
        if app.desc { " ↓" } else { " ↑" },
        match app.kind_filter {
            None => "全部",
            Some("media") => "媒体",
            Some("image") => "图片",
            Some("video") => "视频",
            Some("audio") => "音频",
            Some("archive") => "压缩包",
            Some("doc") => "文档",
            _ => "其他",
        }
    ));
    if app.mode_search {
        line.push_str(&format!(" · 搜索\"{}\"", app.search_query));
    }
    f.render_widget(Paragraph::new(Line::styled(clip(&line, a.width as usize), Style::default().fg(Color::Cyan))), a);
}

fn draw_tree(f: &mut Frame, app: &mut App, a: Rect) {
    let h = a.height as usize;
    if h == 0 || app.visible.is_empty() {
        return;
    }
    if app.tree_cursor < app.tree_top {
        app.tree_top = app.tree_cursor;
    } else if app.tree_cursor >= app.tree_top + h {
        app.tree_top = app.tree_cursor + 1 - h;
    }
    let start = app.tree_top.min(app.visible.len());
    let mut lines: Vec<Line> = Vec::new();
    for i in start..app.visible.len().min(start + h) {
        let id = app.visible[i];
        let Some(n) = app.nodes.get(&id) else { continue };
        let sel = i == app.tree_cursor && matches!(app.pane, Pane::Tree);
        let marker = if n.expanded {
            "v "
        } else if n.agg_files == 0 {
            "  "
        } else {
            "> "
        };
        let right = format!(" {:>10}{:>9}", model::fmt_bytes(n.agg_bytes.max(0) as u64), n.agg_files);
        let left_w = (a.width as usize).saturating_sub(width(&right)).max(8);
        let label = format!("{}{}{}", " ".repeat(n.depth * 2 + 1), marker, n.label);
        let s = format!("{}{}", clip(&label, left_w), right);
        lines.push(Line::styled(s, if sel { sel_style() } else { Style::default() }));
    }
    f.render_widget(Paragraph::new(lines), a);
}

fn draw_list(f: &mut Frame, app: &mut App, a: Rect) {
    let h = a.height as usize;
    if h == 0 {
        return;
    }
    let cur = app.list.cursor;
    if cur < app.list.top {
        app.list.top = cur;
    } else if cur >= app.list.top + h {
        app.list.top = cur + 1 - h;
    }
    let start = app.list.top.min(app.list.total);
    let mut lines: Vec<Line> = Vec::new();
    for abs in start..app.list.total.min(start + h) {
        let sel = abs == cur && matches!(app.pane, Pane::List);
        let style = if sel { sel_style() } else { Style::default() };
        let Some(local) = abs.checked_sub(app.list.base) else {
            lines.push(Line::styled(" ".repeat(a.width as usize), style));
            continue;
        };
        let Some(e) = app.list.entries.get(local) else {
            break;
        };
        let mut badges = String::new();
        if e.symt {
            badges.push('@');
        }
        if e.nlink > 1 {
            badges.push('h');
        }
        let badges = if badges.is_empty() { "  ".to_string() } else { format!("{badges:<2}") };
        let right = format!(" {badges} {:>10} {:>16}", model::fmt_bytes(e.size.max(0) as u64), model::fmt_ts(e.mtime));
        let dir_w = if app.mode_search { (a.width as usize).min(20) } else { 0 };
        let right_w = width(&right);
        let name_w = (a.width as usize).saturating_sub(right_w + dir_w).max(8);
        let mut s = pad(&e.name, name_w);
        if app.mode_search {
            let dir = e.dir.clone().unwrap_or_default();
            s.push_str(&pad(&dir, dir_w));
        }
        s.push_str(&right);
        lines.push(Line::styled(s, style));
    }
    f.render_widget(Paragraph::new(lines), a);
}

fn draw_status(f: &mut Frame, app: &mut App, a: Rect) {
    // 底部状态行:输入框 > 扫描进度(黄色,含错误数)> 灰色提示。
    if let Some(buf) = &app.input {
        f.render_widget(Paragraph::new(format!("/{buf}")), a);
        let x = a.x + 1 + buf.chars().count() as u16;
        f.set_cursor_position((x.min(a.x + a.width.saturating_sub(1)), a.y));
        return;
    }
    if let Some(st) = &app.scan_st {
        let (files, dirs, bytes, errors) = st.counters.snapshot();
        let line = format!(
            "{}扫描 {:.0}s · {} 文件 {} 目录 {} · {} 错误",
            if st.incremental { "增量" } else { "全量" },
            st.started.elapsed().as_secs_f32(),
            files,
            dirs,
            model::fmt_bytes(bytes),
            errors
        );
        f.render_widget(Paragraph::new(Line::styled(clip(&line, a.width as usize), Style::default().fg(Color::Yellow))), a);
        return;
    }
    f.render_widget(Paragraph::new(Line::styled(clip(&app.status, a.width as usize), Style::default().fg(Color::DarkGray))), a);
}

fn sel_style() -> Style {
    Style::default().bg(Color::DarkGray)
}

// ---------- 显示宽度截断(中文安全) ----------

fn cw(c: char) -> usize {
    let u = c as u32;
    if (0x1100..=0x115F).contains(&u)
        || (0x2E80..=0xA4CF).contains(&u)
        || (0xAC00..=0xD7A3).contains(&u)
        || (0xF900..=0xFAFF).contains(&u)
        || (0xFE30..=0xFE6F).contains(&u)
        || (0xFF00..=0xFF60).contains(&u)
        || (0xFFE0..=0xFFE6).contains(&u)
        || (0x20000..=0x3FFFD).contains(&u)
    {
        2
    } else {
        1
    }
}

fn width(s: &str) -> usize {
    s.chars().map(cw).sum()
}

fn clip(s: &str, w: usize) -> String {
    if width(s) <= w {
        return s.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in s.chars() {
        let n = cw(c);
        if used + n > w.saturating_sub(1) {
            break;
        }
        out.push(c);
        used += n;
    }
    out.push('…');
    out
}

fn pad(s: &str, w: usize) -> String {
    let c = clip(s, w);
    let d = w.saturating_sub(width(&c));
    c + &" ".repeat(d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cjk_clip_pads_to_exact_width() {
        let s = pad("照片IMG_1234", 12);
        assert_eq!(width(&s), 12);
        let s2 = clip("照片IMG_1234567890.jpg", 10);
        assert!(width(&s2) <= 10);
        assert!(s2.ends_with('…'));
        assert_eq!(width(&pad("abc", 5)), 5);
    }
}
