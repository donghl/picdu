use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};

use crate::{db, model, query, scan};

#[derive(Parser)]
#[command(name = "picdu", version, about = "高速媒体文件扫描与整理工具(ncdu 风格)。文件永远留在原地,索引只是缓存。")]
pub struct Cli {
    /// 数据库文件路径(默认: 平台状态目录/picdu.db,可用 $PICDU_DB 覆盖)
    #[arg(long, global = true)]
    db: Option<PathBuf>,

    /// 浏览目录:已被扫描根覆盖则直接打开 TUI(不扫描),否则先首次扫描;默认当前目录
    #[arg(default_value = ".")]
    path: PathBuf,

    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// 扫描目录建立索引(只读目录元数据,不读文件内容,不算哈希,不生成缩略图)
    Scan {
        /// 要扫描的目录,可多个
        #[arg(required = true)]
        roots: Vec<PathBuf>,
        /// 扫描线程数(默认按 CPU 自适应,2..16)
        #[arg(short = 'j', long)]
        jobs: Option<usize>,
        /// 跟随符号链接(默认不跟随;目录循环自动识别)
        #[arg(long)]
        follow_symlinks: bool,
        /// 包含隐藏文件/目录(以 . 开头)
        #[arg(long)]
        include_hidden: bool,
        /// 按名称排除某个目录层级,可多次指定(@eaDir 默认已排除)
        #[arg(long)]
        exclude: Vec<String>,
        /// 增量扫描:始终遍历目录结构,但 mtime 未变的目录不再 lstat 文件
        #[arg(long)]
        incremental: bool,
        /// 配合 --incremental:仍重新 lstat 所有文件,捕获就地修改
        #[arg(long)]
        deep: bool,
        /// 不建文件名全文索引(FTS5)
        #[arg(long)]
        no_fts: bool,
        /// 允许扫描系统保护路径
        #[arg(long)]
        force: bool,
    },
    /// 索引总体统计
    Stats,
    /// 管理扫描根(只操作索引,不动磁盘文件)
    Root {
        #[command(subcommand)]
        what: RootCmd,
    },
    /// 列出目录内文件:排序/筛选/搜索,全部走 SQL 分页
    Ls {
        /// 目录(默认第一个扫描根)
        dir: Option<PathBuf>,
        /// 递归列出整棵子树
        #[arg(long)]
        under: bool,
        /// 类型过滤,逗号分隔: media(默认,除 other 外全部)/all/image/video/audio/archive/doc/other
        #[arg(long)]
        kind: Vec<String>,
        /// 按扩展名过滤,逗号分隔: jpg,heic
        #[arg(long)]
        ext: Vec<String>,
        /// 最小体积,如 10M
        #[arg(long)]
        min_size: Option<String>,
        /// 最大体积,如 1G
        #[arg(long)]
        max_size: Option<String>,
        /// 修改时间晚于(含),如 2024-01-31
        #[arg(long)]
        after: Option<String>,
        /// 修改时间早于(含),如 2024-01-31
        #[arg(long)]
        before: Option<String>,
        /// 文件名包含匹配(大小写不敏感)
        #[arg(long)]
        grep: Option<String>,
        /// 排序列: size/mtime/name/kind
        #[arg(long, default_value = "size")]
        sort: String,
        /// 降序
        #[arg(long)]
        desc: bool,
        /// 显示条数
        #[arg(short = 'n', long, default_value_t = 50)]
        limit: i64,
        /// 偏移(翻页)
        #[arg(long, default_value_t = 0)]
        offset: i64,
    },
    /// 全库最大文件 Top N
    Top {
        #[arg(short = 'n', long, default_value_t = 20)]
        n: i64,
        /// 类型: media(默认,除 other 外全部)/all/image/video/audio/archive/doc/other
        #[arg(long)]
        kind: Option<String>,
        /// 扩展名过滤,逗号分隔
        #[arg(long)]
        ext: Option<String>,
    },
    /// ncdu 风格终端浏览(TUI):边扫边看,SQL 分页,只读不改文件
    Tui,
    /// 显示数据库路径
    Db,
}

#[derive(Subcommand)]
enum RootCmd {
    /// 列出扫描根(标注已丢失的路径)
    Ls,
    /// 删除扫描根及其索引;磁盘文件一律不动
    Rm {
        /// 与 root ls 一致的路径字符串
        path: String,
        /// 跳过交互确认(脚本用;请先 root ls 看清再加)
        #[arg(long)]
        yes: bool,
    },
}

pub fn run() -> Result<()> {
    let cli = Cli::parse();
    let db_path = query::db_path(cli.db.as_deref())?;
    let mut conn = db::open(&db_path)?;
    let fts_ok = db::init_schema(&mut conn)?;

    match cli.cmd {
        // 裸 picdu [目录]:打开 TUI 并落位到该目录。索引是全局的——已被现有
        // 扫描根覆盖时立即打开、不扫描;只有从未收录过的目录才先做一次首次扫描。
        None => {
            let root = cli.path.canonicalize()?;
            check_protected(std::slice::from_ref(&root), false)?;
            let covered: bool = {
                let mut stmt = conn.prepare("SELECT path FROM roots")?;
                let mut rows = stmt.query([])?;
                let mut hit = false;
                while let Some(r) = rows.next()? {
                    let p: String = r.get(0)?;
                    if Path::new(&p) == root.as_path() || root.starts_with(p.as_str()) {
                        hit = true;
                        break;
                    }
                }
                hit
            };
            if !covered {
                println!("首次扫描 {root:?}(之后打开无需再扫)…");
                let cancel = Arc::new(AtomicBool::new(false));
                {
                    let c = Arc::clone(&cancel);
                    ctrlc::set_handler(move || {
                        if !c.swap(true, Ordering::Relaxed) {
                            eprintln!("收到中断,正在优雅停止(未完成的部分请重新扫描)…");
                        }
                    })
                    .ok();
                }
                let opts = scan::Opts {
                    jobs: 0,
                    follow_symlinks: false,
                    include_hidden: false,
                    excludes: vec![],
                    fts: fts_ok,
                    incremental: false,
                    deep: false,
                    cancel,
                    silent: false,
                };
                let report = scan::scan(&mut conn, std::slice::from_ref(&root), &opts)?;
                for n in &report.notes {
                    println!("  说明:{n}");
                }
            }
            crate::tui::run(&db_path, fts_ok, Some(root))?;
        }
        Some(Cmd::Tui) => {
            let land = std::env::current_dir().ok().and_then(|d| d.canonicalize().ok());
            crate::tui::run(&db_path, fts_ok, land)?;
        }
        Some(Cmd::Scan { roots, jobs, follow_symlinks, include_hidden, exclude, incremental, deep, no_fts, force }) => {
            check_protected(&roots, force)?;
            let cancel = Arc::new(AtomicBool::new(false));
            {
                let c = Arc::clone(&cancel);
                ctrlc::set_handler(move || {
                    if !c.swap(true, Ordering::Relaxed) {
                        eprintln!("收到中断,正在优雅停止(未完成的部分请重新全量扫描)…");
                    }
                })
                .ok();
            }
            if !no_fts && !fts_ok {
                eprintln!("提示: 此 SQLite 构建不支持 FTS5,文件名全文搜索已禁用");
            }
            println!("数据库: {}", db_path.display());
            let opts = scan::Opts {
                jobs: jobs.unwrap_or(0),
                follow_symlinks,
                include_hidden,
                excludes: exclude,
                fts: !no_fts && fts_ok,
                incremental,
                deep,
                cancel,
                silent: false,
            };
            let report = scan::scan(&mut conn, &roots, &opts)?;
            let rate = report.files as f64 / report.secs.max(0.001);
            println!(
                "{}: {} 文件 / {} 目录 / {} ,用时 {:.1} s({:.0} 文件/秒)",
                if report.cancelled {
                    "已取消(建议重新全量扫描)"
                } else {
                    "完成"
                },
                report.files,
                report.dirs,
                model::fmt_bytes(report.bytes),
                report.secs,
                rate
            );
            if report.specials > 0 {
                println!("  跳过特殊文件(设备/socket/fifo) {} 个", report.specials);
            }
            if report.errors > 0 {
                println!("  错误 {} 个,示例:", report.errors);
                for s in &report.error_samples {
                    println!("    {s}");
                }
            }
            for n in &report.notes {
                println!("  说明:{n}");
            }
        }
        Some(Cmd::Stats) => query::stats(&conn)?,
        Some(Cmd::Root { what }) => match what {
            RootCmd::Ls => {
                let mut stmt = conn.prepare(
                    "SELECT r.id, r.path,
                            (SELECT agg_files FROM dirs WHERE root_id = r.id AND parent_id = 0)
                     FROM roots r ORDER BY r.id",
                )?;
                let mut q = stmt.query([])?;
                while let Some(r) = q.next()? {
                    let id: i64 = r.get(0)?;
                    let path: String = r.get(1)?;
                    let files: Option<i64> = r.get(2)?;
                    let mark = if std::path::Path::new(&path).exists() { "" } else { "  ← 路径已不存在" };
                    println!("{id}\t{path}\t{} 文件{mark}", files.unwrap_or(0));
                }
            }
            RootCmd::Rm { path, yes } => {
                let id = conn
                    .query_row("SELECT id FROM roots WHERE path = ?1", [&path], |r| r.get::<_, i64>(0))
                    .ok();
                match id {
                    Some(id) => {
                        // 删整根索引 = 大库重建要花几十分钟,误删代价真实存在:
                        // 交互终端要求确认;非交互(脚本/管道)必须显式 --yes。
                        let files: i64 = conn.query_row(
                            "SELECT count(*) FROM files WHERE root_id = ?1",
                            [id],
                            |r| r.get(0),
                        )?;
                        if !yes {
                            use std::io::IsTerminal;
                            if !std::io::stdin().is_terminal() {
                                bail!("非交互环境不猜你的意图:确认无误后加 --yes 重跑");
                            }
                            eprint!("删除扫描根 {path} 的索引(约 {files} 个文件;磁盘文件不动,重建需重新扫描)? [y/N] ");
                            std::io::stderr().flush()?;
                            let mut ans = String::new();
                            std::io::stdin().read_line(&mut ans)?;
                            if !matches!(ans.trim(), "y" | "Y" | "yes" | "YES") {
                                println!("已取消,未做任何改动");
                                return Ok(());
                            }
                        }
                        scan::remove_root(&conn, id)?;
                        println!("已删除扫描根 {path}(仅索引,磁盘文件未动;scan <路径> 可重新收录)");
                    }
                    None => bail!("无此扫描根: {path}(用 picdu root ls 查看)"),
                }
            }
        },
        Some(Cmd::Ls { dir, under, kind, ext, min_size, max_size, after, before, grep, sort, desc, limit, offset }) => {
            query::ls(
                &conn,
                &query::LsArgs {
                    dir,
                    under,
                    kind,
                    ext,
                    min_size: min_size.map(|s| model::parse_size(&s)).transpose()?,
                    max_size: max_size.map(|s| model::parse_size(&s)).transpose()?,
                    after: after.map(|s| model::parse_time(&s)).transpose()?,
                    before: before.map(|s| model::parse_time(&s)).transpose()?,
                    grep,
                    sort,
                    desc,
                    limit,
                    offset,
                },
            )?
        }
        Some(Cmd::Top { n, kind, ext }) => query::top(&conn, &query::TopArgs { n, kind, ext })?,
        Some(Cmd::Db) => println!("{}", db_path.display()),
    }
    Ok(())
}

const PROTECTED: [&str; 12] = [
    "/", "/System", "/usr", "/bin", "/sbin", "/etc", "/var", "/dev", "/proc", "/sys", "/private", "/Volumes",
];

pub fn check_protected(roots: &[PathBuf], force: bool) -> Result<()> {
    if force {
        return Ok(());
    }
    for r in roots {
        let canon = std::fs::canonicalize(r).unwrap_or_else(|_| r.clone());
        let s = canon.to_string_lossy().into_owned();
        if PROTECTED.contains(&s.as_str()) {
            bail!("拒绝扫描系统路径 {s}(确认请加 --force)");
        }
    }
    Ok(())
}
