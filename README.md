# mullion-helper

The **Mullion desktop app** installs and pairs this computer with Mullion,
shows agent status in the tray / menu bar, and runs the optional
[SSH-agent bridge](https://github.com/s3ntin3l8/mullion-session-manager/blob/main/docs/ssh-agent.md).
(This repository keeps its original `mullion-helper` name.)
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
  [mullion-arm64.dmg](https://github.com/s3ntin3l8/mullion-helper/releases/latest/download/mullion-arm64.dmg).
  Open the DMG and drag Mullion to Applications.
- **Windows:** Windows 10/11 x64 —
  [mullion-setup-x64.exe](https://github.com/s3ntin3l8/mullion-helper/releases/latest/download/mullion-setup-x64.exe).
  Run the NSIS installer.

Preview builds are ad-hoc signed on macOS and unsigned on Windows. Platform
identity signing and notarization are tracked separately; in-app updates are
still verified using their dedicated Tauri signature.

On first launch, create a payload in Mullion under **Settings → Hosts → SSH
agent bridges**, paste it into the Mullion tray, and choose **Pair and start**.
Launch-at-login is enabled after pairing. This window reports only the local
bridge; remote agent-host status remains in Mullion itself.

The app auto-detects `SSH_AUTH_SOCK`, 1Password's common macOS socket, and the
Windows OpenSSH-compatible pipe. Only identity-list and signature requests
reach the local agent; mutating and unknown SSH-agent operations fail closed.

## Adding this computer to Mullion (`mullion://` links)

The Mullion tray registers the `mullion://` URL scheme. In Mullion, **Settings →
Hosts → Add host** shows a one-time link
(`mullion://pair?url=<server>&code=<code>`) with an **Open in Mullion** button.
Opening it shows the Mullion tray window with a confirm step naming the exact
server: nothing happens until you choose **Confirm**, because any web
page can open a `mullion://` link. A link that isn't confirmed is dropped after
10 minutes. If the button doesn't reach the tray, use **Paste a pairing
link** in the window (the whole link, or the server URL and code).

The code never leaves the tray's memory: it isn't logged, shown, or stored,
and the tray never redeems it or holds a machine credential itself.
**Confirm** hands it to Mullion's own tooling, on that program's **stdin only**
(never its command line or environment):

- **Mullion is installed** (its `install.json` names `mullion-host`): the
  tray runs `mullion-host pair <server> --json`. If this computer is already
  added to a server, the window asks a second time before replacing it, and
  only then passes `--force`.
- **A previous installer run stopped part-way** (Mullion's `current` release
  is there but `install.json` isn't yet, e.g. after a refused code): the
  installer runs again into the same folder.
- **Nothing is installed**: the tray downloads Mullion's installer
  (`mullion-install.sh` on macOS/Linux, `mullion-install.ps1` on Windows) from
  the latest Mullion release at that moment — it is never bundled — and runs
  it in JSON mode as an agent, pairing in the same run. Each installer step
  shows in the window. Mullion's programs aren't code-signed yet, so macOS
  Gatekeeper or Windows SmartScreen may ask before they first run.
- **Mullion is installed but too old** to have `mullion-host` (or reports a
  status `schemaVersion` this tray app doesn't know): the window says to update
  Mullion first.

A pairing that runs longer than 5 minutes is stopped (its process tree is
killed). When it works, the window says so until you dismiss it.

**Finding the install.** The tray reads `install.json` from the first of:
`mullionHome` in the tray's own `mullion.json` (in its app data directory,
e.g. `{"mullionHome": "~/srv/mullion"}`), for an install anywhere else; the
default install root — `%LOCALAPPDATA%\Mullion` on Windows, `~/opt/mullion` on
macOS/Linux, which is also where the tray's own installer run puts Mullion;
and on macOS/Linux, `~/opt/mullion-agent`.

**Opening the dashboard on a public URL.** "Open dashboard" opens the
`dashboardUrl` Mullion reports, which for an agent is its primary origin
(often a direct `ip:port`). To open a public address instead, add
`dashboardUrl` to the same `mullion.json`:

```json
{ "dashboardUrl": "https://mullion.example.com" }
```

It must be an `http` or `https` URL; anything else (or an empty value) is
ignored with a warning in the log. Only the "Open dashboard" target changes:
the status line still shows the origin the agent reports. The file is read on
every status check, so no restart is needed.

**Status.** Every minute (and right after pairing or starting an update) the tray asks `mullion-host status --json` and
shows the result in the tray menu and the window: not installed, not added to
a server yet, connected to / disconnected from `<server>`, running sessions and
the version. The tray icon turns red while Mullion is disconnected and amber
while a Mullion update is available (whichever is more urgent next to the SSH
bridge's own state). **Open dashboard** opens the dashboard URL Mullion
reports, in the default browser. Without `mullion-host` the tray falls back
to a probe of `http://127.0.0.1:3000/ready`.

**Full Disk Access for Mullion Server (macOS).** Mullion runs its server
from an app wrapper, `~/opt/mullion/Mullion Server.app`, so macOS privacy
permissions name "Mullion Server" instead of Homebrew's `node`. The wrapper is
ad-hoc signed, so a grant belongs to that exact binary: whenever Mullion
rebuilds the wrapper for a new node, Full Disk Access has to be granted
again. From `status --json`'s `macosAppWrapper`, the tray menu shows a
**Full Disk Access: Mullion Server** submenu. For a healthy `active` wrapper,
the line also follows the top-level `macosFullDiskAccess` field, which the
server reports (the tray can't read macOS privacy settings itself):

| Wrapper check                          | Menu line                                                              |
| -------------------------------------- | ---------------------------------------------------------------------- |
| healthy `active`, `granted`            | Full Disk Access: Mullion Server — granted                             |
| healthy `active`, `denied`             | Full Disk Access: Mullion Server — not granted yet                     |
| healthy `active`, anything else        | Full Disk Access: Mullion Server                                       |
| `active`, `stale` (node changed)       | Full Disk Access: Mullion Server — re-grant needed (node changed)      |
| `active`, missing or bad signature     | Full Disk Access: Mullion Server — refresh needed (wrapper damaged)    |
| `active`, but the job runs node        | Full Disk Access: Mullion Server — not in use (re-run the installer)   |
| `fallback` (the server runs node)      | Full Disk Access: Mullion Server — not in use (re-run the installer)   |
| opted out, not macOS, or older Mullion | no line                                                                |

Here healthy means intact, node unchanged and run by the server's job;
"anything else" is `unknown`, another value, `null` or no field at all (a
Mullion that doesn't report it). The other states ignore the field.

The submenu's **Open Full Disk Access settings…** opens System Settings →
Privacy & Security → Full Disk Access (a fixed
`x-apple.systempreferences:` URL). The window names the bundle to add; once
the server reports `granted` it only confirms that Full Disk Access is on, and
on `denied` it also suggests a refresh to restart the server, for a grant
already added (not right after a refresh that rebuilt the wrapper).
**Refresh server wrapper** runs `mullion-host wrapper refresh --json`, which
rebuilds the wrapper if it needs it and restarts the server; the window shows
its progress and, when the wrapper was rebuilt, says to grant Full Disk
Access again. Mullion builds and signs the wrapper; the tray never does, and
it can't grant the permission itself (only you can, in System Settings).
These need Mullion 0.3.75 or later; an older Mullion doesn't report the
wrapper, so there's no line and no Full Disk Access section at all.

**Advanced connection settings.** On a computer added to a Mullion server,
the window's collapsed **Advanced connection settings** shows and changes the
server URL, the name the server shows, and the project folders, through
`mullion-host agent configure --json` (Mullion 0.3.75 or later; an older
Mullion says to update it). It is the one writer of the agent's settings: the
tray never edits Mullion's `.env`. Only the values you changed are sent, and
Mullion restarts with them. The tray checks every value the way Mullion
does (an http(s) server URL with no credentials, query or fragment; a name of
at most 100 characters; absolute project folders) before running anything.
Changing the server URL of a computer that is already added to a server asks
a second time (it has to be added to the new server again): the tray passes
`--force` only with the one-time confirmation it issued for that exact URL,
never because the window asked for it. Project folders set from the
server's **Settings → Hosts** are shown read-only and never written back.
None of these values is a secret; one that ever is would go to `mullion-host`
on stdin, like the pairing code.

**One Mullion operation at a time.** Refreshing the server wrapper, saving
the connection settings, adding this computer to a server and starting a
Mullion update each restart Mullion, so each waits while another runs; refresh
and save also wait while a Mullion update is in progress. The tray menu and
the window disable those buttons meanwhile.

Developer note: links only reach an installed build. On macOS that's the app
in `/Applications` (LaunchServices registers it from there); on Windows, the
NSIS install (which writes `HKCU\Software\Classes\mullion`) or a manually
added `HKCU\Software\Classes\mullion` key pointing at
`"<exe>" "%1"`. `make dev` builds don't receive links.

## SSH approval notifications

When a Mullion host asks for an SSH signature through this computer, your SSH
agent (for example 1Password) may show an approval prompt that is easy to miss.
If a signing request has had no answer for 3 seconds, the app shows an "SSH
approval waiting" notification (at most one at a time, and no more than one
every 30 seconds). The notification never includes key names or request
details. Your system must allow notifications from Mullion (System Settings on
macOS, Settings → System → Notifications on Windows, your desktop's
notification settings on Linux), otherwise nothing is shown.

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
update pipelines, which stay separate: the tray's own (labelled "Mullion
tray", below) and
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

### Renamed from "Mullion Helper"

Releases up to 0.1.x shipped as **Mullion Helper**; the app is now named
**Mullion**. Only the product name changed: the bundle identifier
(`com.s3ntin3l8.mullion-helper`), and with it settings, the paired bridge
credential, the updater and the `mullion://` registration, carry over, and
releases from 0.1.21 publish `mullion-arm64.dmg` /
`mullion-setup-x64.exe` as the download names above; the older
`mullion-helper-arm64.dmg` / `mullion-helper-setup-x64.exe` names are kept as
aliases of them.

- **macOS:** the in-app updater replaces the app bundle where it is, so an
  updated install first starts as `Mullion Helper.app`. On that first launch
  the app renames its own bundle to `Mullion.app` in the same folder and
  reopens itself from there, so the Dock and Finder say "Mullion". Nothing is
  copied or deleted. If a different `Mullion.app` is already in that folder,
  or the folder is not writable, the app stays as it is (it works the same
  under the old name) and logs one line saying why; move or remove the other
  copy and relaunch to retry. If you install the new DMG instead, quit the
  app and delete the old `Mullion Helper.app` from Applications first.
- **Launch at login** moves to the new name on the first launch after the
  update (re-enabled only if it was on); the old LaunchAgent or Run entry is
  removed. On macOS the LaunchAgent's recorded app path is also checked on
  every launch and rewritten if the app was moved or renamed (not while
  running from a disk image).
- **Windows:** installs stay in `%LOCALAPPDATA%\Mullion Helper`, including
  fresh ones — `%LOCALAPPDATA%\Mullion` is the Mullion server's install
  directory. An upgrade replaces the old install in place and retires its
  "Mullion Helper" entry in Installed apps and its shortcuts.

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
