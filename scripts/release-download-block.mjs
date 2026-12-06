// Maintains the "Download" block at the top of a GitHub Release body.
//
//   node scripts/release-download-block.mjs add   < body > body-with-block
//     (links point at $GITHUB_REPOSITORY, defaulting to s3ntin3l8/mullion-helper)
//   node scripts/release-download-block.mjs strip < body > body-without-block
//
// `add` replaces an existing block or prepends a new one, so re-running a
// release job never duplicates it. `strip` removes it again: the release body
// also feeds latest.json `notes` (the in-app "What's new"), which must stay
// the Release Please notes alone. The block is delimited by HTML comments so
// it is found by marker, never by matching its visible text.
import fs from "node:fs";
import { pathToFileURL } from "node:url";

// The workflow passes $GITHUB_REPOSITORY so a fork links to its own releases.
export const DEFAULT_REPO = "s3ntin3l8/mullion-helper";

// These asset names are a contract: the Mullion dashboard and the Mullion
// release notes link to them. Never remove one.
export const STABLE_ASSETS = Object.freeze({
  windows: "mullion-setup-x64.exe",
  macos: "mullion-arm64.dmg",
});

// Pre-rename names. Still uploaded as aliases (links in already-published
// release notes use them) but never linked from a new Download block.
export const ALIAS_ASSETS = Object.freeze({
  windows: "mullion-helper-setup-x64.exe",
  macos: "mullion-helper-arm64.dmg",
});

export const BLOCK_START = "<!-- mullion-helper:download:start -->";
export const BLOCK_END = "<!-- mullion-helper:download:end -->";

export function downloadBlock(repo = DEFAULT_REPO) {
  const url = `https://github.com/${repo}`;
  const latest = (name) => `${url}/releases/latest/download/${name}`;
  return [
    BLOCK_START,
    "## Download",
    "",
    "The Mullion desktop app installs and pairs this computer with Mullion, shows agent status in the tray or menu bar, and runs the optional SSH bridge.",
    "",
    `- [Mullion for macOS (Apple silicon)](${latest(STABLE_ASSETS.macos)})`,
    `- [Mullion for Windows (x64)](${latest(STABLE_ASSETS.windows)})`,
    "",
    `The macOS build is ad-hoc signed and the Windows build is unsigned, so Gatekeeper and SmartScreen warn on first launch until [#6](${url}/issues/6) lands.`,
    BLOCK_END,
  ].join("\n");
}

// The block plus the blank line that separates it from the original body.
const BLOCK_RE = new RegExp(`^${escape(BLOCK_START)}[\\s\\S]*?${escape(BLOCK_END)}(?:\\r?\\n){0,2}`);

function escape(text) {
  return text.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

export function stripDownloadBlock(body) {
  return body.replace(BLOCK_RE, "");
}

export function addDownloadBlock(body, repo = DEFAULT_REPO) {
  const block = downloadBlock(repo);
  const rest = stripDownloadBlock(body);
  return rest ? `${block}\n\n${rest}` : `${block}\n`;
}

function main(argv) {
  const repo = process.env.GITHUB_REPOSITORY || DEFAULT_REPO;
  const transform = { add: (body) => addDownloadBlock(body, repo), strip: stripDownloadBlock }[argv[2]];
  if (!transform || argv.length !== 3) {
    process.stderr.write("usage: release-download-block.mjs add|strip < body\n");
    return 2;
  }
  process.stdout.write(transform(fs.readFileSync(0, "utf8")));
  return 0;
}

if (import.meta.url === pathToFileURL(process.argv[1] ?? "").href) {
  process.exitCode = main(process.argv);
}
