# Eufy Package Detector

Package detection system that captures images from a Eufy camera, uses a vision
model to detect packages, and notifies ESP8266 microcontrollers via MQTT.

The capture target is the camera whose name contains `TARGET_CAMERA_NAME`
(`src/capture.rs`), currently **775** — not the device named `Doorbell`. See
[Known Issues](#known-issues) if your account has more than one station. The
vision model is selected by `MODEL` in `.env` (`claude` or `gemini`).

## Architecture

```
┌─────────────────┐     ┌─────────────────┐     ┌─────────────────┐
│  Eufy Camera    │────▶│ eufy-cam capture│────▶│  Claude/Gemini  │
│  (name: 775)    │     │  (Rust)         │     │  (Vision)       │
└─────────────────┘     └────────┬────────┘     └─────────────────┘
                                │
                                ▼
                       ┌─────────────────┐
                       │   MQTT Broker   │
                       │ eufy-cam server │
                       └────────┬────────┘
                                │
           ┌────────────────────┼────────────────────┐
           ▼                    ▼                    ▼
   ┌───────────────┐   ┌───────────────┐   ┌───────────────┐
   │   ESP8266     │   │   ESP8266     │   │   ESP8266     │
   │   Button 1    │   │   Button 2    │   │   Button N    │
   └───────────────┘   └───────────────┘   └───────────────┘
```

## Components

Everything is one Rust binary, `eufy-cam`, with subcommands:

| Command | Description |
|---------|-------------|
| `eufy-cam capture [--loop 60s]` | Captures frames, detects packages, publishes to MQTT |
| `eufy-cam server` | MQTT broker (`MQTT_PORT`, 2000) + HTTP healthcheck (`HTTP_PORT`, 3000) |
| `eufy-cam auth [CODE \| --tfa CODE]` | Interactive Eufy login when a captcha or 2FA is required |
| `eufy-cam detect IMAGE` | Classify one saved frame and write its annotated copy |
| `eufy-cam eval` | Accuracy + cost eval over `package-detection-eval/` |
| `eufy-cam simulate-package [true\|false]` | Publish a fake `package_exists` |
| `eufy-cam simulate-led-button` | Simulated MCU for testing without hardware |

Run it from the repo directory: state lives in `./data` and frames in `./captured`.

| Source | Description |
|--------|-------------|
| `src/eufy/` | Eufy cloud login (`api.rs`) and the P2P livestream protocol (`p2p.rs`), ported from `eufy-security-client` 3.2.0 |
| `src/capture.rs` | The capture loop |
| `src/prefilter.rs` | Skips the model call when the doorstep is unchanged since the last verdict |
| `src/detector.rs` | Claude/Gemini API integration for package detection |
| `src/image_proc.rs` | Crop/scale for the model and the annotated overlay |
| `src/broker.rs` / `src/server.rs` | MQTT 3.1.1 broker; LED, cooldown and healthcheck logic |
| `src/slack.rs` | Slack notifications for package events |
| `button_firmware/` | ESP8266 PlatformIO project for LED notification buttons |

The project was Node.js until December 2026; that code is in git history
before the commit that removed it. The Rust version uses ~13 MB for the
capture loop and ~6 MB for the broker, against ~340 MB and ~75 MB for Node.

## Setup

### 1. Prerequisites

On the server (Ubuntu), only FFmpeg, for video frame extraction:

```bash
sudo apt update
sudo apt install -y ffmpeg
```

The annotated overlay uses DejaVu fonts (`fonts-dejavu-core`, present on Ubuntu
by default).

On the machine you build and deploy from, a Rust toolchain that cross-compiles
for the server (the server, 1 CPU / 2 GB, is too small to compile on):

```bash
curl https://sh.rustup.rs -sSf | sh
rustup target add x86_64-unknown-linux-gnu
cargo install cargo-zigbuild   # also needs `zig` on PATH (ziglang.org/download)
```

Configure journald for persistent logs (default is memory-only):

```bash
sudo vim /etc/systemd/journald.conf
```

Add:
```
Storage=persistent
RateLimitInterval=0
```

Then restart journald:
```bash
sudo systemctl restart systemd-journald
```

### 2. Configuration

Clone the repo and configure both the server and ESP8266 firmware:

```bash
# Server configuration
cp .env.default .env
```

Edit `.env` with your credentials:
- `EUFY_USERNAME` / `EUFY_PASSWORD` - Eufy account credentials
- `ANTHROPIC_API_KEY` - Claude API key (required if using Claude)
- `GOOGLE_AI_API_KEY` - Google AI API key (required if using Gemini)
- `MODEL` - Model to use: `claude` (default) or `gemini`
- `MQTT_USER` / `MQTT_PASSWORD` - MQTT broker credentials
- `SLACK_BOT_TOKEN` - Slack bot token for notifications (optional)
- `SLACK_CHANNEL_ID` - Slack channel ID for notifications (optional)
- `DEPLOY_HOST` - Production server IP for deployment

```bash
# ESP8266 firmware configuration
cp button_firmware/src/config.h.default button_firmware/src/config.h
```

Edit `button_firmware/src/config.h`:
- `WIFI_SSID` / `WIFI_PASSWORD` - Your WiFi credentials
- `MQTT_SERVER` - IP address of the machine running the MQTT broker
- `MQTT_PORT` / `MQTT_USER` / `MQTT_PASSWORD` - Must match your `.env`

### 3. Flash ESP8266 Firmware

```bash
cd button_firmware
make upload
```

See `button_firmware/README.md` for wiring and detailed instructions.

### 4. Slack Notifications (Optional)

Receive Slack notifications for package events:
- **Package detected**: Image + description when a package first appears
- **Package picked up**: Text notification when package is no longer detected
- **Package acknowledged**: Text notification when button is pressed

To enable:

1. Create a Slack app at https://api.slack.com/apps using `slack-app-manifest.yaml`
2. Install the app to your workspace
3. Copy the Bot User OAuth Token (`xoxb-...`) from OAuth & Permissions
4. Get the channel ID (right-click channel → View channel details → scroll to bottom)
5. Add to `.env`:
   ```
   SLACK_BOT_TOKEN=xoxb-your-token
   SLACK_CHANNEL_ID=C0123456789
   ```
6. Invite the bot to your channel: `/invite @Chase Bot`

### 5. Systemd Services (Production)

Install both services for production deployment:

```bash
# Copy service files
sudo cp webserver/eufy-mqtt.service /etc/systemd/system/
sudo cp webserver/eufy-capture.service /etc/systemd/system/
```

The service files run `/root/eufy-cam/bin/eufy-cam`, which `scripts/deploy.sh`
builds and uploads.

Enable and start the services:

```bash
sudo systemctl daemon-reload
sudo systemctl enable eufy-mqtt eufy-capture
sudo systemctl start eufy-mqtt eufy-capture
```

View logs:

```bash
journalctl -u eufy-mqtt -f
journalctl -u eufy-capture -f
```

## Deployment

Deploy changes to the production server:

```bash
bash scripts/deploy.sh              # server keeps its own .env
bash scripts/deploy.sh --push-env   # also replace the server's .env with yours
```

This cross-compiles the binary, uploads it, pulls the latest code, reinstalls
the unit files and restarts the services on `DEPLOY_HOST` (from the environment
or `.env`). Push to `origin/main` first. The server's `.env` is the source of
truth; `--push-env` refuses to run if your local `.env` lacks any key the
server's has.

## Running (Development)

```bash
cargo build --release
./target/release/eufy-cam server            # MQTT broker on :2000, healthcheck on :3000
./target/release/eufy-cam capture           # one capture
./target/release/eufy-cam capture --loop 30s
./target/release/eufy-cam simulate-led-button   # then type b + Enter to press, q + Enter to quit
cargo test
```

The camera session, API keys and broker live on the production server, so the
end-to-end check runs there (see `.claude/skills/verify/SKILL.md`).

### Eufy Login (Captcha / 2FA)

The login token is saved in `data/persistent.json` and reused. When Eufy
demands a captcha, the capture loop saves it to `data/captcha.png` and backs off
for 30 minutes. Finish the login by hand:

```bash
eufy-cam auth            # fetch a captcha (if challenged) into data/captcha.png
eufy-cam auth CODE       # submit the solved captcha
eufy-cam auth --tfa CODE # submit a 2FA code from email
```

### Test Model Detection

```bash
eufy-cam detect package-detection-eval/package-exists/frame_T8203P1224450F4B_1767393931512_000001.jpg
MODEL=gemini eufy-cam detect package-detection-eval/no-package/frame_T8203P1224450F4B_1767394055496_000001.jpg
```

### Test Slack Notifications

`eufy-cam simulate-package true` against a running server sends the
package-detected notification (using `data/image-state.json`), and
`simulate-package false` sends the picked-up message. Invite the bot to your
channel first: `/invite @Chase Bot`.

## MQTT Topics

| Topic | Direction | Payload |
|-------|-----------|---------|
| `package_exists` | Publish | `{"exists": true/false, "timestamp": "..."}` |
| `user_handled` | Sub/Pub | `{"handled": true, "timestamp": "..."}` |

## Healthcheck

```bash
curl http://localhost:3000/healthcheck
```

Returns `200 OK` if both conditions are met:
- **Capture**: `package_exists` message received within the last 10 minutes
- **ESP8266 clients**: At least 3 clients with `ESP8266` prefix connected (20 second grace period after dropping below)

Example response:
```json
{
  "healthy": true,
  "capture": {
    "lastMessageAt": "2025-01-03T12:00:00.000Z",
    "secondsAgo": 45
  },
  "espClients": {
    "count": 3,
    "required": 3,
    "belowForSec": null
  }
}
```

## Directory Structure

```
eufy-cam/
├── Cargo.toml
├── src/                    # The eufy-cam binary (see Components)
├── .env                    # Credentials (gitignored)
├── .env.default            # Template
├── slack-app-manifest.yaml # Slack app manifest for setup
├── scripts/
│   └── deploy.sh           # Build and deploy to production server
├── webserver/
│   ├── eufy-mqtt.service   # Systemd service (broker)
│   └── eufy-capture.service # Systemd service (capture loop)
├── button_firmware/        # ESP8266 firmware (see its README)
├── data/                   # Runtime state (generated, gitignored)
│   ├── persistent.json      # Eufy login token and client keys
│   ├── prefilter-reference.json # Last classified doorstep crop
│   ├── cooldown-state.json  # Cooldown state
│   └── image-state.json     # Latest detected package image
├── package-detection-eval/
│   ├── no-package/         # Sample images without packages
│   └── package-exists/     # Sample images with packages
└── captured/
    ├── snapshots/          # JPEG frames
    ├── snapshots_annotated/ # Frames with detection overlay
    └── videos/             # Raw video files
```

## Debugging

- Set `LOG_TIMESTAMPS=1` to include timestamps in log output
- Check healthcheck: `curl localhost:3000/healthcheck`
- Debug false positives by reviewing annotated images:
  ```bash
  rsync -avz root@YOUR_SERVER:/root/eufy-cam/captured/snapshots_annotated /tmp/
  open /tmp/snapshots_annotated  # macOS
  ```

## Known Issues

- **Second station `Doorbell` never connects.** The account has two stations:

  | Station | Serial | Status |
  |---|---|---|
  | `775` | `T8203P1224450F4B` | in use — the capture target |
  | `Doorbell` | `T8203P1123140CCD` | registered in the account, never connects |

  The Node version (via `eufy-security-client`) opened a P2P session to every
  station, and the failed lookups for `Doorbell` logged ~1,700 errors a day. The
  Rust version connects only to the capture target's station, so it is ignored.
  To remove it for good, delete the device in the Eufy app.

- **Livestream sessions are short.** Capture opens a 3-second livestream per
  cycle rather than streaming continuously; a continuous Node variant stalled
  after ~25 seconds.
