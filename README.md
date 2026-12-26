---
status: live
summary: "Native Rust GUI and daily timer for the ieGeek ZY-E1 floodlight camera; installed and running under a systemd user service."
updated: 2026-12-25
---

# ieGeek Floodlight GUI

A small native Rust app for the **ieGeek ZY-E1** floodlight camera.
It gives you a local web page to switch the floodlight on and off, watch a
live view, and run a daily on/off timer — without relying on the phone app's
built-in light schedule.

The app binds to `127.0.0.1` only. It is a single binary with no Docker or
Python runtime, and its idle memory use is a few MiB.

![App icon](assets/iegeek-light-gui.svg)

## Why disable the camera's built-in schedule?

This is the one setup step that matters. On the tested camera, the built-in
schedule executes device-side, but status reads over the cloud API do not
reliably reflect schedule-driven lamp state — and it turns the lamp straight
back on after a manual Lamp Off.

So, in the vendor app, **disable the camera's own light schedule**
(keep the times if you like; just turn the schedule off). This app's manual
switch and timer then become the sole control, and on/off actually sticks.

## Features

- **Local web GUI** (default `http://127.0.0.1:18600/`) showing lamp status,
  brightness, and timer state in plain cards — no raw JSON by default.
- **Lamp On / Lamp Off** buttons using the camera's direct manual switch,
  the path that reliably works.
- **Live view** — the camera's local RTSP stream (H.264) is proxied into the
  page as MJPEG through `ffmpeg`.
- **Daily timer you can set from the page** — the Light schedule card shows
  at a glance whether the schedule is **ACTIVE** or **OFF**, the set
  on→off times in large type, and the next scheduled change. Tick *Enable
  timer*, pick On/Off times, and Save. Settings persist to a `timer.conf`
  file and survive restarts, with no restart needed to change them.
- **Gentle timer logic** — on at the set time, re-asserted every 20 minutes
  through the window (so a manual switch-off inside the window comes back
  within ~20 minutes), off at the set time, and a startup reconcile after
  the PC or app restarts. Daytime manual use outside the window is left
  alone.
- **One reused cloud session** for status, lamp writes, timer actions, and
  stream lookups — login only happens when needed. Failed logins/writes
  back off 5 → 10 → 20 → 40 → 60 minutes instead of hammering the cloud.
- **CLI status check** — `iegeek-light-gui status --env PATH` prints a
  read-only status snapshot.
- **Optional autostart** via a systemd *user* service, plus a desktop
  launcher and icon (see [Install](#install)).

## Requirements

- Linux (developed and tested on CachyOS / KDE Plasma; the service and
  launcher files target systemd user sessions)
- Rust (stable) to build, and `ffmpeg` for the live view
- An ieGeek ZY-E1 camera (the tested model; other cameras on the same
  vendor cloud may work but are untested)
- Network access from the PC to the vendor cloud for control, and on your
  LAN to the camera for the RTSP live view

## Quick start

```sh
git clone https://github.com/staglib/iegeek-light-gui.git
cd iegeek-light-gui
cargo build --release

mkdir -p ~/.config/iegeek-light-gui
cp .env.example ~/.config/iegeek-light-gui/.env
chmod 600 ~/.config/iegeek-light-gui/.env
# edit .env with your own account and camera-stream credentials

./target/release/iegeek-light-gui serve --env ~/.config/iegeek-light-gui/.env
```

Then open <http://127.0.0.1:18600/>. First disable the camera's built-in
schedule in the vendor app (see above), then use Lamp On/Off or set your
timer times in the Light schedule card.

## Configuration

Credentials live in a local `.env` file that you point to with `--env`.
**Never commit this file** — it is covered by `.gitignore`, and the install
steps below keep it owner-only (`chmod 600`).

| Variable | Required | Purpose |
| --- | --- | --- |
| `EMAIL` | yes | ieGeek / Meari cloud account email |
| `PASSWORD` | yes | Account password |
| `COUNTRY_CODE` | no | Account country code (default `CA`) |
| `PHONE_CODE` | no | Account phone/dialling code (default `1`) |
| `PROFILE` | no | Must be `iegeek` if set |
| `RTSP_PASSWORD` | for live view* | Camera (ONVIF/RTSP) password |
| `RTSP_URL` | no | Full RTSP URL override; wins over `RTSP_PASSWORD` |
| `RTSP_USERNAME` | no | RTSP username (default `admin`) |
| `CAMERA_IP` | no | Camera IP fallback if the cloud does not report one |
| `FFMPEG` | no | Path to ffmpeg (default `/usr/bin/ffmpeg`) |

\* Live view needs either `RTSP_PASSWORD` (with the camera IP reported by
the cloud, or `CAMERA_IP` as fallback) or a complete `RTSP_URL`. Without
either, the lamp controls and timer still work; only the video pane is off.

Process environment variables:

| Variable | Purpose |
| --- | --- |
| `GUI_PORT` | Port for the local page (default `18600`) |
| `TIMER_CONFIG` | Where timer settings are saved (default `timer.conf` next to the working directory) |
| `TIMER_ENABLED`, `ON_TIME`, `OFF_TIME`, `REASSERT_MINUTES` | Timer settings; normally set from the GUI and saved to the timer file |
| `IEGEEK_DEBUG=1` | Opt-in diagnostics on stderr; deliberately non-sensitive (no credentials, tokens, or device IDs) |

## Install

Permanent install with autostart at login:

```sh
cargo build --release

mkdir -p ~/.local/lib/iegeek-light-gui ~/.config/iegeek-light-gui
install -m 755 target/release/iegeek-light-gui ~/.local/lib/iegeek-light-gui/
cp .env.example ~/.config/iegeek-light-gui/.env   # skip if you already have one
chmod 600 ~/.config/iegeek-light-gui/.env          # then edit it

install -m 644 deploy/iegeek-light-gui.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now iegeek-light-gui
```

Timer settings saved from the page land in
`~/.config/iegeek-light-gui/timer.conf` (the unit sets `TIMER_CONFIG`
accordingly).

Optional desktop launcher and icon:

```sh
install -m 644 deploy/iegeek-light-gui.desktop ~/.local/share/applications/
mkdir -p ~/.local/share/icons/hicolor/512x512/apps
rsvg-convert -w 512 -h 512 assets/iegeek-light-gui.svg \
  -o ~/.local/share/icons/hicolor/512x512/apps/iegeek-light-gui.png
gtk-update-icon-cache -f ~/.local/share/icons/hicolor >/dev/null 2>&1 || true
```

## Security notes

- The page binds to **localhost only** and has no login of its own. Anyone
  who can reach your user session can use it — that is the intended model
  for a single-user PC. Do not expose the port beyond the machine.
- Keep `.env` at mode `600`, outside the repo. `.gitignore` already covers
  `.env`, `.env.*` (except the example), and `timer.conf`.
- While the live view is open, the `ffmpeg` helper's command line contains
  the RTSP URL. On a multi-user machine, other local users could read it
  with `ps`. Treat the camera stream password accordingly.
- Rotate the cloud account password if it was ever pasted into a chat, log,
  or screenshot.

## Troubleshooting

- **Lamp turns itself back on after Lamp Off** — the camera's built-in
  schedule is still enabled. Disable it in the vendor app (see above).
- **Page loads but live view is blank** — check `RTSP_PASSWORD` (or
  `RTSP_URL`), that the PC can reach the camera on the LAN, and that
  `ffmpeg` exists at the `FFMPEG` path.
- **Status looks stale after using the vendor app** — cloud-reported lamp
  state can lag device-side changes. The manual switch in this app is the
  reliable path.
- **Timer actions seem delayed during an outage** — that is the failure
  backoff (5–60 minutes). It protects the account from login hammering;
  actions resume automatically when the cloud responds again.
- **Get a quick read-only snapshot:**

  ```sh
  iegeek-light-gui status --env ~/.config/iegeek-light-gui/.env
  ```

## Development

```sh
cargo test            # unit tests (timer settings, RTSP URL building, encoding)
cargo build --release # stripped, fat-LTO release binary
```

The implementation is a single `src/main.rs`: ieGeek/Meari cloud client,
CLI/GUI server, baked-in timer, and MJPEG live-view proxy.

Known limitations: tested against a single ZY-E1 camera and one cloud
account; the vendor cloud API is unofficial and may change without notice;
the page has no authentication because it is localhost-only by design.

## License

MIT — see [LICENSE](LICENSE).
