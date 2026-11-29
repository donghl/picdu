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
    // 底行:左侧状态/扫描进度,右侧常驻关键键位提示(按宽度从后向前截断)。
    let hints = key_hints(app);
    let full = hints
        .iter()
        .map(|(k, v)| width(k) + 1 + width(v))
        .sum::<usize>()
        + 3 * hints.len().saturating_sub(1);
    let keep = (size.width as usize).saturating_sub(16).min(full);
    // 从前往后累计,放不下的尾部丢弃。
    let mut used = 0usize;
    let mut n = 0usize;
    for (k, v) in &hints {
        let w = width(k) + 1 + width(v) + if n == 0 { 0 } else { 3 };
        if used + w > keep {
            break;
        }
        used += w;
        n += 1;
    }
    let hint_txt: String = hints[..n]
        .iter()
        .map(|(k, v)| format!("{k} {v}"))
        .collect::<Vec<_>>()
        .join(" · ");
    let [status_l, status_r] =
        Layout::horizontal([Constraint::Min(0), Constraint::Length(used as u16)]).areas(status_a);
    draw_status(f, app, status_l);
    f.render_widget(
        Paragraph::new(Line::styled(hint_txt, Style::default().fg(Color::DarkGray))),
        status_r,
    );
    if app.show_help {
        draw_help(f, size);
    }
}

/// 底栏常驻键位提示;列表顺序 = 宽度不够时的保留优先级。
fn key_hints(app: &App) -> Vec<(&'static str, &'static str)> {
    if app.input.is_some() {
        return vec![("Enter", "开始搜索"), ("Esc", "取消")];
    }
    if app.mode_search {
        return vec![
            ("↑↓", "移动"),
            ("Enter", "跳转目录"),
            ("Esc", "退出搜索"),
            ("q", "退出"),
            ("?", "全部键位"),
        ];
    }
    if matches!(app.pane, Pane::Tree) {
        return vec![
            ("↑↓", "移动"),
            ("l/Enter", "展开进入"),
            ("h", "折叠/回父"),
            ("Tab", "切到列表"),
            ("/", "搜索"),
            ("s", "排序"),
            ("f", "筛选"),
            ("r", "增量扫描(当前根)"),
            ("q", "退出"),
            ("?", "全部键位"),
        ];
    }
    vec![
        ("↑↓", "移动"),
        ("Enter", "返回上级"),
        ("Tab", "切到目录树"),
        ("g/G", "首/末行"),
        ("/", "搜索"),
        ("s", "排序"),
        ("f", "筛选"),
        ("q", "退出"),
        ("?", "全部键位"),
    ]
}

fn draw_help(f: &mut Frame, size: Rect) {
    // 11 行内容 + 上下边框,15 行终端(h=13)刚好放下;更矮则截断保留顶部键位。
    let w = 54u16.min(size.width.saturating_sub(2));
    let h = 13u16.min(size.height.saturating_sub(2));
    if w < 30 || h < 6 {
        return;
    }
    let area = Rect::new((size.width - w) / 2, (size.height - h) / 2, w, h);
    let rows: [(&str, &str); 11] = [
        ("j/k ↑↓ · d/u PgUpDn", "移动 / 半页滚动"),
        ("g/G Home/End", "跳到顶 / 底"),
        ("Tab", "树 ↔ 列表 换栏"),
        ("l → · h ←", "展开进入 / 收起回上级"),
        ("Enter", "进入选中目录"),
        ("/", "搜索文件名"),
        ("f", "切换类型筛选"),
        ("s / S", "升降序 / 换排序列"),
        ("r / a / c", "增量(当前根) / 全量 / 取消"),
        ("X", "删除光标所在扫描根(仅索引)"),
        ("q / Esc", "退出(搜索时=返回)"),
    ];
    let mut lines = Vec::new();
    for (k, d) in rows {
        lines.push(Line::from(vec![
            ratatui::text::Span::styled(format!("  {k:<23}"), Style::default().fg(Color::Yellow)),
            ratatui::text::Span::raw(d),
        ]));
    }
    let block = ratatui::widgets::Block::bordered().title(" 键位说明(任意键关闭) ");
    f.render_widget(Paragraph::new(lines).block(block), area);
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
    // 当前目录本身没有文件、但子树里有扫描结果时明确提示,避免"0 文件"被
    // 误读成数据丢失。
    if app.list.total == 0
        && let Some(n) = app.nodes.get(&app.cur_dir)
        && n.agg_files > 0
    {
        line.push_str(&format!(
            " · 本目录无文件,子目录含 {} 个文件 {}",
            n.agg_files,
            model::fmt_bytes(n.agg_bytes.max(0) as u64)
        ));
    }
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
        let sel = i == app.tree_cursor && matches!(app.pane, Pane::Tree);
        if id == crate::tui::PARENT {
            let s = if app.parent_at_top {
                "  ^ .. 已在顶层"
            } else {
                "  ^ .. 上级目录"
            };
            lines.push(Line::styled(s, if sel { sel_style() } else { Style::default().fg(Color::DarkGray) }));
            continue;
        }
        let Some(n) = app.nodes.get(&id) else { continue };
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
    let rows = app.list.total + app.parent_off();
    let start = app.list.top.min(rows);
    let mut lines: Vec<Line> = Vec::new();
    for abs in start..rows.min(start + h) {
        let sel = abs == cur && matches!(app.pane, Pane::List);
        let style = if sel { sel_style() } else { Style::default() };
        if app.list_parent && abs == 0 {
            lines.push(Line::styled(
                if app.parent_at_top {
                    "..  已在顶层"
                } else {
                    "..  上级目录"
                },
                if sel { sel_style() } else { Style::default().fg(Color::DarkGray) },
            ));
            continue;
        }
        let Some(local) = abs.checked_sub(app.parent_off() + app.list.base) else {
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
        // 操作提示(扫描目标根、删除拒绝等)放最前:长进度串不得挤掉它。
        let mut line = String::new();
        if !app.status.is_empty() {
            line.push_str(&app.status);
            line.push_str(" ┃ ");
        }
        line.push_str(&format!(
            "{}扫描 {:.0}s · {} 文件 {} 目录 {} · {} 错误",
            if st.incremental { "增量" } else { "全量" },
            st.started.elapsed().as_secs_f32(),
            files,
            dirs,
            model::fmt_bytes(bytes),
            errors
        ));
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
