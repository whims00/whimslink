// whimslink/src/lyrics/musixmatch.rs
//
// Musixmatch through its app API, the way NodeLink does it: a throwaway user
// token (no account) and the `macro.subtitles.get` call, which returns synced
// lyrics, plain lyrics and the matched track in one request.

use super::{clean_metadata, parse_plain, parse_track_query, Line, Query, PROVIDER_MUSIXMATCH};
use crate::sources::common::http;
use serde_json::{json, Value};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tracing::{debug, warn};

const APP_ID: &str = "android-player-v1.0";
const TOKEN_TTL: Duration = Duration::from_secs(55);
const BASE: &str = "https://apic.musixmatch.com/ws/1.1";
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/142.0.0.0 Safari/537.36";

struct Auth {
    token: Option<(String, Instant)>,
    cookies: String,
    guid: String,
}

fn auth() -> &'static Mutex<Auth> {
    static CELL: std::sync::OnceLock<Mutex<Auth>> = std::sync::OnceLock::new();
    CELL.get_or_init(|| {
        Mutex::new(Auth {
            token: None,
            cookies: String::new(),
            guid: uuid::Uuid::new_v4().to_string(),
        })
    })
}

/// "a=1; Path=/, b=2; Path=/" style headers reduced to "a=1; b=2".
fn cookie_pairs(set_cookie: &[String]) -> String {
    set_cookie
        .iter()
        .filter_map(|line| line.split(';').next())
        .map(str::trim)
        .filter(|pair| pair.contains('='))
        .collect::<Vec<_>>()
        .join("; ")
}

async fn fetch_token(auth: &mut Auth) -> Result<String, String> {
    let response = http()
        .get(format!("{BASE}/token.get"))
        .query(&[("app_id", APP_ID)])
        .header("accept", "*/*")
        .header("user-agent", USER_AGENT)
        .send()
        .await
        .map_err(|error| format!("Musixmatch token request failed: {error}"))?;
    let cookies: Vec<String> = response
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|value| value.to_str().ok().map(str::to_owned))
        .collect();
    if !cookies.is_empty() {
        auth.cookies = cookie_pairs(&cookies);
    }
    let body: Value = response
        .json()
        .await
        .map_err(|error| format!("Musixmatch sent an unreadable token response: {error}"))?;
    if body["message"]["header"]["status_code"].as_i64() != Some(200) {
        return Err(format!(
            "Musixmatch refused a token: {}",
            body["message"]["header"]["hint"]
                .as_str()
                .unwrap_or("unknown reason")
        ));
    }
    body["message"]["body"]["user_token"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| "Musixmatch sent no token".to_string())
}

/// One API call. A rejected token (401/403) is replaced once and the call retried.
async fn request(endpoint: &str, params: &[(&str, String)]) -> Option<Value> {
    for attempt in 0..2 {
        let (token, cookies, guid) = {
            let mut guard = auth().lock().await;
            let fresh = guard
                .token
                .as_ref()
                .filter(|(_, at)| at.elapsed() < TOKEN_TTL)
                .map(|(t, _)| t.clone());
            let token = match fresh {
                Some(token) => token,
                None => match fetch_token(&mut guard).await {
                    Ok(token) => {
                        guard.token = Some((token.clone(), Instant::now()));
                        token
                    }
                    Err(error) => {
                        warn!(tag = "lyrics", "{error}");
                        return None;
                    }
                },
            };
            (token, guard.cookies.clone(), guard.guid.clone())
        };
        let mut query: Vec<(&str, String)> = params.to_vec();
        query.push(("app_id", APP_ID.into()));
        query.push(("usertoken", token));
        query.push(("guid", guid));
        let mut builder = http()
            .get(format!("{BASE}/{endpoint}"))
            .query(&query)
            .header("accept", "application/json")
            .header("user-agent", USER_AGENT);
        if !cookies.is_empty() {
            builder = builder.header("cookie", cookies);
        }
        let response = builder.send().await.ok()?;
        let http_status = response.status().as_u16();
        let body: Value = response.json().await.ok()?;
        let api_status = body["message"]["header"]["status_code"]
            .as_i64()
            .unwrap_or(0);
        if matches!(http_status, 401 | 403) || matches!(api_status, 401 | 403) {
            debug!(
                tag = "lyrics",
                "Musixmatch rejected the token, getting a new one."
            );
            auth().lock().await.token = None;
            if attempt == 0 {
                continue;
            }
            return None;
        }
        if http_status == 200 && api_status == 200 {
            return Some(body["message"]["body"].clone());
        }
        return None;
    }
    None
}

/// The `mxm` subtitle format: `[{"text": "...", "time": {"total": 12.34}}, ...]`.
fn parse_subtitles(body: &str) -> Option<Vec<Line>> {
    let parsed: Value = serde_json::from_str(body).ok()?;
    let items = parsed
        .as_array()
        .or_else(|| parsed["subtitle"].as_array())?;
    let mut lines: Vec<Line> = items
        .iter()
        .map(|item| Line {
            text: item["text"].as_str().unwrap_or("").to_string(),
            time: (item["time"]["total"].as_f64().unwrap_or(0.0) * 1000.0).round() as u64,
            duration: (item["time"]["duration"].as_f64().unwrap_or(0.0) * 1000.0).round() as u64,
            instrumental: false,
        })
        .collect();
    if lines.is_empty() {
        return None;
    }
    // Most responses carry no durations, so derive them from the next line.
    let starts: Vec<u64> = lines.iter().map(|l| l.time).collect();
    for (index, line) in lines.iter_mut().enumerate() {
        if line.duration == 0 {
            if let Some(next) = starts.get(index + 1).filter(|next| **next > line.time) {
                line.duration = next - line.time;
            }
        }
    }
    Some(lines)
}

/// Plain lyrics without Musixmatch's "NOT for Commercial use" footer.
fn plain_lines(lyrics: &str) -> Vec<Line> {
    let body: String = lyrics
        .lines()
        .take_while(|line| !line.trim_start().starts_with("*******"))
        .collect::<Vec<_>>()
        .join("\n");
    parse_plain(&body)
}

struct Found {
    subtitles: Option<Vec<Line>>,
    lyrics: Option<String>,
    track_name: String,
}

fn from_macro(body: &Value) -> Option<Found> {
    let calls = &body["macro_calls"];
    let lyrics = calls["track.lyrics.get"]["message"]["body"]["lyrics"]["lyrics_body"]
        .as_str()
        .filter(|s| !s.is_empty());
    let subtitles = calls["track.subtitles.get"]["message"]["body"]["subtitle_list"][0]["subtitle"]
        ["subtitle_body"]
        .as_str()
        .and_then(parse_subtitles);
    if lyrics.is_none() && subtitles.is_none() {
        return None;
    }
    Some(Found {
        subtitles,
        lyrics: lyrics.map(str::to_owned),
        track_name: calls["matcher.track.get"]["message"]["body"]["track"]["track_name"]
            .as_str()
            .unwrap_or("Unknown")
            .to_string(),
    })
}

async fn macro_lookup(title: &str, artist: Option<&str>) -> Option<Found> {
    let mut params = vec![
        ("format", "json".to_string()),
        ("namespace", "lyrics_richsynched".to_string()),
        ("subtitle_format", "mxm".to_string()),
        ("q_track", title.to_string()),
    ];
    if let Some(artist) = artist {
        params.push(("q_artist", artist.to_string()));
    }
    from_macro(&request("macro.subtitles.get", &params).await?)
}

/// Best search hit: exact or contained title and artist, then track rating.
fn best_track(list: &[Value], title: &str, artist: Option<&str>) -> Option<Value> {
    let title = title.to_lowercase();
    let artist = artist.map(str::to_lowercase);
    let score = |track: &Value| {
        let name = track["track_name"].as_str().unwrap_or("").to_lowercase();
        let by = track["artist_name"].as_str().unwrap_or("").to_lowercase();
        let mut score = track["track_rating"].as_f64().unwrap_or(0.0) / 10.0;
        if name == title {
            score += 100.0;
        } else if name.contains(&title) {
            score += 50.0;
        } else if title.contains(&name) {
            score += 30.0;
        }
        if let Some(artist) = &artist {
            if &by == artist {
                score += 100.0;
            } else if by.contains(artist.as_str()) {
                score += 50.0;
            } else if artist.contains(by.as_str()) {
                score += 30.0;
            }
        }
        score
    };
    list.iter()
        .filter_map(|item| item.get("track"))
        .max_by(|a, b| {
            score(a)
                .partial_cmp(&score(b))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .cloned()
}

async fn search_lookup(title: &str, artist: Option<&str>) -> Option<Found> {
    let mut params = vec![
        ("page_size", "3".to_string()),
        ("page", "1".to_string()),
        ("s_track_rating", "desc".to_string()),
        ("q_track", title.to_string()),
    ];
    if let Some(artist) = artist {
        params.push(("q_artist", artist.to_string()));
    }
    let body = request("track.search", &params).await?;
    let track = best_track(body["track_list"].as_array()?, title, artist)?;
    let id = track["track_id"].as_i64()?.to_string();
    let subtitles = request(
        "track.subtitle.get",
        &[
            ("track_id", id.clone()),
            ("subtitle_format", "mxm".to_string()),
        ],
    )
    .await
    .and_then(|b| {
        b["subtitle"]["subtitle_body"]
            .as_str()
            .and_then(parse_subtitles)
    });
    let lyrics = request("track.lyrics.get", &[("track_id", id)])
        .await
        .and_then(|b| {
            b["lyrics"]["lyrics_body"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        });
    if subtitles.is_none() && lyrics.is_none() {
        return None;
    }
    Some(Found {
        subtitles,
        lyrics,
        track_name: track["track_name"]
            .as_str()
            .unwrap_or("Unknown")
            .to_string(),
    })
}

fn to_result(found: Found) -> Value {
    let (synced, lines) = match found.subtitles {
        Some(lines) => (true, lines),
        None => (
            false,
            found.lyrics.as_deref().map(plain_lines).unwrap_or_default(),
        ),
    };
    if lines.is_empty() {
        return json!({"loadType": "empty", "data": {}});
    }
    json!({
        "loadType": "lyrics",
        "data": {
            "name": found.track_name,
            "synced": synced,
            "lines": lines.iter().map(Line::to_json).collect::<Vec<_>>(),
            "provider": PROVIDER_MUSIXMATCH,
        }
    })
}

pub async fn load(query: &Query) -> Value {
    let (parsed_artist, parsed_title) = parse_track_query(&query.title);
    let (artist, title) = match parsed_artist {
        Some(artist) => (artist, parsed_title),
        None => (
            clean_metadata(&query.author, false),
            clean_metadata(&query.title, true),
        ),
    };
    let artist = Some(artist).filter(|a| !a.is_empty());
    if title.is_empty() {
        return json!({"loadType": "empty", "data": {}});
    }
    let found = match macro_lookup(&title, artist.as_deref()).await {
        Some(found) => Some(found),
        None => match macro_lookup(&title, None).await {
            Some(found) => Some(found),
            None => search_lookup(&title, artist.as_deref()).await,
        },
    };
    match found {
        Some(found) => to_result(found),
        None => json!({"loadType": "empty", "data": {}}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subtitles_are_read_in_milliseconds_with_derived_durations() {
        let body = r#"[{"text":"one","time":{"total":1.5}},{"text":"two","time":{"total":4.0}},{"text":"three","time":{"total":9.25}}]"#;
        let lines = parse_subtitles(body).unwrap();
        let summary: Vec<(u64, u64)> = lines.iter().map(|l| (l.time, l.duration)).collect();
        assert_eq!(summary, [(1_500, 2_500), (4_000, 5_250), (9_250, 0)]);
        // The wrapped shape is accepted too, garbage is not.
        assert!(parse_subtitles(r#"{"subtitle":[{"text":"a","time":{"total":1}}]}"#).is_some());
        assert!(parse_subtitles("nope").is_none());
        assert!(parse_subtitles("[]").is_none());
    }

    #[test]
    fn a_macro_response_gives_subtitles_lyrics_and_the_track_name() {
        let subtitle_body = r#"[{"text":"hi","time":{"total":1.0}}]"#;
        let body = json!({"macro_calls": {
            "matcher.track.get": {"message": {"body": {"track": {"track_name": "Song"}}}},
            "track.lyrics.get": {"message": {"body": {"lyrics": {"lyrics_body": "a\nb\n\n******* This Lyrics is NOT for Commercial use *******\n(1409)"}}}},
            "track.subtitles.get": {"message": {"body": {"subtitle_list": [{"subtitle": {"subtitle_body": subtitle_body}}]}}}
        }});
        let found = from_macro(&body).unwrap();
        assert_eq!(found.track_name, "Song");
        let result = to_result(found);
        assert_eq!(result["data"]["synced"], true);
        assert_eq!(result["data"]["provider"], "musixmatch");
        assert!(from_macro(&json!({"macro_calls": {}})).is_none());
    }

    #[test]
    fn plain_lyrics_drop_the_commercial_use_footer() {
        let lines = plain_lines(
            "first\nsecond\n\n******* This Lyrics is NOT for Commercial use *******\n(1409617842)",
        );
        assert_eq!(
            lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(),
            ["first", "second"]
        );
        let result = to_result(Found {
            subtitles: None,
            lyrics: Some("a\nb".into()),
            track_name: "T".into(),
        });
        assert_eq!(result["data"]["synced"], false);
    }

    #[test]
    fn the_best_search_hit_wins_on_title_and_artist() {
        let list = vec![
            json!({"track": {"track_name": "Other Song", "artist_name": "Someone", "track_rating": 90}}),
            json!({"track": {"track_name": "My Song", "artist_name": "Real Artist", "track_rating": 10, "track_id": 7}}),
            json!({"track": {"track_name": "My Song (Live)", "artist_name": "Real Artist", "track_rating": 50}}),
        ];
        let best = best_track(&list, "my song", Some("real artist")).unwrap();
        assert_eq!(best["track_id"], 7);
        assert!(best_track(&[], "x", None).is_none());
    }

    #[test]
    fn cookies_are_reduced_to_name_value_pairs() {
        let headers = vec![
            "a=1; Path=/; HttpOnly".to_string(),
            "b=2; Max-Age=60".to_string(),
            "junk".to_string(),
        ];
        assert_eq!(cookie_pairs(&headers), "a=1; b=2");
    }
}
