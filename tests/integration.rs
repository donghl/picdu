use std::fs;
use std::os::unix::fs as unixfs;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use picdu::{db, query, scan};
use rusqlite::Connection;

fn open(db_path: &Path) -> Connection {
    let mut c = db::open(db_path).unwrap();
    assert!(db::init_schema(&mut c).unwrap());
    c
}

fn opts(inc: bool) -> scan::Opts {
    scan::Opts {
        jobs: 3,
        follow_symlinks: false,
        include_hidden: false,
        excludes: vec![],
        fts: true,
        incremental: inc,
        deep: false,
        cancel: Arc::new(AtomicBool::new(false)),
        silent: true,
    }
}

fn rescan(db_path: &Path, root: &Path, inc: bool) -> Connection {
    let mut conn = open(db_path);
    let r = scan::scan(&mut conn, &[root.to_path_buf()], &opts(inc)).unwrap();
    assert!(!r.cancelled);
    assert_eq!(r.errors, 0, "errors: {:?}", r.error_samples);
    conn
}

fn one_i64(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |r| r.get(0)).unwrap()
}

/// 目录树:
/// img/a.jpg(1000) img/b.PNG(500) img/.hidden.jpg(9,默认排除)
/// vid/c.mp4(2000) vid/d.mkv(0) vid/hard.jpg(a.jpg 硬链接)
/// uni目录/图片 一.jpg(111)  doc.txt(100)
/// link.jpg(->img/a.jpg) linkdir(->img) empty/ sock(unix socket)
/// 默认扫描入库文件数:8
fn build_tree(root: &Path) {
    fs::create_dir_all(root.join("img")).unwrap();
    fs::create_dir_all(root.join("vid")).unwrap();
    fs::create_dir_all(root.join("uni目录")).unwrap();
    fs::create_dir_all(root.join("empty")).unwrap();
    let w = |p: PathBuf, n: usize| {
        fs::write(&p, vec![b'x'; n]).unwrap();
    };
    w(root.join("img/a.jpg"), 1000);
    w(root.join("img/b.PNG"), 500);
    w(root.join("img/.hidden.jpg"), 9);
    w(root.join("vid/c.mp4"), 2000);
    w(root.join("vid/d.mkv"), 0);
    w(root.join("doc.txt"), 100);
    w(root.join("uni目录/图片 一.jpg"), 111);
    unixfs::symlink("img/a.jpg", root.join("link.jpg")).unwrap();
    unixfs::symlink("img", root.join("linkdir")).unwrap();
    fs::hard_link(root.join("img/a.jpg"), root.join("vid/hard.jpg")).unwrap();
    UnixListener::bind(root.join("sock")).unwrap();
}

fn full_setup(tag: &str) -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    fs::create_dir_all(&root).unwrap();
    build_tree(&root);
    let db_path = dir.path().join(format!("{tag}.db"));
    (dir, root, db_path)
}

#[test]
fn full_scan_basics() {
    let (_d, root, dbp) = full_setup("basic");
    let mut conn = open(&dbp);
    let r = scan::scan(&mut conn, std::slice::from_ref(&root), &opts(false)).unwrap();
    assert!(!r.cancelled);
    assert_eq!(r.errors, 0, "errors: {:?}", r.error_samples);
    assert_eq!(r.specials, 1); // unix socket
    assert_eq!(r.files, 8);

    assert_eq!(one_i64(&conn, "SELECT COUNT(*) FROM files"), 8);
    // socket 不入库、特殊文件计数
    // 符号链接文件保留 1 行(link.jpg),目录链接不入 dirs
    assert_eq!(one_i64(&conn, "SELECT COUNT(*) FROM files WHERE symt IS NOT NULL"), 1);
    assert_eq!(one_i64(&conn, "SELECT COUNT(*) FROM dirs WHERE name = CAST(x'6c696e6b646972' AS BLOB)"), 0);
    // 隐藏文件默认排除
    assert_eq!(one_i64(&conn, "SELECT COUNT(*) FROM files WHERE name LIKE '%hidden%'"), 0);
    // 硬链接 nlink=2
    assert_eq!(one_i64(&conn, "SELECT COUNT(*) FROM files WHERE nlink = 2"), 2);
    // 扩展名大小写归一
    assert_eq!(one_i64(&conn, "SELECT COUNT(*) FROM files WHERE kind = 'image'"), 5);
    assert_eq!(one_i64(&conn, "SELECT COUNT(*) FROM files WHERE kind = 'video'"), 2);
    assert_eq!(one_i64(&conn, "SELECT COUNT(*) FROM files WHERE kind = 'doc'"), 1);

    // 目录聚合:img 直属 1500,vid 直属 3000
    assert_eq!(
        one_i64(&conn, "SELECT agg_bytes FROM dirs WHERE name = CAST(x'696d67' AS BLOB)"),
        1500
    );
    assert_eq!(
        one_i64(&conn, "SELECT agg_bytes FROM dirs WHERE name = CAST(x'766964' AS BLOB)"),
        3000
    );
    // 空目录有行且聚合为 0
    assert_eq!(
        one_i64(&conn, "SELECT agg_files FROM dirs WHERE name = CAST(x'656d707479' AS BLOB)"),
        0
    );
    // 根目录滚动聚合 = 全库总和(硬链接按行重复计,与 naive 一致)
    let root_agg: i64 =
        conn.query_row("SELECT agg_bytes FROM dirs WHERE root_id > 0 AND parent_id = 0", [], |r| r.get(0))
            .unwrap();
    let sum: i64 = conn.query_row("SELECT SUM(size) FROM files", [], |r| r.get(0)).unwrap();
    assert_eq!(root_agg, sum);
    // 硬链接去重口径 = 总和 - 重复 inode 的多余体积(1000)
    let dedup: i64 = conn
        .query_row(
            "SELECT IFNULL(SUM(s),0) FROM (
               SELECT MIN(size) s FROM files WHERE nlink > 1 GROUP BY dev, ino
               UNION ALL SELECT size FROM files WHERE nlink = 1)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(dedup, sum - 1000);

    // FTS 名称搜索:token a + jpg 只命中 a.jpg
    assert_eq!(
        one_i64(
            &conn,
            "SELECT COUNT(*) FROM filesearch fs JOIN files f ON f.id = fs.rowid WHERE filesearch MATCH '\"a.jpg\"'"
        ),
        1
    );

    // 非 ASCII 文件名原样往返
    let name: Vec<u8> = conn
        .query_row("SELECT name FROM files WHERE size = 111", [], |r| r.get(0))
        .unwrap();
    assert_eq!(String::from_utf8(name).unwrap(), "图片 一.jpg");

    // lower(BLOB) 扩展名过滤:jpg 4 个(a, hard, link, 图片一),PNG 大写 1 个
    assert_eq!(one_i64(&conn, "SELECT COUNT(*) FROM files WHERE lower(name) LIKE '%.jpg'"), 4);
    assert_eq!(one_i64(&conn, "SELECT COUNT(*) FROM files WHERE lower(name) LIKE '%.png'"), 1);

    // 重跑全量:不重复(先删后插)
    drop(conn);
    let conn = rescan(&dbp, &root, false);
    assert_eq!(one_i64(&conn, "SELECT COUNT(*) FROM files"), 8);
    // --under 子树递归计数
    let dir_id = query::resolve_dir(&conn, &root).unwrap();
    let n: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM files WHERE dir_id IN
             (WITH RECURSIVE sub(id) AS (SELECT ?1 UNION ALL SELECT d.id FROM dirs d JOIN sub ON d.parent_id = sub.id)
              SELECT id FROM sub)",
            [dir_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(n, 8);
}

#[test]
fn follow_symlinks_and_cycle() {
    let (_d, root, dbp) = full_setup("follow");
    unixfs::symlink(&root, root.join("loop")).unwrap(); // 指回自身的循环
    let mut conn = open(&dbp);
    let mut o = opts(false);
    o.follow_symlinks = true;
    let r = scan::scan(&mut conn, std::slice::from_ref(&root), &o).unwrap();
    assert_eq!(r.errors, 0, "{:?}", r.error_samples);
    // linkdir -> img 被遍历:a.jpg b.PNG 重复入库;loop 循环被 visited 拦截
    assert_eq!(one_i64(&conn, "SELECT COUNT(*) FROM files"), 10);
    // link.jpg 被跟随:按目标大小入库
    let sz: i64 = conn
        .query_row("SELECT size FROM files WHERE name = CAST(x'6c696e6b2e6a7067' AS BLOB)", [], |r| r.get(0))
        .unwrap();
    assert_eq!(sz, 1000);
}

#[test]
fn cancel_stops_early() {
    let (_d, root, dbp) = full_setup("cancel");
    let mut conn = open(&dbp);
    let o = opts(false);
    o.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
    let r = scan::scan(&mut conn, &[root], &o).unwrap();
    assert!(r.cancelled);
    assert_eq!(r.files, 0);
}

#[test]
fn incremental_add_delete_prune() {
    let (_d, root, dbp) = full_setup("incr");
    let mut conn = rescan(&dbp, &root, false);
    drop(conn);

    // 新增文件:目录 mtime(ns 精度)即变,无需等待
    fs::write(root.join("vid/new.mov"), vec![b'y'; 300]).unwrap();
    conn = rescan(&dbp, &root, true);
    assert_eq!(one_i64(&conn, "SELECT COUNT(*) FROM files"), 9);
    assert_eq!(
        one_i64(&conn, "SELECT agg_bytes FROM dirs WHERE name = CAST(x'766964' AS BLOB)"),
        3300
    );
    // 未变动目录的行必须还在(gen 被确认,不被剪枝)
    assert_eq!(one_i64(&conn, "SELECT COUNT(*) FROM dirs WHERE name = CAST(x'696d67' AS BLOB)"), 1);

    // 删除单文件
    fs::remove_file(root.join("img/b.PNG")).unwrap();
    drop(conn);
    conn = rescan(&dbp, &root, true);
    assert_eq!(one_i64(&conn, "SELECT COUNT(*) FROM files"), 8);
    assert_eq!(
        one_i64(&conn, "SELECT agg_bytes FROM dirs WHERE name = CAST(x'696d67' AS BLOB)"),
        1000
    );

    // 删除整个目录:目录行被剪枝,其文件成孤儿一并删除(FTS 由触发器跟进)
    fs::remove_dir_all(root.join("uni目录")).unwrap();
    drop(conn);
    conn = rescan(&dbp, &root, true);
    assert_eq!(one_i64(&conn, "SELECT COUNT(*) FROM files"), 7);
    assert_eq!(one_i64(&conn, "SELECT COUNT(*) FROM dirs WHERE root_id > 0 AND path LIKE '%uni%'"), 0);
    assert_eq!(one_i64(&conn, "SELECT COUNT(*) FROM files WHERE dir_id NOT IN (SELECT id FROM dirs)"), 0);
    assert_eq!(one_i64(&conn, "SELECT COUNT(*) FROM filesearch WHERE rowid NOT IN (SELECT id FROM files)"), 0);

    // 无变化的增量:全部目录跳过,结果不变
    drop(conn);
    conn = rescan(&dbp, &root, true);
    assert_eq!(one_i64(&conn, "SELECT COUNT(*) FROM files"), 7);
}

#[test]
fn deep_detects_inplace_modification() {
    let (_d, root, dbp) = full_setup("deep");
    let mut conn = rescan(&dbp, &root, false);

    // 就地改写内容(改 size 不改目录 mtime):默认增量对这种变化失明。
    fs::write(root.join("img/b.PNG"), vec![b'z'; 700]).unwrap();
    let mut o = opts(true);
    let r = scan::scan(&mut conn, std::slice::from_ref(&root), &o).unwrap();
    assert_eq!(r.errors, 0, "{:?}", r.error_samples);
    let sz: i64 = conn
        .query_row("SELECT size FROM files WHERE name = CAST(x'622e504e47' AS BLOB)", [], |r| r.get(0))
        .unwrap();
    assert_eq!(sz, 500); // img 目录未 walked → 保留旧记录

    // --deep:全部文件重新 lstat,立即看到新大小
    o.deep = true;
    let r = scan::scan(&mut conn, std::slice::from_ref(&root), &o).unwrap();
    assert_eq!(r.errors, 0, "{:?}", r.error_samples);
    let sz: i64 = conn
        .query_row("SELECT size FROM files WHERE name = CAST(x'622e504e47' AS BLOB)", [], |r| r.get(0))
        .unwrap();
    assert_eq!(sz, 700);
}

#[test]
fn protected_paths_rejected() {
    use picdu::cli;
    assert!(cli::check_protected(&[PathBuf::from("/usr")], false).is_err());
    assert!(cli::check_protected(&[PathBuf::from("/")], false).is_err());
    let (_d, root, _) = full_setup("prot");
    assert!(cli::check_protected(std::slice::from_ref(&root), false).is_ok());
    assert!(cli::check_protected(&[PathBuf::from("/usr")], true).is_ok());
}

#[test]
fn remove_root_cleans_index_only() {
    let (_d, root, dbp) = full_setup("rmroot");
    let mut conn = open(&dbp);
    scan::scan(&mut conn, std::slice::from_ref(&root), &opts(false)).unwrap();
    let rid: i64 = conn.query_row("SELECT id FROM roots", [], |r| r.get(0)).unwrap();
    assert!(one_i64(&conn, "SELECT COUNT(*) FROM files") > 0);

    scan::remove_root(&conn, rid).unwrap();
    assert_eq!(one_i64(&conn, "SELECT COUNT(*) FROM roots"), 0);
    assert_eq!(one_i64(&conn, "SELECT COUNT(*) FROM files"), 0);
    // id=0 锚点行(db.rs 固定哨兵)不属于任何扫描根,必须保留
    assert_eq!(one_i64(&conn, "SELECT COUNT(*) FROM dirs WHERE id != 0"), 0);
    // 外部内容 FTS 由触发器联动清零,不留孤儿行
    assert_eq!(one_i64(&conn, "SELECT COUNT(*) FROM filesearch"), 0);
    // 磁盘文件一律不动
    assert!(root.join("img").exists());
    // 同一路径可重新收录
    let r = scan::scan(&mut conn, std::slice::from_ref(&root), &opts(false)).unwrap();
    assert_eq!(r.files, 8);
}

#[test]
fn nested_roots_never_index_twice() {
    let td = tempfile::tempdir().unwrap();
    let db = td.path().join("t.db");
    let home = td.path().join("home");
    std::fs::create_dir_all(home.join("pics")).unwrap();
    std::fs::write(home.join("top.jpg"), b"x").unwrap();
    std::fs::write(home.join("pics/p.jpg"), b"y").unwrap();

    // 先子根后大根:大根收录时删子根索引并入大根,文件不双计。
    let mut conn = rescan(&db, &home.join("pics"), false);
    assert_eq!(one_i64(&conn, "SELECT count(*) FROM roots"), 1);
    let r = scan::scan(&mut conn, &[home.clone()], &opts(false)).unwrap();
    assert!(r.notes.iter().any(|n| n.contains("并入")), "{:?}", r.notes);
    assert_eq!(one_i64(&conn, "SELECT count(*) FROM roots"), 1);
    assert_eq!(one_i64(&conn, "SELECT count(*) FROM files"), 2);

    // 大根存在时再扫其子目录:跳过,不加根、不双计文件。
    let r = scan::scan(&mut conn, &[home.join("pics")], &opts(false)).unwrap();
    assert!(r.notes.iter().any(|n| n.contains("覆盖")), "{:?}", r.notes);
    assert_eq!(one_i64(&conn, "SELECT count(*) FROM roots"), 1);
    assert_eq!(one_i64(&conn, "SELECT count(*) FROM files"), 2);
}

#[test]
fn cancelled_full_scan_never_loses_old_index() {
    // 事故回归测试:全量扫描曾"开场清空该根",用户打开 TUI 看到空列表、
    // 中途退出 → 整个索引被毁。现在全量同走 gen 版本化:取消轮数据无损。
    let (td, root, db) = full_setup("cancelkeep");
    let mut conn = rescan(&db, &root, false);
    let n0 = one_i64(&conn, "SELECT count(*) FROM files");
    assert!(n0 > 0);
    let mut o = opts(false);
    o.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
    let r = scan::scan(&mut conn, &[root], &o).unwrap();
    assert!(r.cancelled);
    assert_eq!(one_i64(&conn, "SELECT count(*) FROM files"), n0);
    assert!(one_i64(&conn, "SELECT count(*) FROM roots") > 0);
    drop(td);
}

#[test]
fn foreign_sqlite_database_is_never_touched() {
    // --db/$PICDU_DB 指错到别人的 SQLite:picdu 必须拒写,
    // 绝不能把同名 files/dirs/roots 当旧索引 DROP 掉。
    let td = tempfile::tempdir().unwrap();
    let p = td.path().join("notes.db");
    {
        let c = rusqlite::Connection::open(&p).unwrap();
        c.execute_batch(
            "CREATE TABLE files(id INTEGER PRIMARY KEY, data TEXT);
             INSERT INTO files(data) VALUES('用户的论文数据');
             CREATE TABLE roots(id INTEGER PRIMARY KEY);
             CREATE TABLE meta(id INTEGER);  -- 巧合重名也不算 picdu 库(无 schema_version 键)
             INSERT INTO meta VALUES(7);",
        )
        .unwrap();
    }
    let mut conn = picdu::db::open(&p).unwrap();
    assert!(picdu::db::init_schema(&mut conn).is_err(), "必须拒绝初始化非 picdu 库");
    drop(conn);
    let c = rusqlite::Connection::open(&p).unwrap();
    let v: String = c.query_row("SELECT data FROM files", [], |r| r.get(0)).unwrap();
    assert_eq!(v, "用户的论文数据");
    assert_eq!(
        c.query_row("SELECT count(*) FROM meta", [], |r| r.get::<_, i64>(0)).unwrap(),
        1
    );
}

#[test]
fn own_stale_schema_version_rebuilds() {
    // 自家旧版索引(meta 在、版本不符)仍可正常推倒重建,guard 不得误伤。
    let td = tempfile::tempdir().unwrap();
    let p = td.path().join("picdu.db");
    {
        let c = rusqlite::Connection::open(&p).unwrap();
        c.execute_batch(
            "CREATE TABLE meta(k TEXT PRIMARY KEY, v TEXT);
             INSERT INTO meta VALUES('schema_version','1');
             CREATE TABLE files(id INTEGER PRIMARY KEY);",
        )
        .unwrap();
    }
    let mut conn = picdu::db::open(&p).unwrap();
    picdu::db::init_schema(&mut conn).unwrap();
    let v: String = conn
        .query_row("SELECT v FROM meta WHERE k='schema_version'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(v, picdu::db::SCHEMA_VERSION.to_string());
}

#[test]
fn scan_lock_blocks_concurrent_instances() {
    let (td, root, db) = full_setup("scanlock");
    let _guard = picdu::scan::acquire_scan_lock(&picdu::db::open(&db).unwrap()).unwrap();
    let mut conn = picdu::db::open(&db).unwrap();
    picdu::db::init_schema(&mut conn).unwrap();
    let opts = opts(false);
    let e = match picdu::scan::scan(&mut conn, &[root.clone()], &opts) {
        Ok(_) => panic!("锁被占用时扫描不应成功"),
        Err(e) => e,
    };
    assert!(e.to_string().contains("另一个 picdu 实例"), "报错应说明锁被占用: {e}");
    drop(_guard);
    // 锁释放后同一库可正常扫描
    let r = picdu::scan::scan(&mut conn, &[root], &opts).unwrap();
    assert!(!r.cancelled);
    drop(td);
}
