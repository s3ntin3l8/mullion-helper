//! Parser for the `mullion://pair?url=<origin>&code=<64 hex>` link the Mullion
//! dashboard shows under Settings → Hosts → Add host.
//!
//! The rules mirror the upstream reference parser
//! (`s3ntin3l8/mullion-session-manager` `src/shared/pairing-link.ts`, vendored
//! at `src/test/reference/pairing-link.ts`). Both are table-tested against the
//! same fixture, `fixtures/pairing-link-vectors.json`, so they can't drift
//! apart. Pure: no Tauri, no I/O, no logging.

use std::fmt;
use url::Url;

const CODE_LEN: usize = 64;

/// The one-time code from a pairing link. It must never reach a log line, the
/// webview, an event, an error message, a child process's argv or any `Debug`
/// output — so it has a redacting `Debug`, and deliberately no `Display`,
/// `Serialize` or `Clone`.
pub struct PairingCode(String);

impl PairingCode {
    /// The raw code, for handing to agent tooling on **stdin** only.
    // No production caller yet: the only `AgentTooling` wired in this version
    // never redeems. The real tooling (a later slice) is the intended user.
    #[allow(dead_code)]
    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for PairingCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("PairingCode(<redacted>)")
    }
}

/// A validated pairing link: the server's normalized origin and its code.
#[derive(Debug)]
pub struct PairingLink {
    pub origin: String,
    pub code: PairingCode,
}

/// Parses a full `mullion://pair?...` link. `None` for anything malformed.
pub fn parse_pairing_link(link: &str) -> Option<PairingLink> {
    let parsed = Url::parse(js_trim(link)).ok()?;
    // The url crate lowercases the scheme (as JS `URL` does) but keeps a
    // non-special scheme's host as written, so `mullion://PAIR` is refused —
    // the same as the reference's case-sensitive `hostname !== "pair"`. Only
    // the host is compared, like the reference: a port, userinfo, path or
    // fragment on the outer link is ignored.
    if parsed.scheme() != "mullion" || parsed.host_str() != Some("pair") {
        return None;
    }
    let pairs: Vec<(String, String)> = parsed.query_pairs().into_owned().collect();
    if pairs.len() != 2 {
        return None;
    }
    let value = |key: &str| {
        pairs
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    };
    let (url, code) = (value("url")?, value("code")?);
    build(url, code)
}

/// The paste fallback: a server URL and a code typed into two fields. Both are
/// trimmed, then held to exactly the same rules as a link's `url` and `code`.
pub fn parse_pairing_parts(server_url: &str, code: &str) -> Option<PairingLink> {
    build(js_trim(server_url), js_trim(code))
}

fn build(url: &str, code: &str) -> Option<PairingLink> {
    if !is_pairing_code(code) {
        return None;
    }
    let origin = normalize_pairing_origin(url)?;
    Some(PairingLink {
        origin,
        code: PairingCode(code.to_owned()),
    })
}

/// `^[0-9a-f]{64}$` — lowercase hex only, like the reference.
fn is_pairing_code(code: &str) -> bool {
    code.len() == CODE_LEN
        && code
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// An http(s) URL reduced to its origin; `None` for any other scheme, any
/// userinfo (even a username alone), or a malformed/empty URL.
fn normalize_pairing_origin(value: &str) -> Option<String> {
    if value.is_empty() {
        return None;
    }
    let url = Url::parse(value).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    // `https://:@host` has an empty username and `Some("")` password; JS
    // reports both as "" and accepts it, so an empty password counts as none.
    if !url.username().is_empty() || url.password().is_some_and(|password| !password.is_empty()) {
        return None;
    }
    Some(url.origin().ascii_serialization())
}

/// `String.prototype.trim`: ECMAScript WhiteSpace + LineTerminator. Unlike
/// Rust's `str::trim` it strips U+FEFF (a BOM) and keeps U+0085 (NEL).
fn js_trim(value: &str) -> &str {
    value.trim_matches(is_js_whitespace)
}

fn is_js_whitespace(character: char) -> bool {
    matches!(
        character,
        '\u{0009}'
            | '\u{000A}'
            | '\u{000B}'
            | '\u{000C}'
            | '\u{000D}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Deserialize)]
    struct Expected {
        url: String,
        code: String,
    }

    #[derive(Deserialize)]
    struct LinkVector {
        name: String,
        input: String,
        expected: Option<Expected>,
    }

    #[derive(Deserialize)]
    struct PartsVector {
        name: String,
        server_url: String,
        code: String,
        expected: Option<Expected>,
    }

    #[derive(Deserialize)]
    struct Vectors {
        links: Vec<LinkVector>,
        parts: Vec<PartsVector>,
    }

    fn vectors() -> Vectors {
        serde_json::from_str(include_str!("../fixtures/pairing-link-vectors.json")).unwrap()
    }

    fn check(name: &str, actual: Option<PairingLink>, expected: Option<Expected>) {
        match (actual, expected) {
            (None, None) => {}
            (Some(link), Some(expected)) => {
                assert_eq!(link.origin, expected.url, "{name}");
                assert_eq!(link.code.expose(), expected.code, "{name}");
            }
            (actual, expected) => panic!(
                "{name}: got {:?}, expected {}",
                actual.map(|link| link.origin),
                expected.map_or("rejection".to_string(), |expected| expected.url)
            ),
        }
    }

    // Low-entropy on purpose: detect-secrets flags random-looking hex.
    pub(crate) const CODE: &str =
        "c0dec0dec0dec0dec0dec0dec0dec0dec0dec0dec0dec0dec0dec0dec0dec0de";

    pub(crate) fn link_for(origin: &str) -> String {
        format!(
            "mullion://pair?url={}&code={CODE}",
            url::form_urlencoded::byte_serialize(origin.as_bytes()).collect::<String>()
        )
    }

    #[test]
    fn matches_every_link_vector_in_the_shared_fixture() {
        let vectors = vectors();
        assert!(vectors.links.len() > 40);
        for vector in vectors.links {
            check(
                &vector.name,
                parse_pairing_link(&vector.input),
                vector.expected,
            );
        }
    }

    #[test]
    fn matches_every_parts_vector_in_the_shared_fixture() {
        for vector in vectors().parts {
            check(
                &vector.name,
                parse_pairing_parts(&vector.server_url, &vector.code),
                vector.expected,
            );
        }
    }

    #[test]
    fn debug_output_never_contains_the_code() {
        let link = parse_pairing_link(&link_for("https://x.test")).unwrap();
        let debug = format!("{link:?} {:?} {:#?}", link.code, link);
        assert!(!debug.contains(CODE), "{debug}");
        assert!(debug.contains("PairingCode(<redacted>)"));
        assert!(debug.contains("https://x.test"));
    }

    #[test]
    fn js_trim_matches_ecmascript_whitespace() {
        assert_eq!(js_trim("\u{FEFF} a \u{3000}"), "a");
        assert_eq!(js_trim("\u{0085}a"), "\u{0085}a");
    }
}
