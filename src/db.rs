use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension};

pub const SCHEMA_VERSION: i64 = 2;

pub fn open(path: &Path) -> Result<Connection> {
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p).with_context(|| format!("创建目录失败: {}", p.display()))?;
    }
    let conn = Connection::open(path)
        .with_context(|| format!("打开数据库失败: {}", path.display()))?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA synchronous=NORMAL;
         PRAGMA foreign_keys=OFF;
         PRAGMA busy_timeout=4000;",
    )?;
    Ok(conn)
}

/// 建表 + 插入目录锚点行 id=0(扫描根目录都挂在它下面)。
/// 返回 false 表示该 SQLite 构建不支持 FTS5(文件名全文搜索不可用)。
pub fn init_schema(conn: &mut Connection) -> Result<bool> {
    // 索引可以随时安全重建:schema 版本不符直接推倒旧表重建(开发期策略)。
    let want = SCHEMA_VERSION.to_string();
    // meta 表不存在 → ver=None → 走重建分支。任何其他查询错误(锁/损坏)
    // 必须报错传播:绝不能当"无版本"触发 DROP,那会清空整个索引库。
    // sqlite_master 是系统表,自身永不存在"no such table"错误,NoRows 唯一
    // 对应"meta 确实不存在"。
    let has_meta = conn
        .query_row("SELECT 1 FROM sqlite_master WHERE type='table' AND name='meta'", [], |_| Ok(true))
        .optional()?
        .is_some();
    let ver: Option<String> = if has_meta {
        conn.query_row("SELECT v FROM meta WHERE k='schema_version'", [], |r| r.get(0))
            .optional()?
    } else {
        None
    };
    // BEGIN IMMEDIATE:先拿写锁再动 schema。若用默认 deferred,本连接先读
    // meta 再写会走"读事务升写锁",WAL 下与其他 writer 冲突时 busy_timeout
    // 不等待、直接 database is locked —— 扫描进行中启动 CLI/TUI 就会随机失败。
    conn.busy_timeout(std::time::Duration::from_secs(30))?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if ver.as_deref() != Some(want.as_str()) {
        // DROP 只允许针对 picdu 自己的旧索引。"没有 meta" 不等于"picdu 旧库":
        // --db/$PICDU_DB 指错到别人的 SQLite(notes.db、应用库)时,
        // 里面的 files/dirs/roots 是用户数据,DROP 即毁数据。
        // 判据取"meta 表不存在"(picdu 第一版就有 meta;meta 在而版本行缺 =
        // 自家崩溃中间态,可安全重建):库里有其他对象一律拒写。
        if ver.is_none() {
            let has_meta_tx = tx
                .query_row(
                    "SELECT 1 FROM sqlite_master WHERE type='table' AND name='meta'",
                    [],
                    |_| Ok(true),
                )
                .optional()?
                .is_some();
            let foreign: i64 = tx.query_row(
                "SELECT count(*) FROM sqlite_master
                 WHERE type IN ('table','view','trigger','index')
                   AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\'",
                [],
                |r| r.get(0),
            )?;
            if !has_meta_tx && foreign > 0 {
                anyhow::bail!(
                    "目标 SQLite 不是 picdu 索引却含既有表,已拒绝写入(不会动你的数据)。\
                     请用 --db 或 $PICDU_DB 指定一个新文件,或 `picdu db` 查看默认索引路径"
                );
            }
        }
        tx.execute_batch(
            "DROP TABLE IF EXISTS filesearch;
             DROP TRIGGER IF EXISTS files_ai;
             DROP TRIGGER IF EXISTS files_ad;
             DROP TRIGGER IF EXISTS files_au;
             DROP TABLE IF EXISTS files;
             DROP TABLE IF EXISTS dirs;
             DROP TABLE IF EXISTS roots;",
        )?;
    }
    tx.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS meta(k TEXT PRIMARY KEY, v TEXT) WITHOUT ROWID;

        CREATE TABLE IF NOT EXISTS roots(
          id        INTEGER PRIMARY KEY,
          path      TEXT NOT NULL UNIQUE,
          gen       INTEGER NOT NULL DEFAULT 1,
          last_scan INTEGER NOT NULL DEFAULT 0
        ) STRICT;

        -- 目录树。id=0 为锚点行,扫描根是 parent_id=0 的普通行。
        -- 非根行 path 存绝对路径(字节),供展示与路径定位。
        CREATE TABLE IF NOT EXISTS dirs(
          id        INTEGER PRIMARY KEY,
          root_id   INTEGER NOT NULL,
          parent_id INTEGER,
          name      BLOB NOT NULL,
          path      BLOB NOT NULL,
          mtime     INTEGER NOT NULL DEFAULT 0,  -- 纳秒,增量跳过判断用
          gen       INTEGER NOT NULL DEFAULT 0,
          walked    INTEGER NOT NULL DEFAULT 0,  -- 本轮是否重新处理过其直属文件
          agg_files INTEGER NOT NULL DEFAULT 0,
          agg_bytes INTEGER NOT NULL DEFAULT 0,
          UNIQUE(parent_id, name)
        ) STRICT;
        CREATE INDEX IF NOT EXISTS dirs_root   ON dirs(root_id);
        CREATE INDEX IF NOT EXISTS dirs_parent ON dirs(parent_id);
        CREATE INDEX IF NOT EXISTS dirs_path   ON dirs(path);

        CREATE TABLE IF NOT EXISTS files(
          id     INTEGER PRIMARY KEY,
          root_id INTEGER NOT NULL,
          dir_id  INTEGER NOT NULL,
          name    BLOB NOT NULL,
          size    INTEGER NOT NULL,
          mtime   INTEGER NOT NULL,
          dev     INTEGER NOT NULL,
          ino     INTEGER NOT NULL,
          nlink   INTEGER NOT NULL,
          kind    TEXT NOT NULL,
          symt    BLOB,
          gen     INTEGER NOT NULL DEFAULT 0,
          UNIQUE(dir_id, name)
        ) STRICT;
        CREATE INDEX IF NOT EXISTS files_dir   ON files(dir_id);
        CREATE INDEX IF NOT EXISTS files_root  ON files(root_id);
        CREATE INDEX IF NOT EXISTS files_size  ON files(size);
        CREATE INDEX IF NOT EXISTS files_mtime ON files(mtime);
        CREATE INDEX IF NOT EXISTS files_kind  ON files(kind);

        -- 第四阶段(moves/undo)使用;本阶段仅建表。
        CREATE TABLE IF NOT EXISTS oplog(
          id    INTEGER PRIMARY KEY,
          ts    INTEGER NOT NULL,
          op    TEXT NOT NULL,
          src   TEXT NOT NULL,
          dst   TEXT,
          state TEXT NOT NULL
        ) STRICT;
        "#,
    )?;
    // 目录锚点行
    tx.execute(
        "INSERT INTO dirs(id, root_id, parent_id, name, path, mtime, gen, agg_files, agg_bytes)
         VALUES (0, 0, NULL, x'', x'', 0, 0, 0, 0) ON CONFLICT(id) DO NOTHING",
        [],
    )?;
    // 外部内容 FTS5 + 触发器:files 行的一切增删(含 INSERT OR REPLACE、剪枝)
    // 自动同步全文索引,不产生孤儿行。构建失败 = 此 SQLite 无 FTS5。
    let fts_ok = match tx.execute_batch(
        "CREATE VIRTUAL TABLE IF NOT EXISTS filesearch
           USING fts5(name, content='files', content_rowid='id', tokenize='unicode61');
         CREATE TRIGGER IF NOT EXISTS files_ai AFTER INSERT ON files BEGIN
           INSERT INTO filesearch(rowid, name) VALUES (new.id, new.name);
         END;
         CREATE TRIGGER IF NOT EXISTS files_ad AFTER DELETE ON files BEGIN
           INSERT INTO filesearch(filesearch, rowid, name) VALUES('delete', old.id, old.name);
         END;
         CREATE TRIGGER IF NOT EXISTS files_au AFTER UPDATE OF name ON files BEGIN
           INSERT INTO filesearch(filesearch, rowid, name) VALUES('delete', old.id, old.name);
           INSERT INTO filesearch(rowid, name) VALUES (new.id, new.name);
         END;",
    ) {
        Ok(()) => true,
        Err(_) => false,
    };
    tx.execute(
        "INSERT INTO meta(k, v) VALUES('schema_version', ?1)
         ON CONFLICT(k) DO UPDATE SET v = excluded.v",
        [SCHEMA_VERSION.to_string()],
    )?;
    tx.commit()?;
    Ok(fts_ok)
}

pub fn fts_enabled(conn: &Connection) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type='table' AND name='filesearch'",
        [],
        |_| Ok(()),
    )
    .is_ok()
}
