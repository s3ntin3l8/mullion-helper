import { describe, expect, it } from "vitest";
import vectors from "../src-tauri/fixtures/pairing-link-vectors.json";
import { normalizePairingOrigin, PAIRING_CODE_PATTERN, parsePairingLink } from "./test/reference/pairing-link";

// The Rust parser (src-tauri/src/pairing_link.rs) is table-tested against the
// same fixture. Running it through the vendored upstream reference here means
// the fixture can't silently drift from upstream semantics.
describe("pairing link fixture parity with the upstream reference parser", () => {
  it.each(vectors.links.map((vector) => [vector.name, vector] as const))("link: %s", (_name, vector) => {
    expect(parsePairingLink(vector.input)).toEqual(vector.expected);
  });

  it.each(vectors.parts.map((vector) => [vector.name, vector] as const))("parts: %s", (_name, vector) => {
    const origin = normalizePairingOrigin(vector.server_url.trim());
    const code = vector.code.trim();
    const parsed = origin !== null && PAIRING_CODE_PATTERN.test(code) ? { url: origin, code } : null;
    expect(parsed).toEqual(vector.expected);
  });

  it("covers both accepted and rejected inputs", () => {
    expect(vectors.links.some((vector) => vector.expected === null)).toBe(true);
    expect(vectors.links.some((vector) => vector.expected !== null)).toBe(true);
  });
});
