// whimslink/src/lyrics/deezer.rs
//
// Deezer lyrics through the same anonymous GraphQL endpoint the website uses,
// as NodeLink does. These are often synced to the line, and sometimes to the
// word.

use super::{clean_metadata, parse_plain, Line, Query, PROVIDER_DEEZER};
use crate::sources::common::http;
use serde_json::{json, Value};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tracing::warn;

const JWT_TTL: Duration = Duration::from_secs(300);

const GRAPHQL: &str = "query GetLyrics($trackId: String!) {
  track(trackId: $trackId) {
    id
    lyrics {
      id
      text
      ...SynchronizedWordByWordLines
      ...SynchronizedLines
      licence
      copyright
      writers
      __typename
    }
    __typename
  }
}

fragment SynchronizedWordByWordLines on Lyrics {
  id
  synchronizedWordByWordLines {
    start
    end
    words {
      start
      end
      word
      __typename
    }
    __typename
  }
  __typename
}

fragment SynchronizedLines on Lyrics {
  id
  synchronizedLines {
    lrcTimestamp
    line
    lineTranslated
    milliseconds
    duration
    __typename
  }
  __typename
}";

fn jwt_cache() -> &'static Mutex<Option<(String, Instant)>> {
    static CELL: std::sync::OnceLock<Mutex<Option<(String, Instant)>>> = std::sync::OnceLock::new();
    CELL.get_or_init(|| Mutex::new(None))
}

async fn jwt() -> Option<String> {
    let mut cache = jwt_cache().lock().await;
    if let Some((token, at)) = cache.as_ref() {
        if at.elapsed() < JWT_TTL {
            return Some(token.clone());
        }
    }
    let body: Value = http()
        .get("https://auth.deezer.com/login/anonymous?jo=p&rto=c")
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    let token = body["jwt"].as_str()?.to_string();
    *cache = Some((token.clone(), Instant::now()));
    Some(token)
}

/// Picks the Deezer track that best matches by title and artist.
fn best_candidate(items: &[Value], title: &str, author: &str) -> Option<String> {
    let title = clean_metadata(title, true).to_lowercase();
    let author = clean_metadata(author, false).to_lowercase();
    items
        .iter()
        .filter(|item| item["readable"].as_bool() != Some(false))
        .map(|item| {
            let name = clean_metadata(item["title"].as_str().unwrap_or(""), true).to_lowercase();
            let by = item["artist"]["name"].as_str().unwrap_or("").to_lowercase();
            let mut score = 0;
            if name == title {
                score += 2;
            } else if name.contains(&title) || title.contains(&name) {
                score += 1;
            }
            if by == author {
                score += 2;
            } else if by.contains(&author) || author.contains(&by) {
                score += 1;
            }
            (score, item)
        })
        // Both title and artist have to agree at least loosely.
        .filter(|(score, _)| *score >= 3)
        .max_by_key(|(score, _)| *score)
        .and_then(|(_, item)| item["id"].as_i64().map(|id| id.to_string()))
}

async fn track_id(query: &Query) -> Option<String> {
    if let (Some(id), true) = (&query.identifier, query.source_name == "deezer") {
        return Some(id.clone());
    }
    let search = format!("{} {}", query.title, query.author);
    let body: Value = http()
        .get("https://api.deezer.com/2.0/search/track")
        .query(&[("q", search.trim())])
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    best_candidate(body["data"].as_array()?, &query.title, &query.author)
}

/// Lines from the GraphQL `lyrics` object: word-timed first, then line-timed, then plain.
fn parse_lyrics(lyrics: &Value) -> Option<(bool, Vec<Line>)> {
    if let Some(words) = lyrics["synchronizedWordByWordLines"]
        .as_array()
        .filter(|l| !l.is_empty())
    {
        let lines: Vec<Line> = words
            .iter()
            .map(|line| {
                let start = line["start"].as_u64().unwrap_or(0);
                let end = line["end"].as_u64().unwrap_or(start);
                let text = line["words"]
                    .as_array()
                    .map(|w| {
                        w.iter()
                            .filter_map(|word| word["word"].as_str())
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                    .unwrap_or_default();
                Line {
                    text,
                    time: start,
                    duration: end.saturating_sub(start),
                    instrumental: false,
                }
            })
            .collect();
        return Some((true, lines));
    }
    if let Some(synced) = lyrics["synchronizedLines"]
        .as_array()
        .filter(|l| !l.is_empty())
    {
        let lines: Vec<Line> = synced
            .iter()
            .map(|line| Line {
                text: line["line"].as_str().unwrap_or("").to_string(),
                time: line["milliseconds"].as_u64().unwrap_or(0),
                duration: line["duration"].as_u64().unwrap_or(0),
                instrumental: false,
            })
            .collect();
        return Some((true, lines));
    }
    lyrics["text"]
        .as_str()
        .map(|text| (false, parse_plain(text)))
}

pub async fn load(query: &Query) -> Value {
    let empty = json!({"loadType": "empty", "data": {}});
    let Some(token) = jwt().await else {
        return empty;
    };
    let Some(id) = track_id(query).await else {
        return empty;
    };
    let response = http()
        .post("https://pipe.deezer.com/api")
        .bearer_auth(token)
        .json(
            &json!({"operationName": "GetLyrics", "variables": {"trackId": id}, "query": GRAPHQL}),
        )
        .send()
        .await;
    let body: Value = match response {
        Ok(response) => response.json().await.unwrap_or(Value::Null),
        Err(error) => {
            warn!(tag = "lyrics", "Deezer lyrics request failed: {error}");
            return empty;
        }
    };
    let lyrics = &body["data"]["track"]["lyrics"];
    if lyrics.is_null() {
        return empty;
    }
    match parse_lyrics(lyrics) {
        Some((synced, lines)) if !lines.is_empty() => json!({
            "loadType": "lyrics",
            "data": {
                "name": query.title,
                "synced": synced,
                "lines": lines.iter().map(Line::to_json).collect::<Vec<_>>(),
                "provider": PROVIDER_DEEZER,
            }
        }),
        _ => empty,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_timed_lyrics_win_over_line_timed_and_plain() {
        let lyrics = json!({
            "text": "plain",
            "synchronizedLines": [{"line": "line", "milliseconds": 1000, "duration": 500}],
            "synchronizedWordByWordLines": [{"start": 1000, "end": 3000, "words": [{"word": "Hello"}, {"word": "there"}]}]
        });
        let (synced, lines) = parse_lyrics(&lyrics).unwrap();
        assert!(synced);
        assert_eq!(
            (lines[0].text.as_str(), lines[0].time, lines[0].duration),
            ("Hello there", 1000, 2000)
        );
    }

    #[test]
    fn line_timed_and_plain_lyrics_are_handled() {
        let timed = json!({"synchronizedLines": [{"line": "a", "milliseconds": 500, "duration": 1500}, {"line": "b", "milliseconds": 2000, "duration": 1000}]});
        let (synced, lines) = parse_lyrics(&timed).unwrap();
        assert!(synced);
        assert_eq!(
            lines.iter().map(|l| l.time).collect::<Vec<_>>(),
            [500, 2000]
        );
        let (synced, lines) = parse_lyrics(&json!({"text": "one\ntwo"})).unwrap();
        assert!(!synced);
        assert_eq!(lines.len(), 2);
        assert!(parse_lyrics(&json!({})).is_none());
    }

    #[test]
    fn the_matching_deezer_track_is_chosen_by_title_and_artist() {
        let items = vec![
            json!({"id": 1, "title": "Song", "artist": {"name": "Cover Band"}}),
            json!({"id": 2, "title": "Song (Remastered)", "artist": {"name": "Real Artist"}}),
            json!({"id": 3, "title": "Song", "artist": {"name": "Real Artist"}, "readable": false}),
        ];
        assert_eq!(
            best_candidate(&items, "Song", "Real Artist").as_deref(),
            Some("2")
        );
        assert_eq!(best_candidate(&items, "Different", "Nobody"), None);
    }
}
