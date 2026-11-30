#!/usr/bin/env bash
# 构建 x86_64-unknown-linux-musl 静态二进制并部署到 NAS(值来自本地 .env)。
# 用法: scripts/deploy-nas.sh
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
[ -f .env ] && . ./.env || { echo "缺少 .env,见 .env.example"; exit 1; }
: "${PICDU_NAS_HOST:?}" "${PICDU_NAS_SSH_PORT:?}" "${PICDU_NAS_USER:?}"

TC=$HOME/.rustup/toolchains/stable-aarch64-apple-darwin
SR=$HOME/.local/musl-sysroot
RUSTFLAGS="-C target-feature=+crt-static" \
CC_x86_64_unknown_linux_musl=clang \
CFLAGS_x86_64_unknown_linux_musl="--target=x86_64-unknown-linux-musl --sysroot=$SR -isystem $SR/usr/include" \
cargo build --release --target x86_64-unknown-linux-musl

# DSM 的 scp/sftp 子系统不稳,用 ssh 管道传输(AGENTS.md 有记录)
cat "target/x86_64-unknown-linux-musl/release/picdu" | \
  ssh -p "$PICDU_NAS_SSH_PORT" "$PICDU_NAS_USER@$PICDU_NAS_HOST" \
  'mkdir -p ~/bin && cat > ~/bin/picdu.new && chmod +x ~/bin/picdu.new && mv ~/bin/picdu.new ~/bin/picdu'
echo "✓ 已部署 → $PICDU_NAS_HOST (port $PICDU_NAS_SSH_PORT) ~/bin/picdu"
