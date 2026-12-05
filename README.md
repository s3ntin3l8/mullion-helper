# mullion-helper

Desktop tray app for the [Mullion SSH-agent bridge](https://github.com/s3ntin3l8/mullion-session-manager/blob/main/docs/ssh-agent.md).
While its tray icon is present it supervises a private bridge worker. Closing
the window releases its webview and discards unsaved entries; **Quit** stops
both the worker and app. Reopening loads saved settings and current bridge
status. Closing during an operation waits for completion; failures keep the
window open so you can read the error.

On Linux, Tauri retains the WebKit context to reuse its network process after
the window closes. Memory loaded by the first opening may therefore remain
resident; window teardown does not guarantee a return to the startup footprint.

Generated from [`tauri-app-template`](https://github.com/s3ntin3l8/tauri-app-template) —
see that repo for the underlying tooling conventions (CI, blueprints, pre-commit).

## Install

These links resolve to the newest release that ships installers; after the
first install the built-in updater keeps the app current.

- **macOS:** Apple Silicon, macOS 13.5+ —
  [mullion-helper-arm64.dmg](https://github.com/s3ntin3l8/mullion-helper/releases/latest/download/mullion-helper-arm64.dmg).
  Open the DMG and drag Mullion Helper to Applications.
- **Windows:** Windows 10/11 x64 —
  [mullion-helper-setup-x64.exe](https://github.com/s3ntin3l8/mullion-helper/releases/latest/download/mullion-helper-setup-x64.exe).
  Run the NSIS installer.

Preview builds are ad-hoc signed on macOS and unsigned on Windows. Platform
identity signing and notarization are tracked separately; in-app updates are
still verified using their dedicated Tauri signature.

On first launch, create a payload in Mullion under **Settings → Hosts → SSH
agent bridges**, paste it into Mullion Helper, and choose **Pair and start**.
Launch-at-login is enabled after pairing. This window reports only the local
bridge; remote agent-host status remains in Mullion itself.

The app auto-detects `SSH_AUTH_SOCK`, 1Password's common macOS socket, and the
Windows OpenSSH-compatible pipe. Only identity-list and signature requests
reach the local agent; mutating and unknown SSH-agent operations fail closed.

## Adding this computer to Mullion (`mullion://` links)

Mullion Helper registers the `mullion://` URL scheme. In Mullion, **Settings →
Hosts → Add host** shows a one-time link
(`mullion://pair?url=<server>&code=<code>`) with an **Open in Helper** button.
Opening it shows the Helper window with a confirm step naming the exact
server: nothing happens until you choose **Confirm**, because any web
page can open a `mullion://` link. A link that isn't confirmed is dropped after
10 minutes. If the button doesn't reach the Helper, use **Paste a pairing
link** in the window (the whole link, or the server URL and code).

The code never leaves the Helper's memory: it isn't logged, shown, or stored,
and the Helper never redeems it or holds a machine credential itself.
**Confirm** hands it to Mullion's own tooling, on that program's **stdin only**
(never its command line or environment):

- **Mullion is installed** (its `install.json` names `mullion-host`): the
  Helper runs `mullion-host pair <server> --json`. If this computer is already
  added to a server, the window asks a second time before replacing it, and
  only then passes `--force`.
- **A previous installer run stopped part-way** (Mullion's `current` release
  is there but `install.json` isn't yet, e.g. after a refused code): the
  installer runs again into the same folder.
- **Nothing is installed**: the Helper downloads Mullion's installer
  (`mullion-install.sh` on macOS/Linux, `mullion-install.ps1` on Windows) from
  the latest Mullion release at that moment — it is never bundled — and runs
  it in JSON mode as an agent, pairing in the same run. Each installer step
  shows in the window. Mullion's programs aren't code-signed yet, so macOS
  Gatekeeper or Windows SmartScreen may ask before they first run.
- **Mullion is installed but too old** to have `mullion-host` (or reports a
  status `schemaVersion` this Helper doesn't know): the window says to update
  Mullion first.

A pairing that runs longer than 5 minutes is stopped (its process tree is
killed). When it works, the window says so until you dismiss it.

**Finding the install.** The Helper reads `install.json` from the first of:
`mullionHome` in the Helper's own `mullion.json` (in its app data directory,
e.g. `{"mullionHome": "~/srv/mullion"}`), for an install anywhere else; the
default install root — `%LOCALAPPDATA%\Mullion` on Windows, `~/opt/mullion` on
macOS/Linux, which is also where the Helper's own installer run puts Mullion;
and on macOS/Linux, `~/opt/mullion-agent`.

**Status.** Every minute (and right after pairing or starting an update) the Helper asks `mullion-host status --json` and
shows the result in the tray menu and the window: not installed, not added to
a server yet, connected to / disconnected from `<server>`, running sessions and
the version. The tray icon turns red while Mullion is disconnected and amber
while a Mullion update is available (whichever is more urgent next to the SSH
bridge's own state). **Open dashboard** opens the dashboard URL Mullion
reports, in the default browser. Without `mullion-host` the Helper falls back
to a probe of `http://127.0.0.1:3000/ready`.

Developer note: links only reach an installed build. On macOS that's the app
in `/Applications` (LaunchServices registers it from there); on Windows, the
NSIS install (which writes `HKCU\Software\Classes\mullion`) or a manually
added `HKCU\Software\Classes\mullion` key pointing at
`"<exe>" "%1"`. `make dev` builds don't receive links.

## 🚀 Quick start

```sh
npm ci
npm run stage:sidecar
npm run build
cd src-tauri && cargo build
```

Requires a stable Rust toolchain and Tauri's platform build dependencies —
see [`CONTRIBUTING.md`](CONTRIBUTING.md).

## 🛠️ Commands

Run `make help` for the full list. The pre-push gate:

```sh
make lint && make test && make build
```

`npm run stage:sidecar` bundles the extracted Node worker as a Single
Executable Application and stages it under Tauri's target-triple sidecar
name. It is an implementation detail, not a supported CLI or download.

## Updates and migration

The tray's **Updates** menu and the window's Updates section show both
update pipelines, which stay separate: Mullion Helper's own (below) and
Mullion's, which **Update Mullion** starts with `mullion-host update --json`
(Mullion's own self-update; the window follows its progress). An update
phase that hasn't changed for 30 minutes is treated as an interrupted
update, and **Update Mullion** is offered again.

Background startup does not create a settings webview. The native app checks
for signed whole-app updates after startup and every 24 hours, even while the
window is closed; reopening shows any available update. Manual checking and
installation are always available in the window. Credentials stay outside the
webview in the app data directory with owner-only permissions.

First launch imports a valid credential from the legacy `mullion helper`
location. Only after the bundled worker validates the copy does the app
disable the old launchd job or Windows Run entry. The old binary is left
installed but inactive for rollback and later cleanup.

## 🛡️ Security

- `cargo audit` and `npm audit --audit-level=high` (dependency vulnerability
  scanning) run in CI and via `make vulncheck` locally. No CodeQL — it has no
  Rust support.
- `detect-secrets` runs as a pre-commit hook against `.secrets.baseline`.

## License

Copyright (C) 2026 Björn Hansen

This program is free software: you can redistribute it and/or modify it under
the terms of the GNU Affero General Public License as published by the Free
Software Foundation, either version 3 of the License, or (at your option) any
later version (SPDX: `AGPL-3.0-or-later`). See [LICENSE](LICENSE).
