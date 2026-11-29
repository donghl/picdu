//! 查询层:所有浏览/筛选/排序都是 SQL 分页,绝不整表载入内存。
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use rusqlite::{params, params_from_iter, Connection, OptionalExtension};

use crate::model::{self, Kind};

/// --db 显式指定 > $PICDU_DB > 平台状态目录。
pub fn db_path(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        return Ok(p.to_path_buf());
    }
    if let Ok(p) = std::env::var("PICDU_DB")
        && !p.is_empty()
    {
        return Ok(PathBuf::from(p));
    }
    let dirs = directories::ProjectDirs::from("", "", "picdu")
        .context("无法确定用户状态目录,请用 --db 指定数据库路径")?;
    Ok(dirs.state_dir().unwrap_or_else(|| dirs.data_dir()).join("picdu.db"))
}

/// 把用户给的路径解析为 dirs 表行 id(扫描根 -> 根行;其下 -> 逐级 path 查找)。
pub fn resolve_dir(conn: &Connection, path: &Path) -> Result<i64> {
    let canon = std::fs::canonicalize(path)
        .with_context(|| format!("路径不存在: {}", path.display()))?;
    let text = canon.to_string_lossy().into_owned();
    let roots: Vec<(i64, String)> = {
        let mut stmt = conn.prepare("SELECT id, path FROM roots")?;
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?
    };
    if roots.is_empty() {
        bail!("尚未扫描任何目录,先运行: picdu scan <目录>");
    }
    for (root_id, rpath) in roots {
        let rel = if text == rpath {
            String::new()
        } else if let Some(rest) = text.strip_prefix(&format!("{rpath}/")) {
            rest.to_string()
        } else {
            continue;
        };
        let mut cur: i64 = conn.query_row(
            "SELECT id FROM dirs WHERE root_id = ?1 AND parent_id = 0",
            [root_id],
            |r| r.get(0),
        )?;
        if rel.is_empty() {
            return Ok(cur);
        }
        let mut prefix = rpath.clone();
        for comp in rel.split('/') {
            prefix.push('/');
            prefix.push_str(comp);
            let found: Option<i64> = conn
                .query_row(
                    "SELECT id FROM dirs WHERE parent_id = ?1 AND path = ?2",
                    params![cur, prefix.as_bytes()],
                    |r| r.get(0),
                )
                .optional()?;
            match found {
                Some(id) => cur = id,
                None => bail!("目录未在索引中(未扫描或不存在): {prefix}"),
            }
        }
        return Ok(cur);
    }
    bail!("路径不属于任何已扫描根目录: {text}(先用 picdu scan 扫描)")
}

fn clean_ext(e: &str) -> Result<String> {
    let ext = e.trim().trim_start_matches('.').to_ascii_lowercase();
    if ext.is_empty() || !ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
        bail!("非法扩展名: {e}");
    }
    Ok(ext)
}

fn like_escape(s: &str) -> String {
    s.replace('%', "\\%").replace('_', "\\_")
}

// ---------- stats ----------

pub fn stats(conn: &Connection) -> Result<()> {
    println!("picdu 索引统计");
    let roots: Vec<(String, i64, i64)> = {
        let mut stmt = conn.prepare("SELECT path, gen, last_scan FROM roots ORDER BY id")?;
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<_, _>>()?
    };
    if roots.is_empty() {
        println!("尚无扫描记录。用法: picdu scan <目录>");
        return Ok(());
    }
    println!();
    for (path, sgen, last) in &roots {
        let last_s = if *last == 0 { "从未".to_string() } else { model::fmt_ts(*last) };
        println!("根目录   {path}  (gen {sgen}, 上次扫描 {last_s})");
    }

    let (files, bytes, media, hardlinks, symlinks): (i64, i64, i64, i64, i64) = conn.query_row(
        "SELECT COUNT(*), IFNULL(SUM(size),0),
                IFNULL(SUM(CASE WHEN kind IN ('image','video','audio') THEN size ELSE 0 END),0),
                IFNULL(SUM(nlink > 1), 0), IFNULL(SUM(symt IS NOT NULL), 0)
         FROM files",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )?;
    println!("\n文件     {files} 个, 合计 {}", model::fmt_bytes(bytes as u64));
    println!("媒体     {}", model::fmt_bytes(media as u64));
    let dedup: i64 = conn.query_row(
        "SELECT IFNULL(SUM(s), 0) FROM (
           SELECT MIN(size) AS s FROM files WHERE nlink > 1 GROUP BY dev, ino
           UNION ALL
           SELECT size FROM files WHERE nlink = 1)",
        [],
        |r| r.get(0),
    )?;
    println!("去硬链接 {} (硬链接文件 {hardlinks} 个, 符号链接文件 {symlinks} 个)", model::fmt_bytes(dedup as u64));

    println!("\n按类型:");
    {
        let mut stmt = conn.prepare(
            "SELECT kind, COUNT(*), IFNULL(SUM(size),0) FROM files GROUP BY kind ORDER BY 3 DESC",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let kind: String = r.get(0)?;
            let count: i64 = r.get(1)?;
            let bytes: i64 = r.get(2)?;
            println!("  {kind:8} {count:>10} 个  {}", model::fmt_bytes(bytes as u64));
        }
    }

    println!("\n最大目录 Top 10:");
    {
        let mut stmt = conn.prepare(
            "SELECT path, agg_files, agg_bytes FROM dirs
             WHERE parent_id != 0 AND root_id > 0 ORDER BY agg_bytes DESC LIMIT 10",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let path: Vec<u8> = r.get(0)?;
            let files: i64 = r.get(1)?;
            let bytes: i64 = r.get(2)?;
            println!(
                "  {:>9}  {:>8} 个文件  {}",
                model::fmt_bytes(bytes as u64),
                files,
                String::from_utf8_lossy(&path)
            );
        }
    }
    Ok(())
}

// ---------- ls ----------

pub struct LsArgs {
    pub dir: Option<PathBuf>,
    pub under: bool,
    pub kind: Vec<String>,
    pub ext: Vec<String>,
    pub min_size: Option<u64>,
    pub max_size: Option<u64>,
    pub after: Option<i64>,
    pub before: Option<i64>,
    pub grep: Option<String>,
    pub sort: String,
    pub desc: bool,
    pub limit: i64,
    pub offset: i64,
}

pub fn ls(conn: &Connection, a: &LsArgs) -> Result<()> {
    let dir_id: i64 = match &a.dir {
        Some(p) => resolve_dir(conn, p)?,
        None => conn
            .query_row(
                "SELECT d.id FROM roots r JOIN dirs d ON d.root_id = r.id AND d.parent_id = 0
                 ORDER BY r.id LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()?
            .context("没有已扫描的根目录,请指定路径或先扫描")?,
    };
    println!("目录: {}", dir_path_text(conn, dir_id)?);

    // --under 时 ?1 已被子查询占用,条件编号从 2 起。
    let base = a.under as usize;
    let mut where_sql = String::new();
    let mut args: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
    macro_rules! add {
        ($sql:expr, $val:expr) => {{
            args.push(Box::new($val));
            if !where_sql.is_empty() {
                where_sql.push_str(" AND ");
            }
            where_sql.push_str(&format!("{}?{}", $sql, base + args.len()));
        }};
    }

    if !a.under {
        add!("dir_id = ", dir_id);
    }
    let mut kinds: Vec<&'static str> = Vec::new();
    let mut kind_all = false;
    for s in if a.kind.is_empty() {
        vec!["media"]
    } else {
        a.kind.iter().flat_map(|s| s.split(',')).collect()
    } {
        match s.trim().to_ascii_lowercase().as_str() {
            "media" | "媒体" => kinds.extend_from_slice(&["image", "video", "audio", "archive", "doc"]),
            "all" | "全部" | "*" => kind_all = true,
            other => kinds.push(Kind::parse(other)?.as_str()),
        }
    }
    if !kind_all && !kinds.is_empty() {
        kinds.sort_unstable();
        kinds.dedup();
        let mut marks = Vec::new();
        for k in kinds {
            args.push(Box::new(k.to_string()));
            marks.push(format!("?{}", base + args.len()));
        }
        if !where_sql.is_empty() {
            where_sql.push_str(" AND ");
        }
        where_sql.push_str(&format!("kind IN ({})", marks.join(",")));
    }
    for e in a.ext.iter().flat_map(|s| s.split(',')) {
        add!("lower(name) LIKE ", format!("%.{}", clean_ext(e)?));
    }
    if let Some(v) = a.min_size {
        add!("size >= ", v as i64);
    }
    if let Some(v) = a.max_size {
        add!("size <= ", v as i64);
    }
    if let Some(v) = a.after {
        add!("mtime >= ", v);
    }
    if let Some(v) = a.before {
        add!("mtime <= ", v);
    }
    if let Some(g) = &a.grep {
        add!("lower(name) LIKE ? ESCAPE '\\'", format!("%{}%", like_escape(&g.to_lowercase())));
    }

    let filter = if a.under {
        let scope = "dir_id IN (WITH RECURSIVE sub(id) AS (SELECT ?1 UNION ALL SELECT d.id FROM dirs d JOIN sub ON d.parent_id = sub.id) SELECT id FROM sub)";
        if where_sql.is_empty() {
            scope.to_string()
        } else {
            format!("{scope} AND ({where_sql})")
        }
    } else {
        format!("({where_sql})")
    };

    let mut bind: Vec<&dyn rusqlite::types::ToSql> = Vec::new();
    if a.under {
        bind.push(&dir_id);
    }
    for x in &args {
        bind.push(x.as_ref());
    }

    let (total, total_bytes): (i64, i64) = conn.query_row(
        &format!("SELECT COUNT(*), IFNULL(SUM(size),0) FROM files WHERE {filter}"),
        params_from_iter(bind.iter().copied()),
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;

    let sort_col = match a.sort.as_str() {
        "size" => "size",
        "mtime" => "mtime",
        "name" => "name",
        "kind" => "kind",
        _ => bail!("--sort 支持 size/mtime/name/kind"),
    };
    let dir_order = if a.desc { "DESC" } else { "ASC" };
    let sql = format!(
        "SELECT name, size, mtime, kind, symt, nlink FROM files WHERE {filter}
         ORDER BY {sort_col} {dir_order}, id LIMIT ? OFFSET ?"
    );
    let limit = a.limit;
    let offset = a.offset;
    bind.push(&limit);
    bind.push(&offset);
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(params_from_iter(bind.iter().copied()))?;
    let mut n = 0u64;
    while let Some(r) = rows.next()? {
        let name: Vec<u8> = r.get(0)?;
        let size: i64 = r.get(1)?;
        let mtime: i64 = r.get(2)?;
        let kind: String = r.get(3)?;
        let symt: Option<Vec<u8>> = r.get(4)?;
        let nlink: i64 = r.get(5)?;
        let mut badges = String::new();
        if nlink > 1 {
            badges.push_str(&format!(" x{nlink}"));
        }
        if let Some(t) = &symt {
            badges.push_str(&format!(" -> {}", String::from_utf8_lossy(t)));
        }
        println!(
            "{:>9}  {}  {kind:7} {}{badges}",
            model::fmt_bytes(size as u64),
            model::fmt_ts(mtime),
            String::from_utf8_lossy(&name),
        );
        n += 1;
    }
    drop(rows);
    drop(stmt);
    if total == 0 {
        println!("(无匹配文件)");
    } else if n < total as u64 {
        println!(
            "\n显示 {n}/{} —— 用 --offset {} 翻页(总计 {})",
            total,
            a.offset + a.limit,
            model::fmt_bytes(total_bytes as u64)
        );
    } else {
        println!("\n共 {total} 个文件,{}", model::fmt_bytes(total_bytes as u64));
    }
    Ok(())
}

fn dir_path_text(conn: &Connection, dir_id: i64) -> Result<String> {
    let path: Vec<u8> = conn.query_row("SELECT path FROM dirs WHERE id = ?1", [dir_id], |r| r.get(0))?;
    Ok(String::from_utf8_lossy(&path).into_owned())
}

// ---------- top ----------

pub struct TopArgs {
    pub n: i64,
    pub kind: Option<String>,
    pub ext: Option<String>,
}

pub fn top(conn: &Connection, a: &TopArgs) -> Result<()> {
    let mut where_sql = String::from("f.nlink = 1 AND f.symt IS NULL");
    let mut args: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
    macro_rules! add {
        ($sql:expr, $val:expr) => {{
            args.push(Box::new($val));
            where_sql.push_str(&format!(" AND {}?{}", $sql, args.len()));
        }};
    }
    // 本工具定位媒体整理:默认只看媒体,--kind all 恢复全量。
    let kind = a.kind.clone().unwrap_or_else(|| "media".to_string());
    if let Some(c) = Kind::condition("f.kind", &kind)? {
        where_sql.push_str(&format!(" AND {c}"));
    }
    if let Some(e) = &a.ext {
        add!("lower(f.name) LIKE ", format!("%.{}", clean_ext(e)?));
    }
    let n = a.n;
    args.push(Box::new(n));
    let sql = format!(
        "SELECT f.name, d.path, f.size, f.mtime, f.kind FROM files f
         JOIN dirs d ON d.id = f.dir_id
         WHERE {where_sql} ORDER BY f.size DESC LIMIT ?"
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(params_from_iter(args.iter().map(|a| a.as_ref())))?;
    while let Some(r) = rows.next()? {
        let name: Vec<u8> = r.get(0)?;
        let dir: Vec<u8> = r.get(1)?;
        let size: i64 = r.get(2)?;
        let mtime: i64 = r.get(3)?;
        let kind: String = r.get(4)?;
        println!(
            "{:>9}  {}  {kind:7} {}/{}",
            model::fmt_bytes(size as u64),
            model::fmt_ts(mtime),
            String::from_utf8_lossy(&dir),
            String::from_utf8_lossy(&name),
        );
    }
    Ok(())
}
