//! 扫描引擎:多线程并行遍历,只做 readdir + lstat,绝不读文件内容。
//!
//! 增量语义(重要):目录 mtime 只在**直属子项**增删改名时变化,因此任何"目录
//! 未变→跳过整棵子树"的做法都会漏掉深层变更。增量模式始终遍历完整目录结构
//! (readdir 本身即遍历成本的下界),只对 mtime(ns 精度)未变的目录跳过文件的
//! lstat 与入库;这类目录 walked=0,其文件行在剪枝时豁免。就地修改文件不会
//! 改动所在目录 mtime,默认增量对这种变化失明——用 --deep 强制重新 lstat。
use std::collections::{HashMap, HashSet};
use std::io::{IsTerminal, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{bail, Context, Result};
use crossbeam_channel::{bounded, unbounded, Receiver, Sender, TryRecvError};
use rusqlite::{params, Connection, OptionalExtension};

use crate::model::{self, classify, extract_ext, FileRow};

const SQL_DIR_UPSERT: &str = "INSERT INTO dirs(id, root_id, parent_id, name, path, mtime, gen, walked, agg_files, agg_bytes)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, 0)
         ON CONFLICT(id) DO UPDATE SET root_id=excluded.root_id, parent_id=excluded.parent_id,
             name=excluded.name, path=excluded.path, mtime=excluded.mtime, gen=excluded.gen,
             walked=excluded.walked";
// 注意:ON CONFLICT 分支绝不能清零 agg_files/agg_bytes。finalize(扫描末尾)
// 会统一重算;若在此清零,扫描进行中(TUI 并发读库)、扫描被取消、或用户
// 中途退出进程时,树与顶栏会长时间显示 0,甚至永久停留为 0。

const SQL_FILE_INS: &str = "INSERT OR REPLACE INTO files(id, root_id, dir_id, name, size, mtime, dev, ino, nlink, kind, symt, gen)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)";

/// 默认按名称排除的目录层级(群晖相册衍生库)。
pub const DEFAULT_EXCLUDES: [&str; 1] = ["@eaDir"];

pub struct Opts {
    pub jobs: usize,
    pub follow_symlinks: bool,
    pub include_hidden: bool,
    pub excludes: Vec<String>,
    pub fts: bool,
    pub incremental: bool,
    pub deep: bool,
    pub cancel: Arc<AtomicBool>,
    /// true 时不向 stderr 写进度行(TUI 内调用,避免穿插 alt-screen 刷屏)。
    pub silent: bool,
}

#[derive(Default)]
pub struct Counters {
    files: AtomicU64,
    dirs: AtomicU64,
    bytes: AtomicU64,
    errors: AtomicU64,
    specials: AtomicU64,
    samples: Mutex<Vec<String>>,
    notes: Mutex<Vec<String>>,
}

impl Counters {
    /// 供 TUI 边扫边看轮询:(files, dirs, bytes, errors)。
    pub fn snapshot(&self) -> (u64, u64, u64, u64) {
        (
            self.files.load(Ordering::Relaxed),
            self.dirs.load(Ordering::Relaxed),
            self.bytes.load(Ordering::Relaxed),
            self.errors.load(Ordering::Relaxed),
        )
    }

    fn err(&self, msg: &str) {
        self.errors.fetch_add(1, Ordering::Relaxed);
        let mut s = self.samples.lock().unwrap();
        if s.len() < 10 {
            s.push(msg.to_string());
        }
    }

    fn note(&self, msg: &str) {
        self.notes.lock().unwrap().push(msg.to_string());
    }
}

pub struct Report {
    pub files: u64,
    pub dirs: u64,
    pub bytes: u64,
    pub errors: u64,
    pub specials: u64,
    pub error_samples: Vec<String>,
    /// 非错误的重要说明(如嵌套扫描根的合并/跳过)。
    pub notes: Vec<String>,
    pub secs: f64,
    pub cancelled: bool,
}

struct DirJob {
    path: PathBuf,
    id: i64,
    root_id: i64,
    scan_gen: i64,
    /// 该目录 mtime 未变:文件项不再 lstat/入库。
    skip_files: bool,
}

enum Ev {
    DirUpsert {
        id: i64,
        root_id: i64,
        parent_id: i64,
        name: Vec<u8>,
        path: Vec<u8>,
        mtime: i64,
        scan_gen: i64,
        walked: bool,
    },
    Files {
        rows: Vec<FileRow>,
    },
}

struct DirInfo {
    id: i64,
    mtime: i64,
}

struct Shared {
    dir_map: Mutex<HashMap<(i64, Vec<u8>), DirInfo>>,
    visited: Mutex<HashSet<(u64, u64)>>,
    inflight: AtomicUsize,
    id_alloc: AtomicI64,
    counters: Arc<Counters>,
}

struct Inner {
    follow: bool,
    include_hidden: bool,
    excludes: Vec<Vec<u8>>,
    incremental: bool,
    deep: bool,
}

/// 扫描若干根目录并写入索引。`conn` 在扫描期间由主线程独占写入。
pub fn scan(conn: &mut Connection, roots: &[PathBuf], opts: &Opts) -> Result<Report> {
    let _lock = acquire_scan_lock(conn)?;
    scan_inner(conn, roots, opts, Arc::new(Counters::default()))
}

/// 同 [`scan`],但进度由调用方持有的 [`Counters`] 累积(TUI 边扫边看轮询)。
pub fn scan_with(
    conn: &mut Connection,
    roots: &[PathBuf],
    opts: &Opts,
    counters: Arc<Counters>,
) -> Result<Report> {
    let _lock = acquire_scan_lock(conn)?;
    scan_inner(conn, roots, opts, counters)
}

/// 同库并发扫描保护:两个实例同时扫会互撞 id 分配、交错 gen,把好索引搅乱。
/// flock 挂在 <db>.lock 上,进程退出/崩溃自动释放,无残留锁问题。
pub struct ScanLock(std::fs::File);

pub fn acquire_scan_lock(conn: &Connection) -> Result<ScanLock> {
    use std::os::unix::io::AsRawFd;
    unsafe extern "C" {
        fn flock(fd: i32, op: i32) -> i32;
    }
    const LOCK_EX: i32 = 2;
    const LOCK_NB: i32 = 4;
    let db_file: String = conn.query_row("SELECT file FROM pragma_database_list WHERE name='main'", [], |r| r.get(0))?;
    let lock_path = std::path::PathBuf::from(format!("{db_file}.lock"));
    let f = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("无法创建扫描锁文件: {}", lock_path.display()))?;
    if unsafe { flock(f.as_raw_fd(), LOCK_EX | LOCK_NB) } != 0 {
        anyhow::bail!(
            "另一个 picdu 实例正在使用此索引扫描(同一库同时只允许一个扫描;\
             查看 TUI 状态栏或先等其完成/取消)"
        );
    }
    Ok(ScanLock(f))
}

fn scan_inner(
    conn: &mut Connection,
    roots: &[PathBuf],
    opts: &Opts,
    counters: Arc<Counters>,
) -> Result<Report> {
    let started = Instant::now();

    let jobs = if opts.jobs == 0 {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(2, 16)
    } else {
        opts.jobs.max(1)
    };

    let next_id = {
        let f: i64 = conn.query_row("SELECT IFNULL(MAX(id),0) FROM files", [], |r| r.get(0))?;
        let d: i64 = conn.query_row("SELECT IFNULL(MAX(id),0) FROM dirs", [], |r| r.get(0))?;
        f.max(d).saturating_add(1).max(1)
    };

    let shared = Arc::new(Shared {
        dir_map: Mutex::new(HashMap::new()),
        visited: Mutex::new(HashSet::new()),
        inflight: AtomicUsize::new(0),
        id_alloc: AtomicI64::new(next_id),
        counters,
    });

    let (dir_tx, dir_rx) = unbounded::<DirJob>();
    let (ev_tx, ev_rx) = bounded::<Ev>(jobs * 4 + 16);

    // (roots.id, gen, 根目录行 id)
    let mut runs: Vec<(i64, i64, i64)> = Vec::new();

    for root in roots {
        // 单个根不可用(已删除的路径、无权限)只跳过并报告,绝不牵连其余根。
        let canon = match std::fs::canonicalize(root) {
            Ok(c) if c.is_dir() => Ok(c),
            Ok(_) => Err(anyhow::anyhow!("不是目录: {}", root.display())),
            Err(e) => Err(anyhow::anyhow!("路径不存在或不可访问: {}({e})", root.display())),
        };
        let canon = match canon {
            Ok(c) => c,
            Err(e) => {
                shared.counters.errors.fetch_add(1, Ordering::Relaxed);
                shared.counters.samples.lock().unwrap().push(e.to_string());
                eprintln!("跳过:{e}");
                continue;
            }
        };
        let rpath = canon.to_string_lossy().into_owned();
        // 不变量:扫描根互不嵌套。否则同一文件被两个根各索引一份——
        // 存储翻倍、树里重复出现、统计虚高。
        let existing: Vec<(i64, String)> = {
            let mut stmt = conn.prepare("SELECT id, path FROM roots")?;
            let mut rows = stmt.query([])?;
            let mut v = Vec::new();
            while let Some(r) = rows.next()? {
                v.push((r.get(0)?, r.get(1)?));
            }
            v
        };
        if let Some((_, p)) = existing.iter().find(|(_, p)| p != &rpath && canon.starts_with(p.as_str())) {
            // 已在现有根子树内:用大根即可,不必单独收录。
            shared.counters.note(&format!("{} 已被扫描根 {p} 覆盖,跳过", canon.display()));
            continue;
        }
        // 新根吞掉既有子根:删子根索引(绝不动磁盘),新根自己会完整扫到。
        for (sid, sp) in existing.iter().filter(|(_, sp)| sp != &rpath && Path::new(sp.as_str()).starts_with(&canon)) {
            remove_root(conn, *sid)?;
            shared.counters.note(&format!("子扫描根 {sp} 已并入 {rpath}(删索引,文件未动)"));
        }
        let root_row: Option<(i64, i64)> = conn
            .query_row(
                "SELECT id, gen FROM roots WHERE path = ?1",
                [&rpath],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let (root_id, sgen) = match root_row {
            Some((id, g)) => {
                let g = g + 1;
                conn.execute("UPDATE roots SET gen = ?1 WHERE id = ?2", params![g, id])?;
                (id, g)
            }
            None => {
                conn.execute(
                    "INSERT INTO roots(path, gen, last_scan) VALUES (?1, 1, 0)",
                    [&rpath],
                )?;
                (conn.last_insert_rowid(), 1)
            }
        };

        // 预载该根的现有目录:目录 intern(稳定 id)与跳过判断的数据源。
        // 全量同样必须预载——id 复用才能让 UPSERT ON CONFLICT(id) 覆盖旧行;
        // 若全量重新分配 id,会与旧行的 UNIQUE(parent_id, name) 撞约束。
        {
            let mut stmt = conn.prepare("SELECT id, parent_id, name, mtime FROM dirs WHERE root_id = ?1")?;
            let mut rows = stmt.query([root_id])?;
            let mut map = shared.dir_map.lock().unwrap();
            while let Some(r) = rows.next()? {
                let id: i64 = r.get(0)?;
                let parent: i64 = r.get(1)?;
                map.insert((parent, r.get::<_, Vec<u8>>(2)?), DirInfo { id, mtime: r.get(3)? });
            }
        }
        // 全量不开场清空:与增量同走 gen 版本化写入(INSERT OR REPLACE 覆盖),
        // 成功完成后才在 finalize 剪掉旧 gen。开场清空 + 用户中途退出 = 索引被毁,
        // 而"打开看一眼就走"恰恰是最常见操作;取消轮保留旧行,数据无损。

        let md = std::fs::symlink_metadata(&canon)
            .with_context(|| format!("无法读取目录元数据: {rpath}"))?;
        let root_mtime = model::epoch_ns(md.modified().unwrap_or(SystemTime::UNIX_EPOCH));
        let root_name = canon.as_os_str().as_bytes().to_vec();
        let existing: Option<(i64, i64)> = conn
            .query_row(
                "SELECT id, mtime FROM dirs WHERE root_id = ?1 AND parent_id = 0",
                [root_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;

        // 根目录 mtime 未变 → 只跳过其直属文件的 lstat,目录树照常遍历。
        let skip_root_files =
            opts.incremental && !opts.deep && existing.is_some_and(|(_, m)| m == root_mtime);

        // 根行 id 必须复用(增量/全量皆然):换 id 会与旧根行撞 UNIQUE(parent_id,name)。
        let root_dir_id = match existing {
            Some((did, _)) => did,
            None => shared.id_alloc.fetch_add(1, Ordering::Relaxed),
        };
        conn.execute(
            SQL_DIR_UPSERT,
            params![
                root_dir_id,
                root_id,
                0_i64,
                root_name.clone(),
                canon.as_os_str().as_bytes(),
                root_mtime,
                sgen,
                !skip_root_files,
            ],
        )?;
        shared.dir_map.lock().unwrap().insert((0, root_name), DirInfo { id: root_dir_id, mtime: root_mtime });
        if opts.follow_symlinks {
            shared.visited.lock().unwrap().insert((md.dev(), md.ino()));
        }
        shared.inflight.fetch_add(1, Ordering::Relaxed);
        dir_tx
            .send(DirJob { path: canon, id: root_dir_id, root_id, scan_gen: sgen, skip_files: skip_root_files })
            .map_err(|_| anyhow::anyhow!("扫描通道已关闭"))?;
        runs.push((root_id, sgen, root_dir_id));
    }

    if runs.is_empty() {
        let notes = shared.counters.notes.lock().unwrap().clone();
        if notes.is_empty() {
            let list = shared.counters.samples.lock().unwrap();
            bail!("无可扫描根:{}", list.join("; "));
        }
        // 全部目标路径都已被既有扫描根覆盖:索引本就包含它们,无事可做。
        return Ok(Report {
            files: 0,
            dirs: 0,
            bytes: 0,
            errors: 0,
            specials: 0,
            error_samples: Vec::new(),
            notes,
            secs: started.elapsed().as_secs_f64(),
            cancelled: false,
        });
    }

    // 进度行(仅终端)
    let stop = Arc::new(AtomicBool::new(false));
    if !opts.silent && std::io::stderr().is_terminal() {
        let counters = Arc::clone(&shared.counters);
        let stop2 = Arc::clone(&stop);
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_millis(400));
                if stop2.load(Ordering::Relaxed) {
                    break;
                }
                let f = counters.files.load(Ordering::Relaxed);
                let secs = started.elapsed().as_secs_f64().max(0.001);
                let _ = write!(
                    std::io::stderr(),
                    "\r\x1b[2K扫描中 {} 文件 / {} 目录 / {} | {:.0} 文件/秒 / 错误 {}",
                    f,
                    counters.dirs.load(Ordering::Relaxed),
                    model::fmt_bytes(counters.bytes.load(Ordering::Relaxed)),
                    f as f64 / secs,
                    counters.errors.load(Ordering::Relaxed),
                );
                let _ = std::io::stderr().flush();
            }
            let _ = write!(std::io::stderr(), "\r\x1b[2K");
            let _ = std::io::stderr().flush();
        });
    }

    let inner = Inner {
        follow: opts.follow_symlinks,
        include_hidden: opts.include_hidden,
        excludes: {
            let mut ex: Vec<Vec<u8>> =
                crate::scan::DEFAULT_EXCLUDES.iter().map(|s| s.as_bytes().to_vec()).collect();
            ex.extend(opts.excludes.iter().map(|s| s.as_bytes().to_vec()));
            ex
        },
        incremental: opts.incremental,
        deep: opts.deep,
    };
    let cancel = Arc::clone(&opts.cancel);

    std::thread::scope(|s| -> Result<()> {
        for _ in 0..jobs {
            let (dir_rx, dir_tx, ev_tx) = (dir_rx.clone(), dir_tx.clone(), ev_tx.clone());
            let (shared, inner, cancel) = (Arc::clone(&shared), &inner, &cancel);
            s.spawn(move || worker_loop(&shared, &dir_rx, &dir_tx, &ev_tx, inner, cancel));
        }
        drop(dir_rx);
        drop(dir_tx);
        drop(ev_tx);
        // 主线程即单写者:避免 SQLite 写锁竞争,事务按批提交。
        writer_loop(conn, &ev_rx, &cancel)
    })?;

    stop.store(true, Ordering::Relaxed);
    let cancelled = opts.cancel.load(Ordering::Relaxed);
    finalize(conn, &runs, opts.incremental, cancelled)?;

    let c = &shared.counters;
    Ok(Report {
        files: c.files.load(Ordering::Relaxed),
        dirs: c.dirs.load(Ordering::Relaxed),
        bytes: c.bytes.load(Ordering::Relaxed),
        errors: c.errors.load(Ordering::Relaxed),
        specials: c.specials.load(Ordering::Relaxed),
        error_samples: c.samples.lock().unwrap().clone(),
        notes: c.notes.lock().unwrap().clone(),
        secs: started.elapsed().as_secs_f64(),
        cancelled,
    })
}

/// 删除扫描根的全部索引行(roots/dirs/files,FTS 由触发器联动清理)。
/// 绝不触碰磁盘文件;重建索引用 `scan <路径>` 即可。
pub fn remove_root(conn: &rusqlite::Connection, root_id: i64) -> rusqlite::Result<()> {
    for sql in [
        "DELETE FROM files WHERE root_id = ?1",
        "DELETE FROM dirs WHERE root_id = ?1",
        "DELETE FROM roots WHERE id = ?1",
    ] {
        conn.execute(sql, [root_id])?;
    }
    Ok(())
}

fn intern(shared: &Shared, parent: i64, name: &[u8]) -> (i64, bool, Option<i64>) {
    let mut map = shared.dir_map.lock().unwrap();
    if let Some(d) = map.get(&(parent, name.to_vec())) {
        return (d.id, false, Some(d.mtime));
    }
    let id = shared.id_alloc.fetch_add(1, Ordering::Relaxed);
    map.insert((parent, name.to_vec()), DirInfo { id, mtime: i64::MIN });
    (id, true, None)
}

fn worker_loop(
    shared: &Shared,
    dir_rx: &Receiver<DirJob>,
    dir_tx: &Sender<DirJob>,
    ev_tx: &Sender<Ev>,
    o: &Inner,
    cancel: &AtomicBool,
) {
    let mut scratch: Vec<FileRow> = Vec::with_capacity(1024);
    loop {
        if cancel.load(Ordering::Relaxed) {
            while dir_rx.try_recv().is_ok() {
                shared.inflight.fetch_sub(1, Ordering::Relaxed);
            }
            break;
        }
        match dir_rx.try_recv() {
            Ok(job) => {
                process_dir(&job, shared, o, dir_tx, ev_tx, cancel, &mut scratch);
                if shared.inflight.fetch_sub(1, Ordering::AcqRel) == 1 {
                    break;
                }
            }
            Err(TryRecvError::Empty) => {
                if shared.inflight.load(Ordering::Acquire) == 0 {
                    break;
                }
                std::thread::sleep(Duration::from_micros(500));
            }
            Err(TryRecvError::Disconnected) => break,
        }
    }
}

fn process_dir(
    job: &DirJob,
    shared: &Shared,
    o: &Inner,
    dir_tx: &Sender<DirJob>,
    ev_tx: &Sender<Ev>,
    cancel: &AtomicBool,
    scratch: &mut Vec<FileRow>,
) {
    if cancel.load(Ordering::Relaxed) {
        return;
    }
    scratch.clear();
    let rd = match std::fs::read_dir(&job.path) {
        Ok(r) => r,
        Err(e) => {
            shared.counters.err(&format!("{}: {e}", job.path.display()));
            return;
        }
    };
    let mut n = 0u64;
    for ent in rd {
        n += 1;
        if n & 0x7FFF == 0 && cancel.load(Ordering::Relaxed) {
            break;
        }
        let ent = match ent {
            Ok(e) => e,
            Err(e) => {
                shared.counters.err(&format!("{}: {e}", job.path.display()));
                continue;
            }
        };
        let name_os = ent.file_name();
        let name = name_os.as_bytes();
        if name.is_empty() {
            continue;
        }
        if !o.include_hidden && name[0] == b'.' {
            continue;
        }
        if !o.excludes.is_empty() && o.excludes.iter().any(|x| x.as_slice() == name) {
            continue;
        }
        let ft = match ent.file_type() {
            Ok(f) => f,
            Err(e) => {
                shared.counters.err(&format!("{}/{}: {e}", job.path.display(), name_os.to_string_lossy()));
                continue;
            }
        };
        let full = job.path.join(&name_os);

        if ft.is_dir() {
            let md = match std::fs::symlink_metadata(&full) {
                Ok(m) => m,
                Err(e) => {
                    shared.counters.err(&format!("{}: {e}", full.display()));
                    continue;
                }
            };
            let mtime = model::epoch_ns(md.modified().unwrap_or(SystemTime::UNIX_EPOCH));
            let (cid, is_new, old_mtime) = intern(shared, job.id, name);
            let skip = o.incremental && !o.deep && !is_new && old_mtime == Some(mtime);
            let _ = ev_tx.send(Ev::DirUpsert {
                id: cid,
                root_id: job.root_id,
                parent_id: job.id,
                name: name.to_vec(),
                path: full.as_os_str().as_bytes().to_vec(),
                mtime,
                scan_gen: job.scan_gen,
                walked: !skip,
            });
            shared.counters.dirs.fetch_add(1, Ordering::Relaxed);
            shared.inflight.fetch_add(1, Ordering::Relaxed);
            // 即使 skip_files 也必须入队:子目录自己的 mtime 才会变,必须逐层下探。
            if dir_tx
                .send(DirJob { path: full, id: cid, root_id: job.root_id, scan_gen: job.scan_gen, skip_files: skip })
                .is_err()
            {
                shared.inflight.fetch_sub(1, Ordering::Relaxed);
            }
        } else if ft.is_symlink() {
            if o.follow {
                // DirEntry::metadata 在 unix 上不跟随符号链接,必须显式跟随。
                match std::fs::metadata(&full) {
                    Ok(tmd) if tmd.is_dir() => {
                        // 循环保护:按 (dev, ino) 去重。
                        if shared.visited.lock().unwrap().insert((tmd.dev(), tmd.ino())) {
                            let (cid, _, _) = intern(shared, job.id, name);
                            let _ = ev_tx.send(Ev::DirUpsert {
                                id: cid,
                                root_id: job.root_id,
                                parent_id: job.id,
                                name: name.to_vec(),
                                path: full.as_os_str().as_bytes().to_vec(),
                                mtime: model::epoch_ns(tmd.modified().unwrap_or(SystemTime::UNIX_EPOCH)),
                                scan_gen: job.scan_gen,
                                walked: true,
                            });
                            shared.counters.dirs.fetch_add(1, Ordering::Relaxed);
                            shared.inflight.fetch_add(1, Ordering::Relaxed);
                            if dir_tx
                                .send(DirJob {
                                    path: full,
                                    id: cid,
                                    root_id: job.root_id,
                                    scan_gen: job.scan_gen,
                                    skip_files: false,
                                })
                                .is_err()
                            {
                                shared.inflight.fetch_sub(1, Ordering::Relaxed);
                            }
                        }
                    }
                    Ok(tmd) => {
                        if job.skip_files {
                            continue;
                        }
                        // --follow:按目标记录(size/mtime/dev/ino 都是目标的)
                        let symt = std::fs::read_link(&full).ok().map(|p| p.as_os_str().as_bytes().to_vec());
                        push_row(shared, job, name, &tmd, symt, scratch);
                    }
                    Err(_) => {
                        // 断链:按 lstat 记录,保留符号链接本身。
                        if job.skip_files {
                            continue;
                        }
                        if let Ok(md) = std::fs::symlink_metadata(&full) {
                            let symt = std::fs::read_link(&full).ok().map(|p| p.as_os_str().as_bytes().to_vec());
                            push_row(shared, job, name, &md, symt, scratch);
                        }
                    }
                }
            } else {
                // 不跟随:指向目录的链接不是文件,不入库(目录视图再说)。
                if std::fs::metadata(&full).is_ok_and(|t| t.is_dir()) {
                    continue;
                }
                if job.skip_files {
                    continue;
                }
                let md = match std::fs::symlink_metadata(&full) {
                    Ok(m) => m,
                    Err(e) => {
                        shared.counters.err(&format!("{}: {e}", full.display()));
                        continue;
                    }
                };
                let symt = std::fs::read_link(&full).ok().map(|p| p.as_os_str().as_bytes().to_vec());
                push_row(shared, job, name, &md, symt, scratch);
            }
        } else if ft.is_file() {
            if job.skip_files {
                continue;
            }
            let md = match std::fs::symlink_metadata(&full) {
                Ok(m) => m,
                Err(e) => {
                    shared.counters.err(&format!("{}: {e}", full.display()));
                    continue;
                }
            };
            push_row(shared, job, name, &md, None, scratch);
        } else {
            // fifo / socket / 设备文件:一律不入库。
            shared.counters.specials.fetch_add(1, Ordering::Relaxed);
        }
    }
    if !scratch.is_empty() {
        if cancel.load(Ordering::Relaxed) {
            scratch.clear();
        } else {
            let rows = std::mem::replace(scratch, Vec::with_capacity(1024));
            let _ = ev_tx.send(Ev::Files { rows });
        }
    }
}

fn push_row(
    shared: &Shared,
    job: &DirJob,
    name: &[u8],
    md: &std::fs::Metadata,
    symt: Option<Vec<u8>>,
    scratch: &mut Vec<FileRow>,
) {
    let kind = classify(extract_ext(name));
    let id = shared.id_alloc.fetch_add(1, Ordering::Relaxed);
    let size = md.len() as i64;
    shared.counters.files.fetch_add(1, Ordering::Relaxed);
    shared.counters.bytes.fetch_add(size as u64, Ordering::Relaxed);
    scratch.push(FileRow {
        id,
        root_id: job.root_id,
        dir_id: job.id,
        name: name.to_vec(),
        size,
        mtime: model::epoch_secs(md.modified().unwrap_or(SystemTime::UNIX_EPOCH)),
        dev: md.dev() as i64,
        ino: md.ino() as i64,
        nlink: md.nlink() as i64,
        scan_gen: job.scan_gen,
        kind,
        symt,
    });
}

fn writer_loop(conn: &mut Connection, ev_rx: &Receiver<Ev>, cancel: &AtomicBool) -> Result<()> {
    let mut tx = conn.transaction()?;
    let mut since = 0usize;
    while let Ok(ev) = ev_rx.recv() {
        // 取消后丢弃积压事件(取消轮本就建议全量重扫),否则退出前要提交
        // 几十万行残留事件,q 退出能拖几十秒。
        if cancel.load(Ordering::Relaxed) {
            while ev_rx.try_recv().is_ok() {}
            break;
        }
        match ev {
            Ev::DirUpsert { id, root_id, parent_id, name, path, mtime, scan_gen, walked } => {
                tx.execute(
                    SQL_DIR_UPSERT,
                    params![id, root_id, parent_id, name, path, mtime, scan_gen, walked],
                )?;
            }
            Ev::Files { rows } => {
                for r in rows {
                    tx.execute(
                        SQL_FILE_INS,
                        params![
                            r.id, r.root_id, r.dir_id, r.name, r.size, r.mtime, r.dev, r.ino, r.nlink,
                            r.kind.as_str(), r.symt, r.scan_gen
                        ],
                    )?;
                    since += 1;
                }
                if since >= 16384 {
                    tx.commit()?;
                    tx = conn.transaction()?;
                    since = 0;
                }
            }
        }
    }
    tx.commit()?;
    Ok(())
}

/// 扫描收尾:增量剪枝 + 目录自底向上统计。
///
/// 剪枝规则:本轮消失的目录(gen 未刷新)连行删除;文件仅在
/// "所在目录本轮被 walked 且文件行未刷新"或"所在目录已不存在"时删除,
/// 未 walked 目录的文件行原样保留。FTS 由触发器自动跟进。
fn finalize(conn: &mut Connection, runs: &[(i64, i64, i64)], incremental: bool, cancelled: bool) -> Result<()> {
    let now = model::epoch_secs(SystemTime::now());
    for (root_id, sgen, root_dir) in runs {
        let tx = conn.transaction()?;
        // 取消轮:数据不完整,禁止剪枝/清除;但聚合必须重算 —— 否则已入库的
        // 文件在树里全是 0B,误导浏览决策(重算是纯读现表,对部分数据安全幂等)。
        if !cancelled {
            // 全量与增量同规则:扫描成功完成后才剪掉上一代数据;取消轮绝不剪枝。
            tx.execute(
                "DELETE FROM files WHERE root_id = ?1 AND gen < ?2
                     AND dir_id IN (SELECT id FROM dirs WHERE root_id = ?1 AND walked = 1)",
                params![root_id, sgen],
            )?;
            tx.execute("DELETE FROM dirs WHERE root_id = ?1 AND gen < ?2", params![root_id, sgen])?;
            // 目录被剪枝后失去归属的文件行一并清除
            tx.execute(
                "DELETE FROM files WHERE root_id = ?1 AND dir_id NOT IN (SELECT id FROM dirs WHERE root_id = ?1)",
                [root_id],
            )?;
        }
        // 直属计数走内存,自底向上滚动后**一次性**写最终值:避免
        // "先清零/写直属再累加"期间树里出现 0 或偏小的中间态,也少一遍全表 UPDATE。
        let mut agg: HashMap<i64, (i64, i64)> = HashMap::new();
        {
            let mut stmt = tx.prepare(
                "SELECT dir_id, COUNT(*), IFNULL(SUM(size), 0) FROM files WHERE root_id = ?1 GROUP BY dir_id",
            )?;
            let mut q = stmt.query([root_id])?;
            while let Some(r) = q.next()? {
                agg.insert(r.get(0)?, (r.get(1)?, r.get(2)?));
            }
        }
        let mut children: HashMap<i64, Vec<i64>> = HashMap::new();
        {
            let mut stmt = tx.prepare("SELECT id, parent_id FROM dirs WHERE root_id = ?1")?;
            let mut rows = stmt.query([root_id])?;
            while let Some(r) = rows.next()? {
                let id: i64 = r.get(0)?;
                let parent: i64 = r.get(1)?;
                agg.entry(id).or_insert((0, 0));
                children.entry(parent).or_default().push(id);
            }
        }
        let mut updates: Vec<(i64, i64, i64)> = Vec::with_capacity(agg.len());
        let mut stack: Vec<(i64, bool)> = vec![(*root_dir, false)];
        while let Some((id, done)) = stack.pop() {
            if done {
                let (mut tf, mut tb) = agg.get(&id).copied().unwrap_or((0, 0));
                if let Some(kids) = children.get(&id) {
                    for k in kids {
                        let (f, b) = agg.get(k).copied().unwrap_or((0, 0));
                        tf += f;
                        tb += b;
                    }
                }
                agg.insert(id, (tf, tb));
                updates.push((tf, tb, id));
            } else {
                stack.push((id, true));
                if let Some(kids) = children.get(&id) {
                    for k in kids {
                        stack.push((*k, false));
                    }
                }
            }
        }
        {
            let mut stmt = tx.prepare_cached("UPDATE dirs SET agg_files = ?1, agg_bytes = ?2 WHERE id = ?3")?;
            for (tf, tb, id) in updates {
                stmt.execute(params![tf, tb, id])?;
            }
        }
        if !cancelled {
            tx.execute("UPDATE roots SET last_scan = ?1 WHERE id = ?2", params![now, root_id])?;
        }
        tx.commit()?;
    }
    Ok(())
}
