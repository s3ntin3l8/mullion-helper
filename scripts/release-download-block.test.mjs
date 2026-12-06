// @vitest-environment node
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import { describe, expect, it } from "vitest";
import {
  addDownloadBlock, BLOCK_END, BLOCK_START, downloadBlock, ALIAS_ASSETS, STABLE_ASSETS, stripDownloadBlock,
} from "./release-download-block.mjs";

const NOTES = "## [0.1.17](https://x/compare/a...b) (2026-12-01)\n\n### Bug Fixes\n\n* fix a thing ([#1](https://x/1))\n";
const CRLF_NOTES = NOTES.replace(/\n/g, "\r\n");

describe("release download block", () => {
  it("prepends the block with both stable latest-download links", () => {
    const body = addDownloadBlock(NOTES);
    expect(body.startsWith(`${BLOCK_START}\n## Download\n`)).toBe(true);
    expect(body.endsWith(`${BLOCK_END}\n\n${NOTES}`)).toBe(true);
    expect(body).toContain("[Mullion for Windows (x64)](https://github.com/s3ntin3l8/mullion-helper/releases/latest/download/mullion-setup-x64.exe)");
    expect(body).toContain("[Mullion for macOS (Apple silicon)](https://github.com/s3ntin3l8/mullion-helper/releases/latest/download/mullion-arm64.dmg)");
    expect(body).toContain("The Mullion desktop app");
    expect(body).not.toContain("latest/download/mullion-helper-");
    expect(body).toMatch(/ad-hoc signed.*unsigned/);
  });

  it("is idempotent when the release job re-runs", () => {
    expect(addDownloadBlock(addDownloadBlock(NOTES))).toBe(addDownloadBlock(NOTES));
    expect(addDownloadBlock(addDownloadBlock(CRLF_NOTES))).toBe(addDownloadBlock(CRLF_NOTES));
  });

  it("replaces an outdated block instead of stacking a second one", () => {
    const stale = `${BLOCK_START}\nold text\n${BLOCK_END}\n\n${NOTES}`;
    expect(addDownloadBlock(stale)).toBe(addDownloadBlock(NOTES));
  });

  it("strips back to the exact original notes for latest.json", () => {
    expect(stripDownloadBlock(addDownloadBlock(NOTES))).toBe(NOTES);
    expect(stripDownloadBlock(addDownloadBlock(CRLF_NOTES))).toBe(CRLF_NOTES);
    expect(stripDownloadBlock(NOTES)).toBe(NOTES);
    expect(stripDownloadBlock(addDownloadBlock(""))).toBe("");
  });

  it("strips a block GitHub re-saved with CRLF line endings", () => {
    const edited = addDownloadBlock(NOTES).replace(/\n/g, "\r\n");
    expect(stripDownloadBlock(edited)).toBe(CRLF_NOTES);
  });

  it("only treats a block at the very top as its own", () => {
    const quoted = `Intro\n\n${downloadBlock()}\n`;
    expect(stripDownloadBlock(quoted)).toBe(quoted);
  });

  it("works as a stdin/stdout filter", () => {
    const run = (mode, input) => execFileSync("node", ["scripts/release-download-block.mjs", mode], {
      input, encoding: "utf8", env: { ...process.env, GITHUB_REPOSITORY: "s3ntin3l8/mullion-helper" },
    });
    const added = run("add", NOTES);
    expect(added).toBe(addDownloadBlock(NOTES));
    expect(run("strip", added)).toBe(NOTES);
  });

  it("links a fork's own releases when given its repository", () => {
    const body = addDownloadBlock(NOTES, "someone/fork");
    expect(body).toContain("https://github.com/someone/fork/releases/latest/download/mullion-arm64.dmg");
    expect(body).not.toContain("s3ntin3l8");
    expect(stripDownloadBlock(body)).toBe(NOTES);
  });

  // The stable names are linked from the Mullion dashboard and release notes;
  // the workflow, the README and the release block must all agree on them.
  it("keeps the stable asset names in sync with the workflow and README", () => {
    expect(STABLE_ASSETS).toEqual({ windows: "mullion-setup-x64.exe", macos: "mullion-arm64.dmg" });
    expect(ALIAS_ASSETS).toEqual({ windows: "mullion-helper-setup-x64.exe", macos: "mullion-helper-arm64.dmg" });
    const workflow = fs.readFileSync(".github/workflows/release-please.yml", "utf8");
    const readme = fs.readFileSync("README.md", "utf8");
    for (const name of Object.values(STABLE_ASSETS)) {
      expect(workflow).toContain(`stable_name: ${name}`);
    }
    // The README links the stable names (0.1.21 is the first release that
    // carries them).
    for (const name of Object.values(STABLE_ASSETS)) {
      expect(readme).toContain(`releases/latest/download/${name}`);
    }
    expect(readme).not.toContain("releases/latest/download/mullion-helper-");
    // Old names stay uploaded as aliases (published release notes link them)
    // and are uploaded alongside the stable copy.
    for (const name of Object.values(ALIAS_ASSETS)) {
      expect(workflow).toContain(`alias_name: ${name}`);
    }
    expect(workflow).toMatch(/gh release upload "\$TAG" "stable-installer\/\$STABLE_NAME" "stable-installer\/\$ALIAS_NAME"/);
  });
});
