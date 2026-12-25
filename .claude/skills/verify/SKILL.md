---
name: verify
description: Drive the eufy-cam capture pipeline end-to-end on the production VM to verify a change works. Use after changing anything under src/.
---

# Verifying eufy-cam changes

The real surface is the `eufy-cam` binary running on the production VM
(`root@$DEPLOY_HOST`, see `.env`), which needs the Eufy camera session,
`GOOGLE_AI_API_KEY`, and the MQTT broker — none of which exist locally. Verify there.

## Recipe

1. Run `cargo test` locally, then cross-compile (the VM is too small to build on):
   `cargo zigbuild --release --target x86_64-unknown-linux-gnu.2.35`
2. Stage the binary *beside* the live one, never over it:
   `scp target/x86_64-unknown-linux-gnu/release/eufy-cam root@<host>:/root/eufy-cam-test`
3. Stop the service so the test run doesn't fight it for the camera's P2P stream,
   drive one full capture-and-classify cycle (~7s; runs once and exits without
   `--loop`), and restart in the same command so it is never left stopped:
   `ssh root@<host> 'cd /root/eufy-cam && systemctl stop eufy-capture; timeout 120 /root/eufy-cam-test capture 2>&1 | grep -E "package_detection|capture_error"; systemctl start eufy-capture; systemctl is-active eufy-capture'`
   Run twice when testing the pre-filter: first run classifies (`modelCalled:true`),
   second should skip (`modelCalled:false`, `preFilterReason:"unchanged"`).
   To force a model call without touching production state, run from a scratch
   dir instead: `mkdir -p /root/rs-test/data && ln -s /root/eufy-cam/.env /root/rs-test/.env && cp /root/eufy-cam/data/persistent.json /root/rs-test/data/`
   and `cd /root/rs-test` (no prefilter reference there). Delete it afterwards — it holds the token.
4. For broker/LED changes, run `eufy-cam server` beside production on spare
   ports with Slack off: `MQTT_PORT=2001 HTTP_PORT=3001 SLACK_BOT_TOKEN= /root/eufy-cam-test server`,
   and drive it with `MQTT_HOST=localhost MQTT_PORT=2001 /root/eufy-cam-test simulate-package true`
   and `simulate-led-button` (reads `b`/`q` lines from stdin).
5. Remove `/root/eufy-cam-test` when done.

Measure memory with the process's own `VmHWM` from `/proc/<pid>/status`;
`/usr/bin/time -v` reports the largest child too, which is ffmpeg.

## Deploy

`bash scripts/deploy.sh` — builds, uploads `bin/eufy-cam`, and uses `ssh -A`
(agent forwarding) because the VM has no GitHub key of its own; plain `git pull`
over ssh on the VM fails with "Permission denied (publickey)". Requires the change
pushed to origin/main first. Files scp'd into the VM working tree block the pull —
keep test binaries outside `/root/eufy-cam`.

## Gotchas

- The VM has 1 CPU / 2GB RAM; `nice` heavy work and avoid parallel captures.
- `pkill -f <pattern>` over ssh kills the ssh session's own shell if the pattern
  appears in the remote command line; bracket the first character (`"[e]ufy-cam"`)
  and keep the pkill in a separate ssh call from any command naming the pattern.
- `data/persistent.json` holds the Eufy token. A password login (no token, or
  `auth`) may get a captcha or 2FA challenge; test those in a scratch dir and copy
  the resulting `persistent.json` back so production keeps a working token.
