#!/usr/bin/env bash
# 基准:合成 N 个文件的目录树,测全量/增量扫描。用法: scripts/bench-scan.sh [文件数=200000]
set -euo pipefail
cd "$(dirname "$0")/.."
N=${1:-200000}
ROOT=${PICDU_BENCH:-/tmp/picdu-bench}
DB=${PICDU_BENCH_DB:-/tmp/picdu-bench.db}
BIN=${BIN:-target/release/picdu}

echo "== 生成 $N 个合成文件 → $ROOT"
rm -rf "$ROOT" "$DB"
mkdir -p "$ROOT"
ND=$(( (N + 999) / 1000 ))
seq 0 $((ND - 1)) | xargs -P 4 -I{} mkdir -p "$ROOT/d{}"
export ROOT ND
seq 1 "$N" | awk -v nd="$ND" '
  { e=(NR%5==0?"jpg":(NR%5==1?"png":(NR%5==2?"mp4":(NR%5==3?"heic":"m4a"))));
    printf "%s/d%d/f%d.%s\n", ENVIRON["ROOT"], NR % nd, NR, e }' |
  xargs -P 8 -n 4000 touch

echo "== 全量扫描"
( time "$BIN" --db "$DB" scan "$ROOT" ) 2>&1 | grep -Ev '扫描中' | tail -8
echo "== 增量扫描(无变化,应 <1s)"
( time "$BIN" --db "$DB" scan "$ROOT" --incremental ) 2>&1 | grep -Ev '扫描中' | tail -8
echo "== stats"
"$BIN" --db "$DB" stats | head -30
