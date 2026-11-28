# Picdu 技术方案与实施计划

> 定位：像 ncdu 一样轻快的媒体文件扫描/浏览/整理工具。不是照片管理平台，不做 AI 自动分类，不代替用户做任何删除/移动决定。

## 0. 三条原则如何落实到架构

| 原则 | 架构落实 |
|---|---|
| 扫描与分析分离 | 三段流水线：scan 只 readdir+lstat，不读文件内容；分析（哈希/缩略图/探测）是用户显式触发的独立队列，按 SQLite 中的状态列惰性领取任务，可中断、可续跑 |
| 算法不擅动文件 | 检测与分析全部产出"只读结果视图"；唯一的写路径是 `ops` 模块：显式选择 → 预览 diff → 确认执行 → journal 记录 → 可撤销。扫描与分析代码没有删除/移动文件的 API |
| 不做 PhotoPrism | 文件永远留在原地，SQLite 只是索引不是资产库；无相册/标签/人脸/daemon/网络服务。缩略图是缓存，删掉不损失任何数据 |

## 1. 总体架构

单 crate（`picdu`），模块分层，边界清晰；等痛点出现（编译时长、测试隔离）再拆 workspace。

```
picdu/
  src/
    main.rs          # clap 子命令入口
    scan/            # 并行目录遍历、分类、symlink/硬链接识别
    index/           # rusqlite schema、迁移、查询构造器（所有视图的唯一数据源）
    analyze/         # 第五阶段：dup/phash/probe 工作池（只写状态与结果列）
    ops/             # 移动/复制/重命名、冲突策略、journal、undo
    media/           # 按需缩略图、EXIF/视频元数据、魔数校验
    tui/             # ratatui：tree / list / grid / results / ops 视图
  tests/             # 集成测试（临时目录构造文件树）
  benches/           # 扫描吞吐基准
```

```mermaid
graph LR
  A[scan 阶段<br/>readdir+lstat 多线程] -->|批量事务| DB[(SQLite WAL<br/>files/dirs/roots)]
  B[TUI / CLI 浏览] -->|分页查询| DB
  U[用户显式触发] --> Q[analyze 队列<br/>h1/h2/phash/probe 状态列]
  Q -->|仅写状态列| DB
  DB --> R[只读结果视图<br/>dup/sim/broken]
  R -->|用户选择| O[ops: 预览→确认→执行→journal]
  O -->|undo| O
```

关键点：SQLite 既是索引也是任务队列。`files` 表上的 `h1/h2/phash/probe` 等列 `NULL = 未分析`，分析 worker `SELECT ... WHERE h1 IS NULL LIMIT n` 惰性领取。扫描期间 TUI 可直接挂上 WAL 读连接浏览已入库的部分——这就是"边扫边看、ncdu 般轻快"的实现基础。

## 2. 扫描引擎（性能核心）

- 并行遍历：`jwalk`（contents_sort=false）或自研 work-stealing 栈 + `crossbeam-channel`。线程数 = min(4×CPU, 磁盘并发度)，NAS 慢盘上默认 8。
- 每文件成本：一次 lstat。不读内容、不算哈希、不解码、不看魔数。类型分类默认按扩展名（`mime_guess` 表），魔数校验只作为分析阶段的显式操作。
- 入库：单 writer 线程，5000 行/事务，WAL + `synchronous=NORMAL`。路径按目录 intern（`dirs` 表），`files` 行只存 dir_id + 文件名 blob，50 万行 DB 约 40–60 MB。
- 链接语义：
  - symlink 默认不跟随，记录 `symt`（目标）与 `type=symlink`，TUI 可开关"跟随 symlink"；
  - 硬链接按 (dev, ino) 识别，容量只计一次，TUI 打 `xN` 标记；
  - fifo/socket/device 一律排除；默认跳过隐藏目录和系统目录（`/System`、`/proc`、`.Trash` 等），策略同 ncdu 但可覆盖。
- 增量扫描(已实现,`--incremental`):目录 mtime 只在**直属子项**增删改名时变化,"未变目录跳过整棵子树"会漏深层变更,因此增量模式始终遍历完整目录结构(readdir 是遍历成本下界),只对 mtime(**纳秒**精度)未变的目录跳过文件的 lstat/入库(`dirs.walked` 标记)。剪枝:本轮消失的目录连行删除,其直属文件按孤儿清除;未 walked 目录的文件行豁免。就地改写文件不改目录 mtime,默认增量对这种变化失明——`--deep` 强制重新 lstat 全部文件。FTS 用外部内容表 + 触发器,files 行的一切增删自动同步索引,无孤儿。
- 进度/取消：每目录完成事件走 channel，TUI 显示速率与剩余估计；`Ctrl-C` 优雅停止，扫描断点即数据库本身，天然可续。

性能预算（本地 NVMe 实测前假设，M1 建立基准）：

| 指标 | 目标 | M1 实测(20 万文件,APFS NVMe,0 字节) |
|---|---|---|
| 50 万文件 warm cache 扫描 | ≤ 60 s | 20 万 warm 33 s(重扫含 20 万旧行+FTS 重建);冷缓存首扫 11.3 s(17.7k 文件/秒) |
| 50 万文件 cold（元数据冷） | ≤ 4 min，不读文件内容故瓶颈只在元数据 I/O | — |
| 扫描峰值内存 | < 150 MB（O(线程+批次)，与文件数无关） | 38 MB;增量 9.7 MB |
| 任意筛选/排序响应 | < 50 ms（SQL 分页 + 索引，绝不整表载入） | — |
| 增量:无变化 / 单目录变更 | — | 0.22 s(仅 readdir)/ 0.33 s(仅重扫 1001 文件) |

## 3. 数据库 schema（SQLite, WAL）

```sql
roots(id, path UNIQUE, last_scan, gen)
dirs (id, root_id, parent_id, name, mtime, ctime, scan_gen, agg_files, agg_bytes,
      UNIQUE(parent_id,name))
files(id, dir_id, name, size, mtime, ctime, dev, ino, nlink,
      kind, ext, symt,                      -- 扫描阶段列
      h1, h2, phash, probe, dup_group,      -- 分析阶段列, NULL=未做
      missing, UNIQUE(dir_id,name))
fts (fts5 name, tokenize=unicode61)
oplog(id, ts, op, src, dst, done, undone)   -- 唯一写文件系统的记录
meta(k, v)                                  -- schema 版本等
```

- 目录树统计：扫描结束后一次自底向上 SQL 回填 `dirs.agg_*`（单查询），TUI 目录大小即时可见。
- 所有浏览/筛选/排序 = `WHERE + ORDER BY + LIMIT/OFFSET`（游标式 keyset 分页），`files_size`、`files_kind`、`files_mtime` 索引。
- 搜索用 FTS5（编译期开 `fts5` feature，纯 C SQLite，交叉编译无碍）。

## 4. 依赖选择

全部 MIT / Apache-2.0 / MIT OR Apache-2.0，无 GPL 传染，无 Python，无 async 运行时（线程模型足够，少一层复杂度）。

| 用途 | crate | 说明 |
|---|---|---|
| CLI | clap, anyhow, thiserror | 标准组合 |
| 并行遍历 | jwalk | MIT，rayon 内核 |
| 数据库 | rusqlite (bundled + fts5) | 自带 SQLite，三平台+NAS 交叉编译友好 |
| TUI | ratatui + crossterm | 界面主体 |
| 终端图像预览 | ratatui-image（可选 feature） | kitty/sixel/iterm2，普通 SSH 退化为字符块 |
| 快速哈希 | xxhash-rust (xxh3) | size→部分哈希→全哈希三级漏斗的第一级 |
| 确认哈希 | blake3 | 碰撞复核，czkawka 同款 |
| 相似图 | image + image_hasher | czkawka 同款 pHash/Gradient/Wavelet；BK-tree（~100 行自研）做汉明距离剪枝 |
| 视频元数据 | thousands | 纯 Rust mp4/mkv/mp3/flac，不链接 ffprobe；装了 ffprobe 时可选手动 `--ffprobe` |
| EXIF | exif（kamadak-exif 维护分支） | 拍摄日期，时间线视图数据源 |
| 魔数/扩展名 | infer + mime_guess | 仅在分析阶段 |
| 文件时间/目录 | filetime, directories | |
| 回收站（可选） | trash | 仅作"移动到回收站"选项，默认不用 |

**对 czkawka 的借鉴方式**：`czkawka_core`/`czkawka_cli` 是 MIT（已核实其 FAQ 与 Cargo.toml），但整包依赖会拖进 usvg/lopdf/symphonia 等几十棵重树。决策：**不依赖 czkawka_core，借鉴其算法管线**——size→部分哈希→全哈希、图片哈希预设选择、broken 文件分类清单，均按其论文式流程自研（核心逻辑约 500 行）。

**明确不引入**：tokio、任何 ML/AI crate、slint/egui/iced（无 GUI）、图片解码发生在扫描路径上的任何设计。

## 5. 各分析功能设计（第五阶段，全部只读）

- **完全重复**：三级漏斗——按 size 分桶 → 同桶读头 4 KiB xxh3 → 仍同桶读全文 blake3。本地盘 mmap（`memmap2`），NFS/SMB 挂载退回 pread。结果按组呈现，TUI 里保留谁、删谁是用户按键决定。
- **相似图片**：`image` 解码 → image_hasher 64bit → BK-tree，距离阈值滑条实时重组组。解码只在显式触发时发生；缩略图网格对比视图。HEIC：macOS 走系统 ImageIO（core-graphics feature），Linux/NAS 为可选编译 feature，不默认承诺。
- **视频重复**：MVP 只做 (size, 时长, 分辨率) 强候选 + 用户肉眼确认；内容级场景哈希明确推迟，等有真实需求再评估 ffprobe 子进程方案。
- **损坏检测**：魔数 vs 扩展名不一致、size=0、mtime 异常为第一批（零解码）；"完整解码校验"是显式的深度选项。
- **缩略图**：仅浏览时生成，`~/.cache/picdu/thumbs/<hash(path,mtime,size)>` LRU 上限（默认 2 GiB）。JPEG 用缩放解码（zune-jpeg 1/8）避免全图解码。扫描期间零缩略图。

## 6. ops：唯一写文件的路径

1. 选择（TUI 视觉标记 / CLI 谓词如 `--ext jpg --before 2023`）；
2. 规则生成目标（"移动到 /photos/{year}/{month}/"模板，或整批指定目录）；
3. **预览**：列出 `src -> dst` 全量 diff、冲突（同名）策略逐条决定；
4. 确认执行：rename(2)，EXDEV 时按用户选择"复制+校验+删源"或跳过；
5. `oplog` 逐条记录，`picdu undo` 逆序回滚；中断后 undo 仍可用。
硬保护：目标/源路径命中系统目录 denylist 直接拒绝；从不覆盖不提示；从不默认删文件。

## 7. 里程碑

| 阶段 | 内容 | 验收 |
|---|---|---|
| M0 | clap 骨架 + schema + `picdu scan <dir>` | 小目录跑通，单测 |
| M1 | 扫描引擎完整 + 统计 CLI（`stats`/`ls`/SQL 分页） | ✅ 20 万合成树基准达标(见 §2 实测),集成测试覆盖 symlink/硬链接/循环/unicode/socket/增量/deep/FTS 触发器 |
| M2 | TUI：ncdu 树 + 列表 + 排序/筛选/FTS 搜索 + 边扫边看 | ✅ tmux 真机全流程(树懒展开/agg 排序/分页/排序切换/kind 筛选/FTS 搜索跳转/增量+全量扫描后台化且保留浏览上下文);扫描与 UI 分线程,11 单测;clippy 零警告。NAS SSH 终端实测待用户环境 |
| M3 | 缩略图缓存 + EXIF/视频元数据 + 时间线视图 | 1 万张图库首屏翻页 < 200 ms |
| M4 | 选择/整理/预览/undo | 跨卷移动、冲突、撤销集成测试全绿 |
| M5 | 重复/相似/损坏检测 | 假文件语料：重复组召回正确、零解码路径不回归 |

每阶段独立可用、独立发版（`picdu` 二进制即产品）。

## 8. 平台与构建

- 首发目标：macOS aarch64/x86_64、linux-x86_64、aarch64-unknown-linux-musl（群晖 ARMv8/x86，静态链接）、armv7-unknown-linux-gnueabihf（老群晖，用 Synology 官方工具链或 zig cc）。
- rusqlite bundled 走 cc 交叉编译，无外部依赖；blake3/xxh3 在 armv7 自动退 pure 实现，M1 就开始跑交叉编译 CI，避免后期踩坑。
- 无联网、无账号、无 daemon；唯一落盘物 = SQLite 索引 + 缩略图缓存，全部可安全删除重建。

## 9. 风险清单

| 风险 | 缓解 |
|---|---|
| mtime 秒级粒度导致增量漏检 | 已解决:目录 mtime 按 ns 比较;就地修改用 `--deep` 兜底 |
| NFS/SMB 上 lstat 风暴 | 线程数调低 + 实测；不用 mmap |
| 单 writer 与分析并发写竞争 | WAL 短事务；分析吞吐需求远低于扫描 |
| 终端图形协议不可用（SSH 进 NAS） | ratatui-image 自动 block 降级，功能不依赖图像 |
| HEIC/AVIF 解码生态不稳 | 平台 feature 化，不进核心路径 |
| 百万级 FTS 表膨胀 | fts 表可选关闭（`--no-fts`），name LIKE 兜底 |

## 10. 待确认

1. 单 crate 起步（痛点后再拆 workspace）——OK？
2. 相似图哈希用 czkawka 同款 image_hasher（预设可选 Gradient/DCT）——OK？
3. 视频重复 MVP 只做到"强候选 + 人眼确认"，内容级推迟——OK？
4. 群晖以 musl 静态 + ARMv8 优先，ARMv7 随后——OK？
