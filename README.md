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
and the Helper never holds a machine credential itself. In this version
confirming can't finish the job yet — it tells you to run the install command
shown in Mullion instead; adding the computer directly from the Helper comes
with a later release. The tray menu also shows whether Mullion is running on
this computer (a probe of `http://127.0.0.1:3000/ready`).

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
