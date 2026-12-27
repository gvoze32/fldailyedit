//! The data a Next.js site embeds in the pages it renders (`__NEXT_DATA__`).
//! FotMob and Sofascore both publish their pages this way.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

// Two short patterns: one that also spans the data, a megabyte of it, is slow.
static DATA_START: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)<script\b[^>]*\bid=["']__NEXT_DATA__["'][^>]*>"#).expect("start pattern")
});
static DATA_END: LazyLock<Regex> =
    LazyLock::new(|| Regex::new("(?i)</script>").expect("end pattern"));

/// `props.pageProps` of a rendered page; `None` when the page embeds none (a
/// challenge, an error page, another layout).
pub(crate) fn page_props(page_html: &str) -> Option<Map<String, Value>> {
    let rest = &page_html[DATA_START.find(page_html)?.end()..];
    let raw = rest[..DATA_END.find(rest)?.start()].trim();
    let mut next_data: Value = serde_json::from_str(raw)
        .or_else(|_| serde_json::from_str(&html_escape::decode_html_entities(raw)))
        .ok()?;
    match next_data.get_mut("props")?.get_mut("pageProps")?.take() {
        Value::Object(props) => Some(props),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_props_are_read_from_plain_and_escaped_scripts() {
        let plain = r#"<html><body><script id="__NEXT_DATA__" type="application/json">{"props":{"pageProps":{"a":"x \u003c/script\u003e"}}}</script></body></html>"#;
        assert_eq!(page_props(plain).unwrap()["a"], "x </script>");
        let escaped = "<SCRIPT type='application/json' id='__NEXT_DATA__'>{&quot;props&quot;:{&quot;pageProps&quot;:{&quot;a&quot;:1}}}</SCRIPT>";
        assert_eq!(page_props(escaped).unwrap()["a"], 1);
    }

    #[test]
    fn pages_without_usable_props_yield_nothing() {
        for page in [
            "",
            "<html>Just a moment...</html>",
            r#"<script id="__NEXT_DATA__">not json</script>"#,
            r#"<script id="__NEXT_DATA__">{"props":{}}</script>"#,
            r#"<script id="__NEXT_DATA__">{"props":{"pageProps":[]}}</script>"#,
        ] {
            assert!(page_props(page).is_none(), "{page}");
        }
    }
}
