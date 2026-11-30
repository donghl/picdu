//! ncdu 风格 TUI:左树右列表,一切查询走 SQL 分页,绝不整表载入。
//! 边扫边看:扫描跑在后台线程(独立连接,WAL 多读单写),主线程轮询进度。
mod ui;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use rusqlite::{Connection, OptionalExtension};
use std::os::unix::ffi::OsStrExt;

use crate::model;
use crate::{db, scan};

const STEP: usize = 400;
pub(crate) const PARENT: i64 = -1;
const KINDS: [&str; 7] = ["media", "image", "video", "audio", "archive", "doc", "other"];

pub fn run(db_path: &Path, fts_ok: bool, land: Option<PathBuf>) -> Result<()> {
    let mut conn = db::open(db_path)?;
    db::init_schema(&mut conn)?;
    // TUI 主线程只做浏览查询:后台扫描 writer 提交大批量时宁可立刻返回 BUSY
    // (列表暂显旧数据)也不能把按键循环卡死几十秒。init_schema 内部会临时
    // 用长超时等写锁,这里必须在其之后收紧。
    conn.busy_timeout(std::time::Duration::from_millis(100))?;
    let mut app = App::new(&conn, db_path, fts_ok);
    // 打开 picdu 的目录 = 直接浏览该目录。启动绝不自动扫描:索引是全局持久的,
    // 刷新由用户显式触发(r 增量 / a 全量),"打开看一眼"不得有任何副作用。
    if let Some(p) = &land {
        if app.land_at(&conn, p).is_ok() {
            app.status = format!("已从索引打开 {}", p.display());
        }
    }
    let mut term = ratatui::init();
    let res = app.event_loop(&mut conn, &mut term);
    ratatui::restore();
    // 先恢复终端,再等后台扫描收尾(cancel 后 writer 提交已扫批次),否则未提交数据全丢。
    app.finish_scan_on_exit();
    res
}

struct TNode {
    parent: i64,
    label: String,
    depth: usize,
    agg_bytes: i64,
    agg_files: i64,
    expanded: bool,
    loaded: bool,
    kids: Vec<i64>,
}

struct FileEntry {
    name: String,
    size: i64,
    mtime: i64,
    nlink: i64,
    symt: bool,
    dir: Option<String>,
    dir_id: i64,
}

#[derive(Default)]
struct ListState {
    entries: Vec<FileEntry>,
    base: usize,
    total: usize,
    total_bytes: i64,
    cursor: usize,
    top: usize,
}

#[derive(PartialEq, Clone, Copy)]
enum Sort {
    Size,
    Mtime,
    Name,
    Kind,
}

#[derive(Debug)]
enum Pane {
    Tree,
    List,
}

struct ScanState {
    incremental: bool,
    started: Instant,
    counters: Arc<scan::Counters>,
}

pub struct App {
    db_path: PathBuf,
    root_paths: Vec<PathBuf>,
    fts_ok: bool,
    quit: bool,

    nodes: std::collections::HashMap<i64, TNode>,
    visible: Vec<i64>,
    tree_cursor: usize,
    tree_top: usize,
    cur_dir: i64,

    list: ListState,
    cur_path: Option<Vec<u8>>,
    sort: Sort,
    desc: bool,
    kind_filter: Option<&'static str>,

    mode_search: bool,
    search_query: String,
    input: Option<String>,
    status: String,
    show_help: bool,
    list_parent: bool,
    parent_at_top: bool,

    pane: Pane,
    scan_st: Option<ScanState>,
    cancel: Option<Arc<AtomicBool>>,
    done_rx: Option<Receiver<std::result::Result<scan::Report, String>>>,
    pending_del: Option<i64>,

    layout_tree: Rect,
    layout_list: Rect,
}

impl App {
    fn new(conn: &Connection, db_path: &Path, fts_ok: bool) -> Self {
        let mut app = App {
            db_path: db_path.to_path_buf(),
            root_paths: Vec::new(),
            fts_ok,
            quit: false,
            nodes: std::collections::HashMap::new(),
            visible: Vec::new(),
            tree_cursor: 0,
            tree_top: 0,
            cur_dir: 0,
            list: ListState::default(),
            cur_path: None,
            sort: Sort::Size,
            desc: true,
            kind_filter: Some("media"),
            mode_search: false,
            search_query: String::new(),
            input: None,
            status: String::new(),
            show_help: false,
            list_parent: false,
            parent_at_top: false,
            pane: Pane::Tree,
            scan_st: None,
            cancel: None,
            done_rx: None,
            pending_del: None,
            layout_tree: Rect::default(),
            layout_list: Rect::default(),
        };
        app.root_paths = load_root_paths(conn);
        if let Err(e) = app.rebuild_tree(conn, None) {
            app.status = format!("加载失败: {e}");
        }
        app.status = "j/k 移动 · l 展开 · Tab 换栏 · f 筛选 · / 搜索 · ? 全部键位".to_string();
        app
    }

    // ---------- 树 ----------

    /// 删除扫描根:仅移除 roots/dirs/files 索引行(FTS 由触发器联动清理),
    /// 绝不触碰磁盘文件。重建后的树与根列表立即生效。
    fn delete_root(&mut self, conn: &Connection, rid: i64) {
        self.pending_del = None;
        let path: String = conn
            .query_row("SELECT path FROM roots WHERE id = ?1", [rid], |r| r.get(0))
            .unwrap_or_default();
        // 主 conn busy_timeout 很短:删除自有重试兜底(扫描 writer 提交间隙)。
        let mut busy = 0;
        let del = loop {
            match scan::remove_root(conn, rid) {
                Ok(()) => break Ok(()),
                Err(e) => {
                    let busy_err = matches!(
                        &e,
                        rusqlite::Error::SqliteFailure(f, _)
                            if f.code == rusqlite::ErrorCode::DatabaseBusy
                    );
                    if busy_err && busy < 10 {
                        busy += 1;
                        std::thread::sleep(std::time::Duration::from_millis(400));
                        continue;
                    }
                    break Err(e);
                }
            }
        };
        if let Err(e) = del {
            self.status = format!("删除扫描根失败:{e}");
            return;
        }
        self.root_paths = load_root_paths(conn);
        let _ = self.rebuild_tree(conn, None);
        self.status = format!("已删除扫描根 {path}(仅索引,磁盘文件未动;用 scan <路径> 可重新收录)");
    }

    fn rebuild_tree(&mut self, conn: &Connection, keep_dir: Option<i64>) -> Result<()> {
        let keep: Vec<i64> = match keep_dir {
            Some(d) => {
                // 自底向上收集 d 及其祖先,反转后为 [根, ..., d]。
                let mut chain = vec![d];
                let mut cur = d;
                while let Ok(p) = conn.query_row("SELECT parent_id FROM dirs WHERE id = ?1", [cur], |r| r.get::<_, i64>(0)) {
                    if p == 0 || p == cur || chain.contains(&p) {
                        break;
                    }
                    chain.push(p);
                    cur = p;
                }
                chain.reverse();
                chain
            }
            None => Vec::new(),
        };
        self.nodes.clear();
        self.visible.clear();
        let roots = load_root_dirs(conn)?;
        for (id, label, af, ab) in roots {
            self.nodes.insert(
                id,
                TNode { parent: 0, label, depth: 0, agg_bytes: ab, agg_files: af, expanded: false, loaded: false, kids: Vec::new() },
            );
            self.visible.push(id);
        }
        self.tree_cursor = 0;
        self.tree_top = 0;
        if let Some(&last) = keep.last() {
            self.cur_dir = last;
        }
        for id in keep {
            if self.nodes.contains_key(&id) {
                self.expand(conn, id)?;
                if let Some(p) = self.visible.iter().position(|&x| x == id) {
                    self.tree_cursor = p;
                }
            }
        }
        if let Some(&id) = self.visible.first() {
            let keep_cur = if self.cur_dir != 0 && self.nodes.contains_key(&self.cur_dir) {
                self.cur_dir
            } else {
                id
            };
            self.cur_dir = keep_cur;
            if !self.mode_search {
                self.list_reload(conn);
            }
        }
        self.refresh_parent_row(conn);
        Ok(())
    }

    /// 启动落位:在当前目录所属根的子树里找到它的索引行,把树展开到这里、
    /// 高亮并让文件列表显示它。不在索引里(未扫描过)→ 保持树顶,返回 Err。
    fn land_at(&mut self, conn: &Connection, path: &Path) -> Result<()> {
        let dir_id: i64 = conn
            .query_row(
                "SELECT d.id FROM dirs d JOIN roots r ON r.id = d.root_id WHERE d.path = ?1",
                [path.as_os_str().as_bytes()],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| anyhow::anyhow!("目录不在索引中"))?;
        // 沿父链取到根行(parent_id=0),再从根逐级展开。
        let mut chain = vec![dir_id];
        loop {
            let cur = *chain.last().unwrap();
            let parent: i64 = conn.query_row("SELECT parent_id FROM dirs WHERE id = ?1", [cur], |r| r.get(0))?;
            if parent == 0 {
                break;
            }
            chain.push(parent);
        }
        for &id in chain.iter().rev() {
            self.expand(conn, id)?;
        }
        if let Some(pos) = self.visible.iter().position(|&x| x == dir_id) {
            self.tree_cursor = pos;
            self.cur_dir = dir_id;
            self.list_reload(conn);
            self.refresh_parent_row(conn);
        }
        Ok(())
    }

    fn expand(&mut self, conn: &Connection, id: i64) -> Result<()> {
        if !self.nodes.contains_key(&id) {
            return Ok(());
        }
        self.load_children(conn, id)?;
        if self.nodes[&id].expanded {
            return Ok(());
        }
        self.nodes.get_mut(&id).unwrap().expanded = true;
        let kids = self.nodes[&id].kids.clone();
        if let Some(pos) = self.visible.iter().position(|&x| x == id) {
            let at = pos + 1;
            for (i, k) in kids.iter().enumerate() {
                self.visible.insert(at + i, *k);
            }
        }
        Ok(())
    }

    fn collapse(&mut self, id: i64) {
        let mut dead = HashSet::new();
        self.descendants(id, &mut dead);
        self.visible.retain(|x| !dead.contains(x));
        if let Some(n) = self.nodes.get_mut(&id) {
            n.expanded = false;
        }
        self.tree_cursor = self.tree_cursor.min(self.visible.len().saturating_sub(1));
    }

    fn descendants(&self, id: i64, out: &mut HashSet<i64>) {
        if let Some(n) = self.nodes.get(&id) {
            for &k in &n.kids {
                if out.insert(k) {
                    self.descendants(k, out);
                }
            }
        }
    }

    /// 树顶虚拟行:当前目录的上级;扫描顶层也保留该行(置灰)。
    fn refresh_parent_row(&mut self, conn: &Connection) {
        if self.visible.first().is_some_and(|&x| x == PARENT) {
            self.visible.remove(0);
            self.tree_cursor = self.tree_cursor.saturating_sub(1);
        }
        let p = conn
            .query_row("SELECT parent_id FROM dirs WHERE id = ?1", [self.cur_dir], |r| r.get::<_, Option<i64>>(0))
            .ok()
            .flatten()
            .unwrap_or(0);
        self.list_parent = !self.mode_search;
        self.parent_at_top = self.cur_dir == 0 || p == 0;
        if self.list_parent {
            self.visible.insert(0, PARENT);
            self.tree_cursor += 1;
        }
    }

    /// 列表首行为 ".." 时,游标空间相对数据行多出的偏移。
    fn parent_off(&self) -> usize {
        self.list_parent as usize
    }

    fn go_parent(&mut self, conn: &Connection) {
        let p = conn
            .query_row("SELECT parent_id FROM dirs WHERE id = ?1", [self.cur_dir], |r| r.get::<_, Option<i64>>(0))
            .ok()
            .flatten()
            .unwrap_or(0);
        if p != 0 {
            self.jump_to_dir(conn, p);
        }
    }

    fn load_children(&mut self, conn: &Connection, id: i64) -> Result<()> {
        if self.nodes.get(&id).is_none_or(|n| n.loaded) {
            return Ok(());
        }
        let depth = self.nodes[&id].depth + 1;
        let rows: Vec<(i64, String, i64, i64)> = {
            let mut stmt = conn.prepare(
                "SELECT id, name, agg_files, agg_bytes FROM dirs
                 WHERE parent_id = ?1 ORDER BY agg_bytes DESC, id LIMIT 5000",
            )?;
            let mut q = stmt.query([id])?;
            let mut v = Vec::new();
            while let Some(r) = q.next()? {
                let did: i64 = r.get(0)?;
                let name: Vec<u8> = r.get(1)?;
                v.push((did, String::from_utf8_lossy(&name).into_owned(), r.get(2)?, r.get(3)?));
            }
            v
        };
        if let Some(n) = self.nodes.get_mut(&id) {
            n.loaded = true;
            n.kids = rows.iter().map(|(cid, ..)| *cid).collect();
        }
        for (cid, label, af, ab) in rows {
            self.nodes.insert(
                cid,
                TNode { parent: id, label, depth, agg_bytes: ab, agg_files: af, expanded: false, loaded: false, kids: Vec::new() },
            );
        }
        Ok(())
    }

    // ---------- 列表 ----------

    fn list_query(&self) -> String {
        if self.mode_search && !self.search_query.is_empty() {
            if self.fts_ok {
                let q = fts_query(&self.search_query).unwrap_or_default();
                if !q.is_empty() {
                    let mut s = format!(
                        "FROM filesearch fs JOIN files f ON f.id = fs.rowid JOIN dirs d ON d.id = f.dir_id WHERE filesearch MATCH '{}'",
                        q.replace('\'', "''")
                    );
                    if let Some(k) = self.kind_filter {
                        s.push_str(&kind_sql(k));
                    }
                    return s;
                }
            }
            let pat = format!("%{}%", like_escape(&self.search_query.to_lowercase()));
            let mut s = format!("FROM files f JOIN dirs d ON d.id = f.dir_id WHERE lower(f.name) LIKE '{pat}' ESCAPE '\\'");
            if let Some(k) = self.kind_filter {
                s.push_str(&kind_sql(k));
            }
            return s;
        }
        let mut s = format!("FROM files f JOIN dirs d ON d.id = f.dir_id WHERE f.dir_id = {}", self.cur_dir);
        if let Some(k) = self.kind_filter {
            s.push_str(&kind_sql(k));
        }
        s
    }

    fn list_reload(&mut self, conn: &Connection) {
        // cur_dir 的所有变更路径都会走到这里,树顶 ".." 行统一在此同步。
        self.refresh_parent_row(conn);
        self.cur_path = conn
            .query_row("SELECT path FROM dirs WHERE id = ?1", [self.cur_dir], |r| r.get::<_, Vec<u8>>(0))
            .ok();
        let from = self.list_query();
        let res: rusqlite::Result<(i64, i64)> = conn.query_row(
            &format!("SELECT COUNT(*), IFNULL(SUM(f.size),0) {from}"),
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        );
        match res {
            Ok((t, b)) => {
                self.list.total = t as usize;
                self.list.total_bytes = b;
            }
            Err(e) => {
                self.status = format!("查询失败: {e}");
                self.list.total = 0;
                self.list.total_bytes = 0;
            }
        }
        self.list.base = 0;
        self.list.cursor = self.parent_off();
        self.list.top = 0;
        self.list.entries = self.fetch(conn, 0, STEP);
    }

    fn fetch(&self, conn: &Connection, offset: usize, limit: usize) -> Vec<FileEntry> {
        let from = self.list_query();
        let (col, dir) = self.sort_sql();
        let order = if self.mode_search {
            "f.size DESC, f.id".to_string()
        } else {
            format!("f.{col} {dir}, f.id")
        };
        let sql = format!(
            "SELECT f.name, f.size, f.mtime, f.nlink, f.symt IS NOT NULL, f.dir_id, d.name \
             {from} ORDER BY {order} LIMIT {limit} OFFSET {offset}"
        );
        let mut out = Vec::with_capacity(limit.min(64));
        if let Ok(mut stmt) = conn.prepare(&sql)
            && let Ok(mut rows) = stmt.query([])
        {
            while let Ok(Some(r)) = rows.next() {
                let name: Vec<u8> = r.get(0).unwrap_or_default();
                let dname: Vec<u8> = r.get(6).unwrap_or_default();
                out.push(FileEntry {
                    name: String::from_utf8_lossy(&name).into_owned(),
                    size: r.get(1).unwrap_or(0),
                    mtime: r.get(2).unwrap_or(0),
                    nlink: r.get(3).unwrap_or(1),
                    symt: r.get(4).unwrap_or(false),
                    dir_id: r.get(5).unwrap_or(0),
                    dir: if self.mode_search {
                        Some(String::from_utf8_lossy(&dname).into_owned())
                    } else {
                        None
                    },
                });
            }
        }
        out
    }

    fn sort_sql(&self) -> (&'static str, &'static str) {
        let col = match self.sort {
            Sort::Size => "size",
            Sort::Mtime => "mtime",
            Sort::Name => "name",
            Sort::Kind => "kind",
        };
        (col, if self.desc { "DESC" } else { "ASC" })
    }

    /// want 为显示行号(含首行 "..");内部翻译成数据行做窗口管理。
    fn list_ensure(&mut self, conn: &Connection, want: usize) {
        let off = self.parent_off();
        if self.list.total == 0 {
            self.list.cursor = off.min(want);
            return;
        }
        let data = (want - off.min(want)).min(self.list.total - 1);
        if want < off {
            self.list.cursor = 0;
            return;
        }
        let end = self.list.base + self.list.entries.len();
        if data >= self.list.base && data < end {
            // 命中已有窗口
        } else if data >= end && data < end + STEP {
            let mut more = self.fetch(conn, end, STEP);
            self.list.entries.append(&mut more);
        } else {
            self.list.base = data.saturating_sub(STEP / 2);
            self.list.entries = self.fetch(conn, self.list.base, STEP);
        }
        self.list.cursor = data + off;
    }

    fn move_cursor(&mut self, conn: &Connection, delta: isize) {
        let rows = self.list.total + self.parent_off();
        if rows == 0 {
            return;
        }
        let want = (self.list.cursor as isize + delta).clamp(0, rows as isize - 1) as usize;
        self.list_ensure(conn, want);
    }

    // ---------- 搜索 ----------

    fn start_search(&mut self, conn: &Connection, q: String) {
        self.mode_search = true;
        self.search_query = q;
        self.list_reload(conn);
        self.status = format!("搜索 \"{}\":{} 个结果", self.search_query, self.list.total);
    }

    fn exit_search(&mut self, conn: &Connection) {
        self.mode_search = false;
        self.search_query.clear();
        self.list_reload(conn);
    }

    fn jump_to_dir(&mut self, conn: &Connection, mut id: i64) {
        let mut chain = Vec::new();
        loop {
            chain.push(id);
            match conn.query_row("SELECT parent_id FROM dirs WHERE id = ?1", [id], |r| r.get::<_, i64>(0)) {
                Ok(p) if p != 0 && p != id => id = p,
                _ => break,
            }
        }
        chain.reverse();
        for &id in &chain {
            let _ = self.expand(conn, id);
            if let Some(p) = self.visible.iter().position(|&x| x == id) {
                self.tree_cursor = p;
            }
        }
        self.mode_search = false;
        self.cur_dir = chain.last().copied().unwrap_or(self.cur_dir);
        self.list_reload(conn);
        self.pane = Pane::List;
    }

    // ---------- 扫描 ----------

    fn start_scan(&mut self, incremental: bool, roots: &[PathBuf]) {
        if self.scan_st.is_some() {
            self.status = "扫描进行中,请等待".to_string();
            return;
        }
        if roots.is_empty() {
            self.status = "索引中没有根目录,请先在命令行运行 picdu scan <目录>".to_string();
            return;
        }
        let db_path = self.db_path.clone();
        let roots = roots.to_vec();
        let scan_label = if incremental {
            if roots.len() == 1 {
                format!("增量扫描 {} …", roots[0].display())
            } else {
                "增量扫描中…".to_string()
            }
        } else {
            "全量扫描中…".to_string()
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let counters = Arc::new(scan::Counters::default());
        let (tx, rx) = channel::<std::result::Result<scan::Report, String>>();
        let counters2 = Arc::clone(&counters);
        let cancel2 = Arc::clone(&cancel);
        std::thread::spawn(move || {
            let send = |r: std::result::Result<scan::Report, String>| {
                let _ = tx.send(r);
            };
            let mut mc = match db::open(&db_path) {
                Ok(c) => c,
                Err(e) => return send(Err(e.to_string())),
            };
            if let Err(e) = db::init_schema(&mut mc) {
                return send(Err(e.to_string()));
            }
            let opts = scan::Opts {
                jobs: 0,
                follow_symlinks: false,
                include_hidden: false,
                excludes: vec![],
                fts: true,
                incremental,
                deep: false,
                cancel: cancel2,
                silent: true,
            };
            match scan::scan_with(&mut mc, &roots, &opts, counters2) {
                Ok(r) => send(Ok(r)),
                Err(e) => send(Err(e.to_string())),
            }
        });
        self.scan_st = Some(ScanState { incremental, started: Instant::now(), counters });
        self.cancel = Some(cancel);
        self.done_rx = Some(rx);
        self.status = scan_label;
    }

    /// 退出 TUI 时:通知扫描线程停止并等待其把已扫批次提交入库(最多 5 秒)。
    fn finish_scan_on_exit(&mut self) {
        if let Some(rx) = self.done_rx.take() {
            if let Some(c) = &self.cancel {
                c.store(true, Ordering::Relaxed);
            }
            let _ = rx.recv_timeout(std::time::Duration::from_secs(5));
        }
        self.cancel = None;
    }

    fn poll_scan(&mut self, conn: &Connection) {
        let rx_exists = self.done_rx.is_some();
        if !rx_exists {
            return;
        }
        let rx = self.done_rx.as_ref().unwrap();
        match rx.try_recv() {
            Ok(res) => {
                self.done_rx = None;
                self.scan_st = None;
                self.cancel = None;
                match res {
                    Ok(r) => {
                        self.status = format!(
                            "{}:{} 文件 / {} 目录 / {} / {} 错误 / 用时 {:.1}s",
                            if r.cancelled { "扫描已取消" } else { "扫描完成" },
                            r.files,
                            r.dirs,
                            model::fmt_bytes(r.bytes),
                            r.errors,
                            r.secs
                        );
                        if r.errors > 0 && let Some(s) = r.error_samples.first() {
                            self.status.push_str(&format!(" · {s}"));
                        }
                        if let Some(n) = r.notes.first() {
                            self.status.push_str(&format!(" · {n}"));
                        }
                    }
                    Err(e) => self.status = format!("扫描失败:{e}"),
                }
                self.root_paths = load_root_paths(conn);
                // 全量扫描会重新编号 id:用扫描前记录的目录路径在新树里重新定位。
                let keep = self.cur_path.as_ref().and_then(|p| {
                    conn.query_row("SELECT id FROM dirs WHERE path = ?1", [p], |r| r.get::<_, i64>(0)).ok()
                });
                let _ = self.rebuild_tree(conn, keep);
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.done_rx = None;
                self.scan_st = None;
                self.status = "扫描线程异常退出".to_string();
            }
        }
    }

    // ---------- 输入 ----------

    fn on_key(&mut self, conn: &Connection, code: KeyCode, mods: KeyModifiers) {
        if mods.contains(KeyModifiers::CONTROL) && matches!(code, KeyCode::Char('c')) {
            self.quit = true;
            return;
        }
        // 帮助弹窗打开时,任意键关闭。
        if self.show_help {
            self.show_help = false;
            return;
        }
        if let Some(buf) = self.input.as_mut() {
            match code {
                KeyCode::Char(c) => buf.push(c),
                KeyCode::Backspace => {
                    buf.pop();
                }
                KeyCode::Enter => {
                    let q = self.input.take().unwrap_or_default();
                    if !q.trim().is_empty() {
                        self.start_search(conn, q.trim().to_string());
                    } else {
                        self.status = "输入为空".to_string();
                    }
                }
                KeyCode::Esc => {
                    self.input = None;
                }
                _ => {}
            }
            return;
        }
        // 删除扫描根的确认拦截:y 执行,任意其他键取消。
        if let Some(rid) = self.pending_del {
            match code {
                KeyCode::Char('y') | KeyCode::Char('Y') => self.delete_root(conn, rid),
                _ => {
                    self.pending_del = None;
                    self.status = "已取消删除".to_string();
                }
            }
            return;
        }
        match code {
            KeyCode::Char('q') | KeyCode::Esc if !self.mode_search => self.quit = true,
            KeyCode::Esc => self.exit_search(conn),
            KeyCode::Char('q') => {
                self.quit = true;
            }
            KeyCode::Tab => {
                self.pane = match self.pane {
                    Pane::Tree => Pane::List,
                    Pane::List => Pane::Tree,
                };
            }
            KeyCode::Char('j') | KeyCode::Down => match self.pane {
                Pane::Tree => self.tree_cursor = (self.tree_cursor + 1).min(self.visible.len().saturating_sub(1)),
                Pane::List => self.move_cursor(conn, 1),
            },
            KeyCode::Char('k') | KeyCode::Up => match self.pane {
                Pane::Tree => self.tree_cursor = self.tree_cursor.saturating_sub(1),
                Pane::List => self.move_cursor(conn, -1),
            },
            KeyCode::Char('d') | KeyCode::PageDown => match self.pane {
                Pane::Tree => {
                    let h = self.list.total.min(20);
                    self.tree_cursor = (self.tree_cursor + h).min(self.visible.len().saturating_sub(1))
                }
                Pane::List => {
                    let want = self.list.cursor + self.list_h();
                    self.list_ensure(conn, want);
                }
            },
            KeyCode::Char('u') | KeyCode::PageUp => match self.pane {
                Pane::Tree => self.tree_cursor = self.tree_cursor.saturating_sub(self.list_h()),
                Pane::List => {
                    let want = self.list.cursor.saturating_sub(self.list_h());
                    self.list_ensure(conn, want);
                }
            },
            KeyCode::Char('g') | KeyCode::Home => match self.pane {
                Pane::Tree => self.tree_cursor = 0,
                Pane::List => self.list_ensure(conn, 0),
            },
            KeyCode::Char('G') | KeyCode::End => match self.pane {
                Pane::Tree => self.tree_cursor = self.visible.len().saturating_sub(1),
                Pane::List => {
                    let want = self.list.total + self.parent_off();
                    self.list_ensure(conn, want.saturating_sub(1));
                }
            },
            KeyCode::Char('l') | KeyCode::Right => match self.pane {
                Pane::Tree => {
                    if let Some(id) = self.cur_tree_id() {
                        if id == PARENT {
                            self.go_parent(conn);
                        } else if self.nodes.get(&id).is_some_and(|n| n.expanded) {
                            self.pane = Pane::List;
                        } else {
                            let _ = self.expand(conn, id);
                        }
                    }
                }
                Pane::List => self.pane = Pane::Tree,
            },
            KeyCode::Char('h') | KeyCode::Left => match self.pane {
                Pane::Tree => {
                    if let Some(id) = self.cur_tree_id() {
                        if self.nodes.get(&id).is_some_and(|n| n.expanded) {
                            self.collapse(id);
                        } else if let Some(p) = self.nodes.get(&id).map(|n| n.parent)
                            && let Some(pos) = self.visible.iter().position(|&x| x == p)
                        {
                            self.tree_cursor = pos;
                        }
                    }
                }
                Pane::List => self.pane = Pane::Tree,
            },
            KeyCode::Enter => {
                if self.mode_search
                    && let Some(d) = self.list.entries.get(self.list.cursor).map(|e| e.dir_id)
                {
                    self.jump_to_dir(conn, d);
                } else if matches!(self.pane, Pane::List) && self.list_parent && self.list.cursor == 0 {
                    self.go_parent(conn);
                } else if matches!(self.pane, Pane::Tree)
                    && let Some(id) = self.cur_tree_id()
                {
                    if id == PARENT {
                        self.go_parent(conn);
                    } else {
                        self.cur_dir = id;
                        self.list_reload(conn);
                        self.pane = Pane::List;
                    }
                }
            }
            KeyCode::Char('?') => self.show_help = true,
            KeyCode::Char('/') => {
                self.input = Some(String::new());
            }
            KeyCode::Char('f') => {
                self.kind_filter = next_kind(self.kind_filter);
                self.list_reload(conn);
            }
            KeyCode::Char('s') => {
                self.desc = !self.desc;
                self.list_reload(conn);
            }
            KeyCode::Char('S') => {
                self.sort = match self.sort {
                    Sort::Size => Sort::Mtime,
                    Sort::Mtime => Sort::Name,
                    Sort::Name => Sort::Kind,
                    Sort::Kind => Sort::Size,
                };
                self.list_reload(conn);
            }
            KeyCode::Char('r') => {
                // 增量扫描只刷当前目录所属的根:浏览时刷新正在看的部分,其他根不动。
                let target: Option<PathBuf> = if self.cur_dir > 0 {
                    conn.query_row(
                        "SELECT r.path FROM dirs d JOIN roots r ON r.id = d.root_id WHERE d.id = ?1",
                        [self.cur_dir],
                        |r| r.get::<_, String>(0),
                    )
                    .ok()
                    .map(PathBuf::from)
                } else {
                    None
                };
                let roots: Vec<PathBuf> = match target {
                    Some(p) => vec![p],
                    None => self.root_paths.clone(),
                };
                self.start_scan(true, &roots);
            }
            KeyCode::Char('a') => {
                let rp = self.root_paths.clone();
                self.start_scan(false, &rp);
            }
            KeyCode::Char('c') => {
                if let Some(c) = &self.cancel {
                    c.store(true, Ordering::Relaxed);
                    self.status = "正在取消扫描…".to_string();
                }
            }
            KeyCode::Char('X') => {
                if let Some(id) = self.cur_tree_id() {
                    let root_row = conn
                        .query_row(
                            "SELECT root_id, parent_id FROM dirs WHERE id = ?1",
                            [id],
                            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
                        )
                        .ok();
                    match root_row {
                        Some((rid, 0)) if rid > 0 => {
                            let path: String = conn
                                .query_row("SELECT path FROM roots WHERE id = ?1", [rid], |r| r.get(0))
                                .unwrap_or_default();
                            let gone = !std::path::Path::new(&path).exists();
                            if self.scan_st.is_some() && !gone {
                                self.status = "此根扫描中,不能删(等完成或按 c 取消)".to_string();
                            } else {
                                self.pending_del = Some(rid);
                                self.status = format!("删除扫描根 {path}? y=删 / 其他键=取消(仅删索引,文件不动)");
                            }
                        }
                        _ => self.status = "光标移到树中的扫描根行才能删除(X)".to_string(),
                    }
                }
            }
            _ => {}
        }
        // 树光标移动 = 实时预览该目录(切换 cur_dir)。光标在 ".." 虚拟行或
        // 搜索模式时不动;".." 行本身恒在,不会因移动而消失。
        if matches!(
            code,
            KeyCode::Char('j' | 'k' | 'd' | 'u' | 'g' | 'G')
                | KeyCode::Up
                | KeyCode::Down
                | KeyCode::PageUp
                | KeyCode::PageDown
                | KeyCode::Home
                | KeyCode::End
        ) && matches!(self.pane, Pane::Tree)
            && !self.visible.is_empty()
            && !self.mode_search
        {
            let id = self.visible[self.tree_cursor];
            if id != self.cur_dir && id != PARENT {
                self.cur_dir = id;
                self.list_reload(conn);
            }
        }
    }

    fn on_mouse(&mut self, conn: &Connection, ev: MouseEvent) {
        let in_tree = within(self.layout_tree, ev.column, ev.row);
        let in_list = within(self.layout_list, ev.column, ev.row);
        match ev.kind {
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                let d = if matches!(ev.kind, MouseEventKind::ScrollDown) { 3 } else { -3 };
                if in_tree {
                    self.tree_cursor =
                        (self.tree_cursor as isize + d).clamp(0, self.visible.len() as isize - 1) as usize;
                } else if in_list {
                    self.move_cursor(conn, d);
                }
            }
            MouseEventKind::Down(crossterm::event::MouseButton::Left) => {
                if in_tree {
                    let y = ev.row.saturating_sub(self.layout_tree.y) as usize;
                    let idx = self.tree_top + y;
                    if idx < self.visible.len() {
                        self.tree_cursor = idx;
                        self.pane = Pane::Tree;
                        let id = self.visible[idx];
                        if id == PARENT {
                            self.go_parent(conn);
                        } else if !self.mode_search && id != self.cur_dir {
                            self.cur_dir = id;
                            self.list_reload(conn);
                        }
                    }
                } else if in_list {
                    let y = ev.row.saturating_sub(self.layout_list.y) as usize;
                    let idx = self.list.top + y;
                    self.pane = Pane::List;
                    if idx < self.list.total + self.parent_off() {
                        self.list_ensure(conn, idx);
                    }
                }
            }
            _ => {}
        }
    }

    fn list_h(&self) -> usize {
        (self.layout_list.height as usize).max(1)
    }

    fn cur_tree_id(&self) -> Option<i64> {
        self.visible.get(self.tree_cursor).copied()
    }

    // ---------- 主循环 ----------

    fn event_loop(&mut self, conn: &mut Connection, term: &mut ratatui::DefaultTerminal) -> Result<()> {
        while !self.quit {
            term.draw(|f| ui::draw(f, self))?;
            if event::poll(Duration::from_millis(200))? {
                match event::read()? {
                    Event::Key(k) if k.kind == KeyEventKind::Press => self.on_key(conn, k.code, k.modifiers),
                    Event::Mouse(m) => self.on_mouse(conn, m),
                    Event::Resize(_, _) => {}
                    _ => {}
                }
            }
            self.poll_scan(conn);
        }
        if let Some(c) = &self.cancel {
            c.store(true, Ordering::Relaxed);
        }
        Ok(())
    }
}

// ---------- 辅助 ----------

fn within(r: Rect, x: u16, y: u16) -> bool {
    r.x <= x && x < r.x + r.width && r.y <= y && y < r.y + r.height
}

fn load_root_paths(conn: &Connection) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(mut stmt) = conn.prepare("SELECT path FROM roots ORDER BY id")
        && let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0))
    {
        for p in rows.flatten() {
            out.push(PathBuf::from(p));
        }
    }
    out
}

fn load_root_dirs(conn: &Connection) -> rusqlite::Result<Vec<(i64, String, i64, i64)>> {
    let mut stmt = conn.prepare(
        "SELECT d.id, d.path, d.agg_files, d.agg_bytes FROM dirs d
         WHERE d.parent_id = 0 AND d.root_id > 0 ORDER BY d.root_id",
    )?;
    let mut q = stmt.query([])?;
    let mut v = Vec::new();
    while let Some(r) = q.next()? {
        let id: i64 = r.get(0)?;
        let path: Vec<u8> = r.get(1)?;
        let af: i64 = r.get(2)?;
        let ab: i64 = r.get(3)?;
        v.push((id, String::from_utf8_lossy(&path).into_owned(), af, ab));
    }
    Ok(v)
}

/// TUI 类型筛选 SQL 片段("media" 为虚拟类:非 other 全部;KINDS 全为内部常量)。
fn kind_sql(k: &str) -> String {
    if k == "media" {
        " AND f.kind != 'other'".to_string()
    } else {
        format!(" AND f.kind = '{k}'")
    }
}

fn next_kind(cur: Option<&'static str>) -> Option<&'static str> {
    match cur {
        None => KINDS.first().copied(),
        Some(c) => match KINDS.iter().position(|k| *k == c) {
            Some(i) if i + 1 < KINDS.len() => Some(KINDS[i + 1]),
            _ => None,
        },
    }
}

fn like_escape(s: &str) -> String {
    s.replace('%', "\\%").replace('_', "\\_")
}

fn fts_query(q: &str) -> Option<String> {
    let mut parts = Vec::new();
    for t in q.split_whitespace() {
        let clean: String =
            t.chars().filter(|c| c.is_alphanumeric() || matches!(c, '.' | '-' | '_')).collect();
        if clean.is_empty() {
            continue;
        }
        parts.push(if clean.contains('.') { format!("\"{clean}\"") } else { clean });
    }
    (!parts.is_empty()).then(|| parts.join(" AND "))
}
