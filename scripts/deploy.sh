#!/bin/bash
# Build eufy-cam for the server and deploy it.
#
#   bash scripts/deploy.sh             deploy; the server keeps its own .env
#   bash scripts/deploy.sh --push-env  also replace the server's .env with ours
#
# The server is DEPLOY_HOST from the environment or .env.
# Push the commit to origin/main first: the server runs `git pull`.
set -euo pipefail
cd "$(dirname "$0")/.."

PUSH_ENV=0
for arg in "$@"; do
  case "$arg" in
    --push-env) PUSH_ENV=1 ;;
    *) echo "usage: bash scripts/deploy.sh [--push-env]" >&2; exit 2 ;;
  esac
done

# Read only DEPLOY_HOST; sourcing the whole .env breaks on values with spaces.
if [ -z "${DEPLOY_HOST:-}" ] && [ -f .env ]; then
  DEPLOY_HOST=$(sed -n 's/^DEPLOY_HOST=//p' .env | tail -1 | tr -d "\"'")
fi
if [ -z "${DEPLOY_HOST:-}" ]; then
  echo "Error: set DEPLOY_HOST (in .env or the environment)" >&2
  exit 1
fi

SERVER="root@$DEPLOY_HOST"
REMOTE_DIR="eufy-cam"
TARGET="x86_64-unknown-linux-gnu"

# rustup installs cargo to ~/.cargo/bin without always adding it to PATH, and
# zig may be an unpacked tarball under ~/.local/zig.
export PATH="$HOME/.cargo/bin:$PATH"
for z in "$HOME"/.local/zig/zig-*/; do [ -x "$z/zig" ] && export PATH="$z:$PATH"; done
for tool in cargo cargo-zigbuild zig; do
  if ! command -v "$tool" >/dev/null; then
    echo "Error: $tool not found. Needs: rustup target add $TARGET;" \
      "cargo install cargo-zigbuild; zig from ziglang.org/download" >&2
    exit 1
  fi
done

if [ -n "$(git status --porcelain --untracked-files=no)" ]; then
  echo "Warning: uncommitted changes. The binary is built from them, but the" \
    "server pulls origin/main, so the two can disagree." >&2
fi
if [ "$(git rev-parse HEAD)" != "$(git rev-parse origin/main 2>/dev/null)" ]; then
  echo "Warning: HEAD is not origin/main; the server will pull origin/main." >&2
fi

# The server (1 CPU, 2 GB) is too small to compile on, so cross-compile here.
# The .2.35 suffix pins the glibc the binary links against (Ubuntu 24.04 has 2.39).
echo "Building $TARGET release binary..."
cargo zigbuild --release --target "$TARGET.2.35"

if [ "$PUSH_ENV" = 1 ]; then
  # Refuse to drop settings: a .env missing keys the server has (the model
  # choice, API keys, Slack) would break detection or alerts on restart.
  missing=$(comm -13 <(sed -n 's/^\([A-Za-z_][A-Za-z0-9_]*\)=.*/\1/p' .env | sort -u) \
    <(ssh "$SERVER" "sed -n 's/^\([A-Za-z_][A-Za-z0-9_]*\)=.*/\1/p' $REMOTE_DIR/.env" | sort -u))
  if [ -n "$missing" ]; then
    echo "Error: local .env lacks keys the server's has:" $missing >&2
    exit 1
  fi
  echo "Copying .env..."
  scp -q .env "$SERVER:~/$REMOTE_DIR/.env"
fi

echo "Deploying to $SERVER..."
# ssh -A: the server has no GitHub key of its own.
ssh -A "$SERVER" "cd $REMOTE_DIR && git pull --ff-only && mkdir -p bin"
# Upload beside the live binary and rename, so a running service never sees a
# half-written file.
scp -q "target/$TARGET/release/eufy-cam" "$SERVER:~/$REMOTE_DIR/bin/eufy-cam.new"

# Reinstall the unit files on every deploy. They live in the repo but systemd
# reads them from /etc/systemd/system, so a unit edited here used to sit unused
# until someone remembered to copy it by hand - which is how the capture loop
# kept running at --loop 60s long after the repo said 180s.
ssh "$SERVER" "cd $REMOTE_DIR && mv bin/eufy-cam.new bin/eufy-cam \
  && cp webserver/eufy-mqtt.service webserver/eufy-capture.service /etc/systemd/system/ \
  && systemctl daemon-reload \
  && systemctl restart eufy-mqtt eufy-capture \
  && diff webserver/eufy-mqtt.service /etc/systemd/system/eufy-mqtt.service \
  && diff webserver/eufy-capture.service /etc/systemd/system/eufy-capture.service"

echo "Waiting for the services to settle..."
sleep 5
ssh "$SERVER" "systemctl is-active eufy-mqtt eufy-capture && git -C $REMOTE_DIR log --oneline -1"
echo "Deploy complete! The healthcheck needs a capture cycle (~1 min) and the buttons to reconnect:"
echo "  ssh $SERVER curl -s localhost:3000/healthcheck"
