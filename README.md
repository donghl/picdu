# picdu

像 [ncdu](https://github.com/fish-shell/ncdu) 一样轻快的媒体文件**扫描 / 浏览 / 整理**工具。
百万级文件分钟级建索引,之后浏览、筛选、排序、搜索都是毫秒级——而文件永远留在原地。

Rust 编写,单个静态二进制,无 daemon、无账号、无联网、无 GUI 依赖。
索引就是一个 SQLite 文件:删掉随时重建,不产生任何不可逆状态。

## 三条铁律

产品边界,代码层面强制,不是口号:

1. **扫描与分析严格分离。** 扫描只做 readdir + lstat(纯元数据),不解码图片/视频、
   不算哈希、不生成缩略图——几十万文件靠 I/O 就能建完索引。分析(哈希、相似、损坏、
   EXIF、缩略图)永远是独立阶段,且只能由用户显式触发。
2. **程序永远不擅动文件。** 扫描与分析代码里不存在删除/移动文件的 API。未来的整理
   功能固定为:预览变更 → 用户确认 → 执行 → 记录 oplog → 可撤销。`root rm` 之类
   命令也只删索引行,绝不碰磁盘。
3. **不是照片管理平台。** 不做 PhotoPrism 式的全家桶。SQLite 索引、(规划中的)缩略图
   都只是缓存;没有数据库、没有 Web 服务、没有账号体系。核心价值只有三个:
   快速发现媒体文件、直观浏览媒体文件、自由整理媒体文件。

## 快速上手

```sh
cargo build --release            # 构建,二进制在 target/release/picdu
# 或从源安装: cargo install --path .

cd ~/Pictures && picdu           # 在当前目录打开 TUI
picdu /volume1/photo             # 或直接指定目录
```

- 目录已被某个**扫描根**覆盖 → TUI 立即落位到该目录并显示文件,**不扫描**
  (索引全局持久,进子目录、换目录永远不用重扫)。
- 目录从未被收录 → 先做一次前台首次扫描(带进度),再打开浏览。
- 除此之外,任何启动路径都不会对索引做写操作。

索引数据库默认在平台状态目录(macOS `~/Library/Application Support/picdu/picdu.db`,
Linux `~/.local/share/picdu/picdu.db`),`picdu db` 查看,`--db <路径>` 或
`$PICDU_DB` 覆盖——可以按卷/按用途维护多个完全独立的库。

## TUI(ncdu 风格)

左树右列表双栏,树栏显示每个子树的文件数与容量;列表由 SQL 分页驱动,
百万文件的目录也只按屏幕行数取数据,内存占用与库大小无关。扫描可在浏览时
后台进行,统计与列表实时刷新。

| 键 | 作用 |
|---|---|
| `j` `k` `↑` `↓` | 移动光标 |
| `d` `u` `PgUp` `PgDn` | 半页滚动(鼠标滚轮同样有效) |
| `g` `G` `Home` `End` | 跳到顶 / 底 |
| `Tab` | 树栏 ↔ 列表栏切换 |
| `l` `→` `Enter` | 展开进入目录 |
| `h` `←` | 收起 / 回上级(`..` 行同款) |
| `/` | 文件名搜索(FTS5 全文,退化为 LIKE 子串) |
| `f` | 类型筛选:media(默认)/ image / video / audio / archive / doc / all |
| `s` / `S` | 升/降序 / 切换排序列(size/mtime/name/kind) |
| `r` / `a` / `c` | 增量扫描(仅当前目录所属根)/ 全部根全量 / 取消扫描 |
| `X` | 删除光标所在扫描根(**只删索引,不动文件**) |
| `?` | 完整键位说明 |
| `q` / `Esc` | 退出(搜索框内为返回) |

## CLI

```sh
picdu scan <目录>... [选项]      # 建索引(可多路径)
picdu stats                      # 全库统计:类型/容量/最大目录
picdu ls <目录> [筛选]           # 列文件:排序/筛选/搜索,SQL 分页
picdu top -n 30                  # 全库最大文件
picdu root ls                    # 查看扫描根;root rm <路径> 只删索引
picdu db                         # 索引数据库路径
picdu tui [目录]                 # 与裸 picdu 相同的浏览入口
```

`scan` 选项:

| 选项 | 说明 |
|---|---|
| `-j, --jobs <N>` | 扫描线程数(默认按 CPU 自适应,2..16) |
| `--incremental` | 增量:目录 mtime 未变则整棵子树跳过 lstat |
| `--deep` | 配合增量:仍重新 lstat 全部文件,捕获就地修改 |
| `--follow-symlinks` | 跟随符号链接(默认不跟随;目录循环自动识别) |
| `--include-hidden` | 收录隐藏文件/目录(以 `.` 开头) |
| `--exclude <名>` | 按名称排除目录层级,可多次;`@eaDir` 默认已排除 |
| `--no-fts` | 不建文件名 FTS5 全文索引 |
| `--force` | 允许扫描系统保护路径 |

`ls` 筛选:`--under`(递归子树)、`--kind`、`--ext jpg,heic`、
`--min-size 5M`、`--max-size 1G`、`--after/--before 2024-01-31`、
`--grep vacation`、`--sort size|mtime|name|kind --desc`、`-n/--offset` 翻页。

示例——找出照片库子树里 2024 年的大图:

```sh
picdu ls ~/Pictures --under --kind image --min-size 5M --after 2024-01-01 -n 20
```

## 设计

### 分阶段流水线

```
扫描(readdir+lstat,默认) → 元数据(EXIF/时长,按需) → 分析(哈希/相似/损坏,按需)
```

各阶段独立、可中断、可恢复,状态记录在 SQLite 里(而非内存),互不阻塞。
当前已实现第一阶段;后续阶段只会向 `files` 表补充派生列,不会拖慢扫描。

### 扫描引擎

- 每根一个生产者遍历目录树,工作队列 + 工作线程池并行 readdir/lstat,
  事件经 crossbeam-channel 汇聚到**单 writer 线程**批量事务写库
  (一次数千行,SQLite 顺序写吃满 I/O)。
- **版本化写入**:每轮扫描分配 `gen` 号,所有行带 `gen` 落库;
  **成功完成**后才剪掉该根 `gen` 落后的旧行。中途取消、Ctrl-C、退出——
  旧索引完好无损(曾有版本开场清空,用户"打开看一眼就走"直接毁库,
  该事故与修复记录在 [docs/LOG.md](docs/LOG.md))。
- **增量原理**:`dirs.mtime` 未变的目录整体跳过其下所有文件的 lstat;
  结构照常遍历,新增/删除秒级发现。目录被写(包括孙子层增删导致的
  父链 mtime 更新)会触发该层重新 lstat。
- 聚合计数(`agg_files/agg_bytes`)每轮重算于被触达的目录,
  扫描进行中显示的是旧聚合——不清零,列表与统计全程可用。

### 扫描根不变量:互不嵌套

一个文件的索引只属于一个根。新扫描路径已被现有根覆盖 → 跳过并说明;
新根吞掉既有子根 → 子根索引自动并入新根(只删索引行,文件不动)。
同一文件永远不会被两个根双计,容量统计不失真。

### 文件系统细节

- 硬链接:记录 `dev+ino+nlink`,`stats` 给出按 inode 去重后的真实占用;
- 符号链接:默认不跟随,文件行记录链接目标(`symt`);
  `--follow-symlinks` 时自动识别目录循环;
- 保护路径(`/`, `/System`, `/usr`, `/bin`, `/etc`, `/var`, `/dev`,
  `/proc`, `/sys`, `/private`, `/Volumes`)默认拒绝扫描,需 `--force`;
- 群晖 `@eaDir` 缩略图目录默认排除,免得统计翻倍;
- 非法 UTF-8 文件名按原始字节存取,不丢不炸。

### 数据库

单文件 SQLite(WAL),`sqlite3` 直接可查:

| 表 | 内容 |
|---|---|
| `roots` | 扫描根:path、gen、last_scan |
| `dirs` | 目录树:name/path(BLOB 原始字节)、mtime、gen、聚合计数;索引 root/parent/**path** |
| `files` | 文件行:size、mtime、dev/ino/nlink、kind、symt、gen;索引 dir/size/mtime/kind |
| `filesearch` | FTS5 外部内容表,触发器与 `files` 严格同步(含 REPLACE/剪枝) |
| `oplog` | 第四阶段整理/撤销的操作日志(当前仅建表) |

文件名、目录名存原始 OS 字节,查询边界用 SQL 分页,任何命令都不会把
全库装进内存。

## 性能(实测)

| 场景 | 机器 | 数据量 | 用时 |
|---|---|---|---|
| 全量扫描 | Apple Silicon mac, APFS | 个人 home 目录 约 164 万文件 / 154 GiB | 136 s(约 1.2 万文件/秒) |
| 增量扫描(无变化) | 同上 | 同一根 | 32.5 s |
| 增量扫描 | 群晖 DSM x86_64 | /volume2 91 万文件 / 6.1 TiB 卷 | 29.4 s |
| 增量扫描 | 同上 | 2.8 万目录 + 14.5 万文件根 | 9.2 s |
| 合成基准 | `scripts/bench-scan.sh 200000` | 20 万文件树,全量+增量 | 秒级 |

TUI 交互(进目录、排序、筛选、搜索)全部走索引 + `LIMIT` 分页,
与库的规模无关,恒在毫秒级。

## 跨平台与 NAS 部署

- **macOS** (ARM64/x86_64)、**Linux** (glibc/musl):`cargo build --release` 即可。
- **群晖等 NAS** 推荐静态 musl 构建(单文件、零运行时依赖)。无 Docker/zig 的
  macOS 交叉编译要点(已验证,完整步骤见工程记录):

  ```sh
  rustup target add x86_64-unknown-linux-musl
  # musl 头文件解到 sysroot(供 cc 交叉编译 SQLite),rust-lld 链接,clang 交叉 C:
  RUSTFLAGS="-C target-feature=+crt-static" \
  CC_x86_64_unknown_linux_musl=clang \
  CFLAGS_x86_64_unknown_linux_musl="--target=x86_64-unknown-linux-musl --sysroot=$SR -isystem $SR/usr/include" \
  CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=$(rustc --print sysroot)/lib/rustlib/$(rustc -vV | sed -n 's|host: ||p')/bin/rust-lld \
  cargo build --release --target x86_64-unknown-linux-musl
  ```

- DSM 部署:`scp -O`(DSM 禁用 sftp 子系统,普通 scp 会被断);装到 `~/bin`
  (DSM 不给 sudo);TUI 需要真实终端,只能在交互式 ssh 里运行。
- ARM NAS(aarch64/armv7):同套路换 target;32 位 armv7 建议直接在 NAS 上
  或容器里构建。

## 路线图

| 里程碑 | 内容 | 状态 |
|---|---|---|
| M0/M1 | 扫描引擎 + SQLite 索引 + stats/ls/top | ✅ |
| M2 | ncdu 风格 TUI:浏览/排序/筛选/搜索/扫描管理/根管理 | ✅ |
| M3 | 缩略图、EXIF/视频元数据、时间线浏览 | 计划 |
| M4 | 手动选择整理:预览 → 确认 → 执行 → 撤销(oplog 表已就绪) | 计划 |
| M5 | 重复/相似图片/视频/损坏检测(结果只读,永不自动删) | 计划 |

架构与性能预算详见 [docs/PLAN.md](docs/PLAN.md),事故复盘与决策记录见
[docs/LOG.md](docs/LOG.md)。

## 开发

```sh
cargo test              # 单元 + 集成测试(扫描/增量/取消/嵌套/硬链接/保护路径)
scripts/bench-scan.sh 200000
```

依赖全部 MIT/Apache-2.0:`clap`、`ratatui`、`crossterm`、`rusqlite`(bundled
SQLite)、`crossbeam-channel`、`chrono`、`directories`、`ctrlc`、`anyhow`。
