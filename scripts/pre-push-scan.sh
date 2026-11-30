#!/usr/bin/env bash
# push 前强制门禁:检索全部提交内容中的敏感内容。命中即非零退出——
# 先清理再推,推出去就当已泄露。
#
# 敏感值唯一来源是本地 .env(gitignored,模板见 .env.example):
# 其中每个 PICDU_* 变量的值都作为固定串在全部 git 历史中检索,新加
# 变量自动纳入门禁,无需改本脚本。豁免写 PICDU_SCAN_ALLOW(逗号分隔,
# 用于 GitHub 公开用户名等本就公开的值)。通用模式内置兜底。
set -uo pipefail
cd "$(git rev-parse --show-toplevel)"

PATTERNS='[0-9]{1,3}\.[0-9]{1,3}\.[0-9]{1,3}\.[0-9]{1,3}'      # IPv4
PATTERNS="$PATTERNS|/Users/[A-Za-z]"                             # macOS 家目录
PATTERNS="$PATTERNS|/volume[0-9]+/(homes|video|photo)/[a-z]"     # NAS 账号路径
PATTERNS="$PATTERNS|@(gmail|qq|163|126|outlook|icloud)\.com"     # 常见邮箱域

if [ ! -f .env ]; then
  echo "✗ 缺少 .env(敏感值唯一来源)。参照 .env.example 创建后重跑。"
  exit 1
fi

IFS=',' read -ra AL <<< "$(grep -E '^PICDU_SCAN_ALLOW=' .env | cut -d= -f2-)"
FIXED=()
while IFS='=' read -r k v; do
  case "$k" in ''|'#'*|PICDU_SCAN_ALLOW) continue ;; esac
  [ "${k#PICDU_}" != "$k" ] || continue
  [ -n "$v" ] || continue
  skip=0
  for a in "${AL[@]}"; do [ "$a" = "$v" ] && skip=1; done
  [ $skip -eq 0 ] && FIXED+=("$v")
done < <(grep -E '^[A-Z_]+=' .env)

hits=$(git grep -nE "$PATTERNS" $(git rev-list --all) -- ':!Cargo.lock' ':!scripts/pre-push-scan.sh' 2>/dev/null | grep -v noreply || true)
for v in "${FIXED[@]}"; do
  more=$(git grep -Fn "$v" $(git rev-list --all) -- ':!Cargo.lock' ':!scripts/pre-push-scan.sh' 2>/dev/null || true)
  [ -n "$more" ] && hits="${hits}${hits:+$'\n'}$more"
done

if [ -n "$hits" ]; then
  echo "✗ 历史中发现敏感内容(全部提交,逐条人工确认):"
  echo "$hits" | sort -u | head -40
  exit 1
fi
echo "✓ pre-push-scan:全部提交历史无敏感模式(含 .env 全部 ${#FIXED[@]} 个变量值)"
