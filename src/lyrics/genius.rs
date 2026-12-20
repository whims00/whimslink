// whimslink/src/lyrics/genius.rs
//
// Genius, like NodeLink: search the public API for the song page, then read
// the lyrics out of the page's preloaded state. Plain lyrics, no timing.

use super::{clean_metadata, Line, Query, PROVIDER_GENIUS};
use crate::sources::common::http;
use regex::Regex;
use serde_json::{json, Value};
use std::sync::OnceLock;
use tracing::warn;

const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";

fn state_pattern() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    CELL.get_or_init(|| {
        Regex::new(r"(?s)<script[^>]*>\s*window\.__PRELOADED_STATE__\s*=\s*JSON\.parse\((.+?)\);\s*</script>").expect("valid regex")
    })
}

fn break_tag() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    CELL.get_or_init(|| Regex::new(r"(?i)<br\s*/?>").expect("valid regex"))
}

fn html_tag() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    CELL.get_or_init(|| Regex::new(r"<[^>]*>").expect("valid regex"))
}

/// Turns the quoted JavaScript string in `JSON.parse('...')` into its text.
fn unescape_js_string(literal: &str) -> Option<String> {
    let literal = literal.trim();
    let quote = literal.chars().next().filter(|c| *c == '\'' || *c == '"')?;
    let inner = literal.strip_prefix(quote)?.strip_suffix(quote)?;
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next()? {
            'n' => out.push('\n'),
            't' => out.push('\t'),
            'r' => out.push('\r'),
            'b' => out.push('\u{8}'),
            'f' => out.push('\u{c}'),
            '0' => out.push('\0'),
            'x' => {
                let hex: String = chars.by_ref().take(2).collect();
                out.push(char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?);
            }
            'u' => {
                let hex: String = chars.by_ref().take(4).collect();
                let unit = u32::from_str_radix(&hex, 16).ok()?;
                // A high surrogate must be followed by a low one.
                if (0xD800..0xDC00).contains(&unit) {
                    let mut ahead = chars.clone();
                    if ahead.next() == Some('\\') && ahead.next() == Some('u') {
                        let low_hex: String = ahead.by_ref().take(4).collect();
                        if let Ok(low) = u32::from_str_radix(&low_hex, 16) {
                            if (0xDC00..0xE000).contains(&low) {
                                chars = ahead;
                                out.push(char::from_u32(
                                    0x10000 + ((unit - 0xD800) << 10) + (low - 0xDC00),
                                )?);
                                continue;
                            }
                        }
                    }
                    return None;
                }
                out.push(char::from_u32(unit)?);
            }
            other => out.push(other),
        }
    }
    Some(out)
}

fn decode_entities(text: &str) -> String {
    text.replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn lyrics_lines(html: &str) -> Vec<Line> {
    let text = break_tag().replace_all(html, "\n");
    let text = html_tag().replace_all(&text, "");
    text.split('\n')
        .map(|line| decode_entities(line).trim().to_string())
        .filter(|line| !line.is_empty())
        .map(|text| Line {
            text,
            time: 0,
            duration: 0,
            instrumental: false,
        })
        .collect()
}

/// The first song hit in a `search/multi` response.
fn first_song_path(body: &Value) -> Option<String> {
    body["response"]["sections"]
        .as_array()?
        .iter()
        .filter(|section| section["type"].as_str() == Some("song"))
        .find_map(|section| {
            section["hits"][0]["result"]["path"]
                .as_str()
                .map(str::to_owned)
        })
}

fn lyrics_html(page: &str) -> Option<String> {
    let literal = state_pattern().captures(page)?.get(1)?.as_str();
    let state: Value = serde_json::from_str(&unescape_js_string(literal)?).ok()?;
    state["songPage"]["lyricsData"]["body"]["html"]
        .as_str()
        .map(str::to_owned)
}

pub async fn load(query: &Query) -> Value {
    let title = clean_metadata(&query.title, false);
    let author = clean_metadata(&query.author, false);
    let search = if !author.is_empty() && !title.to_lowercase().starts_with(&author.to_lowercase())
    {
        format!("{title} {author}")
    } else {
        title
    };
    let empty = json!({"loadType": "empty", "data": {}});
    let response = match http()
        .get("https://genius.com/api/search/multi")
        .query(&[("q", search.as_str())])
        .header("user-agent", USER_AGENT)
        .header("accept", "application/json, text/html;q=0.9, */*;q=0.8")
        .send()
        .await
    {
        Ok(response) if response.status().is_success() => response,
        Ok(response) => {
            return json!({"loadType": "error", "data": {"message": format!("Unexpected Genius search status code: {}", response.status().as_u16()), "severity": "fault"}});
        }
        Err(error) => {
            return json!({"loadType": "error", "data": {"message": error.to_string(), "severity": "fault"}})
        }
    };
    let Some(path) = response
        .json::<Value>()
        .await
        .ok()
        .as_ref()
        .and_then(first_song_path)
    else {
        return empty;
    };
    let page = match http()
        .get(format!("https://genius.com{path}"))
        .header("user-agent", USER_AGENT)
        .send()
        .await
    {
        Ok(response) if response.status().is_success() => response.text().await.unwrap_or_default(),
        Ok(response) => {
            return json!({"loadType": "error", "data": {"message": format!("Unexpected Genius page status code: {}", response.status().as_u16()), "severity": "fault"}});
        }
        Err(error) => {
            warn!(tag = "lyrics", "Genius page request failed: {error}");
            return json!({"loadType": "error", "data": {"message": error.to_string(), "severity": "fault"}});
        }
    };
    let lines = lyrics_html(&page)
        .map(|html| lyrics_lines(&html))
        .unwrap_or_default();
    if lines.is_empty() {
        return empty;
    }
    json!({
        "loadType": "lyrics",
        "data": {
            "name": "original",
            "synced": false,
            "lines": lines.iter().map(Line::to_json).collect::<Vec<_>>(),
            "provider": PROVIDER_GENIUS,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn js_string_literals_are_unescaped() {
        assert_eq!(
            unescape_js_string(r#"'{\"a\":\"it\'s\"}'"#).as_deref(),
            Some(r#"{"a":"it's"}"#)
        );
        assert_eq!(
            unescape_js_string(r"'line1\nline2\ttab\\'").as_deref(),
            Some("line1\nline2\ttab\\")
        );
        assert_eq!(
            unescape_js_string(r"'caf\u00e9 \x41'").as_deref(),
            Some("caf\u{e9} A")
        );
        // A surrogate pair becomes one character.
        assert_eq!(
            unescape_js_string(r"'\ud83c\udfb5'").as_deref(),
            Some("\u{1F3B5}")
        );
        assert_eq!(unescape_js_string("no quotes"), None);
        assert_eq!(unescape_js_string(r"'\ud83c broken'"), None);
    }

    #[test]
    fn lyrics_are_read_from_the_page_state() {
        let state = r#"{"songPage":{"lyricsData":{"body":{"html":"Hello &amp; welcome<br/>It&#x27;s me<br>\n<i>Second verse</i>"}}}}"#;
        let literal = format!(
            "'{}'",
            state
                .replace('\\', "\\\\")
                .replace('\'', "\\'")
                .replace('"', "\\\"")
        );
        let page = format!(
            "<html><script>window.__PRELOADED_STATE__ = JSON.parse({literal});</script></html>"
        );
        let html = lyrics_html(&page).expect("state found");
        let lines = lyrics_lines(&html);
        assert_eq!(
            lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(),
            ["Hello & welcome", "It's me", "Second verse"]
        );
        assert!(lyrics_html("<html>no state</html>").is_none());
    }

    #[test]
    fn the_first_song_hit_is_used_and_other_sections_are_skipped() {
        let body = json!({"response": {"sections": [
            {"type": "top_hit", "hits": [{"result": {"path": "/wrong"}}]},
            {"type": "song", "hits": []},
            {"type": "song", "hits": [{"result": {"path": "/Artist-song-lyrics"}}]}
        ]}});
        assert_eq!(
            first_song_path(&body).as_deref(),
            Some("/Artist-song-lyrics")
        );
        assert_eq!(
            first_song_path(&json!({"response": {"sections": []}})),
            None
        );
    }
}
