#!/usr/bin/env bash
# push 前强制门禁:检索全部提交内容中的敏感模式(主机名/IP/端口/账号/
# 私人路径/真实邮箱)。命中即非零退出——先清理再推,推出去就当已泄露。
# 私有基础设施特征(域名/端口/账号)写在 .secrets-patterns(一行一个正则,
# 该文件本身被 gitignore,永不入库)。
set -uo pipefail
cd "$(git rev-parse --show-toplevel)"

PATTERNS='[0-9]{1,3}\.[0-9]{1,3}\.[0-9]{1,3}\.[0-9]{1,3}'          # IPv4
PATTERNS="$PATTERNS|synology|duckdns|trellix|no-ip|ddns"             # DDNS/网盘常见域
PATTERNS="$PATTERNS|/Users/[A-Za-z]"                                  # macOS 家目录
PATTERNS="$PATTERNS|/volume[0-9]+/(homes|video|photo)/[a-z]"          # NAS 账号路径
PATTERNS="$PATTERNS|@(gmail|qq|163|126|outlook|icloud)\.com"  # 常见邮箱域(noreply 除外);私人域名放 .secrets-patterns

if [ -f .secrets-patterns ]; then
  while IFS= read -r p; do
    [ -n "$p" ] && [ "${p:0:1}" != "#" ] && PATTERNS="$PATTERNS|$p"
  done < .secrets-patterns
fi

EXCLUDES=(':!Cargo.lock' ':!scripts/pre-push-scan.sh')
hits=$(git grep -nE "$PATTERNS" $(git rev-list --all) -- "${EXCLUDES[@]}" 2>/dev/null | grep -v noreply || true)
if [ -n "$hits" ]; then
  echo "✗ 历史中发现敏感内容(全部提交,逐条人工确认):"
  echo "$hits" | head -40
  exit 1
fi
echo "✓ pre-push-scan:全部提交历史无敏感模式"
