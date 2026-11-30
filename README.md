# picdu

像 ncdu 一样轻快的媒体文件扫描 / 浏览 / 整理工具。几十万文件秒级建索引,浏览、筛选、整理——文件永远留在原地。

三条铁律:

1. **扫描与分析分离**:扫描只读目录元数据(readdir + lstat),绝不默认解码图片/视频、算哈希、生成缩略图。分析永远是用户显式触发的独立阶段。
2. **程序永远不擅动文件**:任何整理都是 预览 → 确认 → 执行 → 可撤销。扫描与分析代码没有删除/移动文件的 API。
3. **不是照片管理平台**:SQLite 索引和缩略图都只是缓存,删掉随时可重建;无 daemon、无账号、无联网。

## 构建

```sh
cargo build --release
```

Linux NAS(群晖)推荐静态构建:`cargo zigbuild --release --target x86_64-unknown-linux-musl`。

## 用法

```sh
picdu                                    # 在当前目录打开 TUI,落位到该目录
picdu /path/to/dir                       # 同上,直接打开指定目录
picdu scan /path/to/media              # 建索引(可多路径;-j 线程数)
picdu scan /path/to/media --incremental  # 增量:未变目录整棵跳过
picdu stats                            # 类型/容量/最大目录统计
picdu ls <目录> --kind image --sort size --desc -n 20
picdu ls <目录> --under --ext jpg,heic --min-size 5M --grep vacation
picdu top -n 30                        # 全库最大文件
picdu root ls / root rm <路径>           # 查看/删除扫描根(只删索引,不动文件)
```

打开的目录若已被某个扫描根覆盖,TUI 立即显示索引内容、不扫描(索引全局持久,
进子目录无需重扫);只有从未收录过的目录才先做一次首次扫描。之后刷新用 `r`
(当前根增量)/ `a`(全部根全量)。扫描根互不嵌套:子路径会被大根覆盖跳过,
新大根自动并入既有子根,索引永不双计。扫描采用版本化写入:中途取消或退出
绝不丢已有索引。

数据库默认在平台状态目录(`picdu db` 查看路径),`--db` / `$PICDU_DB` 可覆盖。

## 现状

| 里程碑 | 状态 |
|---|---|
| M0/M1 扫描引擎 + SQLite 索引 + stats/ls/top | ✅ |
| M2 ncdu 风格 TUI | 开发中 |
| M3 缩略图 / EXIF / 时间线 | 计划 |
| M4 选择整理 / 预览 / 撤销 | 计划 |
| M5 重复 / 相似 / 损坏检测(只读结果) | 计划 |

设计与性能预算见 [docs/PLAN.md](docs/PLAN.md)。

## 基准

```sh
scripts/bench-scan.sh 200000   # 合成 20 万文件树,全量 + 增量
```
