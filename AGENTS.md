# AGENTS.md — 开发者与 AI 代理工作指南

改代码前必读。本文件记录项目结构、不变量、开发命令与踩过的坑;
用户文档在 README.md,架构设计与性能预算在 docs/PLAN.md。
工程日志(事故复盘、决策记录)在本地 docs/LOG.md——已被 gitignore,属个人记录,不入库。

## 项目结构

```
src/
  main.rs      入口,无逻辑
  cli.rs       clap 定义 + 各子命令(纯查询/管理,不含扫描线程逻辑)
  scan.rs      扫描引擎:遍历 + lstat + writer 线程 + 聚合 + 剪枝(finalize)
  db.rs        连接配置、schema 初始化、meta/FTS 探测
  model.rs     Kind 分类、字节/时间格式化、epoch_ns 等纯函数
  query.rs     ls/top/stats 的 SQL 构造(全部参数化,全部 LIMIT 分页)
  tui/mod.rs   App 状态机 + 事件循环 + 扫描编排(start_scan/finalize)
  tui/ui.rs    纯渲染函数(双栏、状态栏、帮助面板),无状态修改
tests/
  integration.rs  端到端:扫描/增量/取消/嵌套根/硬链接/保护路径
scripts/bench-scan.sh  合成 N 文件树,全量+增量计时
```

## 铁律(代码层面强制,评审必查)

1. **扫描路径不读文件内容**:scan.rs 只允许 readdir/lstat。禁止在扫描中
   解码、哈希、读缩略图。分析功能只能作为独立命令/阶段,写 files 的派生列。
2. **永不擅动文件**:src/ 中禁止出现删除、移动、重命名磁盘文件的代码路径。
   `root rm` 等只操作 SQLite。M4 整理功能必须先实现 oplog 预览+确认+撤销,
   且默认 dry-run。
3. **无全局内存驻留**:任何命令/查询不得把全库装进内存。TUI 列表、ls、top
   一律 SQL 分页;扫描内存里只允许目录 intern map 与队列,不允许文件全表。
4. **禁止同步长等待**:本进程不做轮询、不做 `sleep` 等待外部状态;
   进度经 channel 事件推送。

## 必须维护的不变量

- **扫描根互不嵌套**:scan.rs 根循环里,新路径被现有根覆盖 → 跳过;
  新根覆盖子根 → 删子根索引并入(顺序:先扫新根成功,再删子根,中途不丢数据)。
  改动这段逻辑必须保持 `full_scan_basics`、`nested_roots_never_index_twice` 通过。
- **版本化写入**:一切扫描写入带 `gen`;只有 `finalize` 成功轮才剪
  `gen < sgen` 旧行。取消轮禁止 DELETE/剪枝。禁止恢复任何形式的"开场清空"
  (历史上毁过 164 万条索引,本地日志 2026-11-30 有完整复盘)。
- **id 复用**:dir 必须复用既有 id(UPSERT `ON CONFLICT(id)`);换 id 会撞
  `UNIQUE(parent_id,name)`。全量与增量都预载 dir_map。
- **启动零副作用**:`picdu [dir]` 已被根覆盖时不得写库、不得起扫描线程;
  只有未覆盖目录的前台首次扫描是允许的例外。
- **保护路径**:PROTECTED 列表(cli.rs)默认拒扫;`@eaDir` 在 DEFAULT_EXCLUDES。
- **字节安全**:文件名以 OS 原始字节存取(BLOB / as_bytes / OsStrExt),
  禁止 any non-UTF-8 lossy。
- **外部库拒写**:init_schema 仅在"meta 表存在"时才允许 DROP 重建;
  无 meta 且库中有其他对象必须报错返回(防 `--db` 指错毁别人的数据,
  测试 `foreign_sqlite_database_is_never_touched`)。
- **单扫描锁**:scan/scan_with 起手 `acquire_scan_lock`(flock `<db>.lock`,
  LOCK_NB);新扫描入口必须走这两个函数,不得绕锁直调 scan_inner。
- **破坏性管理命令须确认**:`root rm` 交互 y/N,非 tty 必须 `--yes`;
  TUI 删除走 pending_del 二段确认。新增此类命令照此模式。

## 开发命令

```sh
cargo test                        # 单元 + 集成,提交前必须全绿
cargo check                       # 静态门槛
cargo build --release
scripts/bench-scan.sh 200000      # 合成树基准(全量+增量计时)
```

TUI 验证用 tmux 起真终端截图/取屏:

```sh
tmux new-session -d -s t -x 140 -y 30 -c ~/Pictures "target/release/picdu"
sleep 2 && tmux capture-pane -t t -p && tmux kill-session -t t
```

## 交叉编译(macOS → Linux NAS,无 Docker/zig)

musl 静态单二进制:rust-std 自带 crt + rust-lld 链接,cc 交叉编译 SQLite
只需 musl 头文件(Alpine apk 解到 sysroot):

```sh
rustup target add x86_64-unknown-linux-musl
SR=$HOME/.local/musl-sysroot   # 解包 musl-dev apk 得到 usr/include
TC=$(rustc --print sysroot)
RUSTFLAGS="-C target-feature=+crt-static" \
CC_x86_64_unknown_linux_musl=clang \
CFLAGS_x86_64_unknown_linux_musl="--target=x86_64-unknown-linux-musl --sysroot=$SR -isystem $SR/usr/include" \
CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=$TC/lib/rustlib/$(rustc -vV | sed -n 's|host: ||p')/bin/rust-lld \
cargo build --release --target x86_64-unknown-linux-musl
```

DSM 部署:`scp -O`(禁用 sftp 子系统,普通 scp 断连),装 `~/bin`(无 sudo),
TUI 需交互式 ssh(无 PTY 会报终端初始化失败,属正常)。

## 约定

- 注释与用户可见文案用中文;提交信息中文,`type: 摘要` 格式
  (`fix(scan):`、`feat(tui):`、`docs:`)。
- 当天重要工作(尤其事故与决策)追加到本地工程日志 docs/LOG.md
  (gitignored,不入库),含根因链与验证数据。
- schema 变更必须向后兼容或加迁移,老索引直接可用是既有承诺
  (gen/dir_map 系列改动都遵守了这一点)。
- **敏感信息单一事实源 = 本地 `.env`(gitignored,模板 `.env.example` 入库)**:
  主机名/端口/账号等值只写 `.env`,可入库脚本一律 source 后引用变量,
  文档与提交内容只写占位符。部署走 `scripts/deploy-nas.sh`,不手敲命令。
- **推送前强制扫描(血泪教训)**:公开仓库的任何 push 之前必须跑
  `scripts/pre-push-scan.sh` 并清零——它自动把 `.env` 全部 `PICDU_*`
  变量值作为禁入模式扫全历史(公开身份用 `PICDU_SCAN_ALLOW` 豁免)。
  敏感信息一经 push 就当已泄露处理(缓存/爬虫不可回收)。
- 依赖保持最小且全 MIT/Apache-2.0;新增依赖需在 PR 说明理由。
- SQLite 交互:WAL + busy_timeout;UI 主线程用短 busy_timeout(100ms)
  遇锁跳过本轮刷新,扫描 writer 用长超时;schema 初始化用 BEGIN IMMEDIATE。
- **推送前强制扫描(血泪教训)**:公开仓库的任何 push 之前必须跑
  `scripts/pre-push-scan.sh`,对全部提交重写后的历史检索主机名/IP/端口/
  账号/邮箱/绝对家目录模式并清零;日志与文档写作时同样先过这份模式表。
  敏感信息一经 push 就当已泄露处理(缓存/爬虫不可回收)。
