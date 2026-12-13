// whimslink/src/sources/spotify/pathfinder.rs
//
// Anonymous Spotify tokens are web-player tokens. The public Web API rate-limits
// them aggressively, so metadata is fetched through the same internal APIs the
// Spotify web player uses: Pathfinder (GraphQL) for resources and SpClient for
// ISRC enrichment. Official client-credentials tokens keep using the Web API.

use super::{auth::CachedToken, Metadata, MetadataOp, ProviderError, SpotifySource, TrackMetadata};
use crate::config::ResolveMode;
use reqwest::Method;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::task::JoinSet;

const PATHFINDER_URL: &str = "https://api-partner.spotify.com/pathfinder/v2/query";
const SPCLIENT_URL: &str = "https://spclient.wg.spotify.com/metadata/4/track";

const TRACK_QUERY: &str = "612585ae06ba435ad26369870deaae23b5c8800a256cd8a57e08eddc25a37294";
const ALBUM_QUERY: &str = "b9bfabef66ed756e5e13f68a942deb60bd4125ec1f1be8cc42769dc0259b4b10";
const PLAYLIST_QUERY: &str = "e4b2953f160e58e38ac025d79b5a9b3aceee5c4c716598e9830bfceb69faff5f";
const ARTIST_QUERY: &str = "ae0e2958a4ab645b35ca19ac04d0495ae12d9c5d7b7286217674801a9aab281a";
const SEARCH_QUERY: &str = "db61238974d27839a136c9dc02bfdbe3fab7635f21cf85976ebff9a1ee281345";

const PAGE_SIZE: usize = 100;

/// Offsets of every page after the first. Used to fetch the remaining pages of
/// a large playlist or album concurrently instead of one round-trip at a time.
fn page_offsets(total: usize) -> Vec<usize> {
    if total <= PAGE_SIZE {
        return Vec::new();
    }
    (1..)
        .map(|page| page * PAGE_SIZE)
        .take_while(|offset| *offset < total)
        .collect()
}
const SEARCH_LIMIT: usize = 10;

impl SpotifySource {
    pub(super) async fn internal_metadata(
        &self,
        operation: &MetadataOp,
        token: &CachedToken,
    ) -> Result<Metadata, ProviderError> {
        match operation {
            MetadataOp::Track(id) => {
                let mut track = self.internal_track(id, token).await?;
                self.enrich_isrcs(token, std::slice::from_mut(&mut track), 1)
                    .await;
                Ok(Metadata::Track(track))
            }
            MetadataOp::Album(id) => self.internal_album(id, token).await,
            MetadataOp::Playlist(id) => self.internal_playlist(id, token).await,
            MetadataOp::Artist(id) => self.internal_artist(id, token).await,
            MetadataOp::Search(query) => self.internal_search(query, token).await,
        }
    }

    async fn internal_track(
        &self,
        id: &str,
        token: &CachedToken,
    ) -> Result<TrackMetadata, ProviderError> {
        let data = self
            .pathfinder(
                "getTrack",
                TRACK_QUERY,
                json!({ "uri": format!("spotify:track:{id}") }),
                token,
            )
            .await?;
        let track = object(&data, "trackUnion", "track")?;
        let track: InternalTrack = serde_json::from_value(track.clone()).map_err(|error| {
            ProviderError::Fatal(format!(
                "Spotify returned an invalid track payload: {error}"
            ))
        })?;
        track
            .into_metadata()
            .ok_or_else(|| ProviderError::Fatal("Spotify track was not playable.".into()))
    }

    async fn internal_album(
        &self,
        id: &str,
        token: &CachedToken,
    ) -> Result<Metadata, ProviderError> {
        let first = self.album_page(id, 0, token).await?;
        let name = first.name.clone().filter(|value| !value.trim().is_empty());
        let artwork = first.cover_art.as_ref().and_then(pick_largest);
        let release_date = first.date.as_ref().and_then(date_string);
        let total = first.tracks_v2.as_ref().and_then(|page| page.total_count);

        let mut pages = vec![(0usize, first)];
        if let Some(total) = total {
            if total > PAGE_SIZE {
                let offsets = page_offsets(total);
                let mut fetched = self.fetch_album_pages(id, offsets, token).await?;
                fetched.sort_by_key(|(offset, _)| *offset);
                pages.extend(fetched);
            }
        } else {
            let first_count = pages[0]
                .1
                .tracks_v2
                .as_ref()
                .map_or(0, |page| page.items.len());
            let mut offset = first_count;
            while first_count > 0 && offset % PAGE_SIZE == 0 {
                let page = self.album_page(id, offset, token).await?;
                let count = page.tracks_v2.as_ref().map_or(0, |page| page.items.len());
                pages.push((offset, page));
                if count < PAGE_SIZE {
                    break;
                }
                offset += count;
            }
        }

        let mut tracks = Vec::new();
        for (_, album) in pages {
            let Some(page) = album.tracks_v2 else {
                continue;
            };
            for item in page.items {
                let Some(mut track) = item.track.and_then(InternalTrack::into_metadata) else {
                    continue;
                };
                if track.album_name.is_none() {
                    track.album_name = album.name.clone();
                }
                if track.release_date.is_none() {
                    track.release_date = release_date.clone();
                }
                if track.artwork_url.is_none() {
                    track.artwork_url = artwork.clone();
                }
                tracks.push(track);
            }
        }

        if tracks.is_empty() {
            return Err(ProviderError::Fatal(
                "Spotify album did not contain any playable tracks.".into(),
            ));
        }
        self.enrich_isrcs(token, &mut tracks, self.isrc_budget())
            .await;
        Ok(Metadata::Collection {
            name: name.unwrap_or_else(|| "Spotify album".into()),
            tracks,
        })
    }

    async fn album_page(
        &self,
        id: &str,
        offset: usize,
        token: &CachedToken,
    ) -> Result<InternalAlbum, ProviderError> {
        let data = self
            .pathfinder(
                "getAlbum",
                ALBUM_QUERY,
                json!({
                    "uri": format!("spotify:album:{id}"),
                    "locale": "en",
                    "offset": offset,
                    "limit": PAGE_SIZE
                }),
                token,
            )
            .await?;
        let album = object(&data, "albumUnion", "album")?;
        serde_json::from_value(album.clone()).map_err(|error| {
            ProviderError::Fatal(format!(
                "Spotify returned an invalid album payload: {error}"
            ))
        })
    }

    async fn fetch_album_pages(
        &self,
        id: &str,
        offsets: Vec<usize>,
        token: &CachedToken,
    ) -> Result<Vec<(usize, InternalAlbum)>, ProviderError> {
        let concurrency = self.settings.concurrency.max(1);
        let id = id.to_string();
        let mut pages = Vec::with_capacity(offsets.len());
        for chunk in offsets.chunks(concurrency) {
            let mut tasks = JoinSet::new();
            for offset in chunk.iter().copied() {
                let source = self.clone();
                let token = token.clone();
                let id = id.clone();
                tasks.spawn(async move { (offset, source.album_page(&id, offset, &token).await) });
            }
            while let Some(joined) = tasks.join_next().await {
                match joined {
                    Ok((offset, Ok(page))) => pages.push((offset, page)),
                    Ok((_, Err(error))) => return Err(error),
                    Err(error) => {
                        return Err(ProviderError::Fatal(format!(
                            "Spotify album page task failed: {error}"
                        )))
                    }
                }
            }
        }
        Ok(pages)
    }

    async fn internal_playlist(
        &self,
        id: &str,
        token: &CachedToken,
    ) -> Result<Metadata, ProviderError> {
        let first = self.playlist_page(id, 0, token).await?;
        let name = first.name.clone().filter(|value| !value.trim().is_empty());
        let artwork = first
            .images
            .as_ref()
            .and_then(|images| images.items.first())
            .and_then(|image| pick_largest_sources(&image.sources));
        let total = first.content.as_ref().and_then(|page| page.total_count);

        let mut pages = vec![(0usize, first)];
        if let Some(total) = total {
            if total > PAGE_SIZE {
                let offsets = page_offsets(total);
                let mut fetched = self.fetch_playlist_pages(id, offsets, token).await?;
                fetched.sort_by_key(|(offset, _)| *offset);
                pages.extend(fetched);
            }
        } else {
            // Total was not advertised: walk pages until a short one.
            let first_count = pages[0]
                .1
                .content
                .as_ref()
                .map_or(0, |page| page.items.len());
            let mut offset = first_count;
            while first_count > 0 && offset % PAGE_SIZE == 0 {
                let page = self.playlist_page(id, offset, token).await?;
                let count = page.content.as_ref().map_or(0, |page| page.items.len());
                pages.push((offset, page));
                if count < PAGE_SIZE {
                    break;
                }
                offset += count;
            }
        }

        let mut tracks = Vec::new();
        for (_, playlist) in pages {
            let Some(page) = playlist.content else {
                continue;
            };
            for item in page.items {
                let Some(mut track) = item
                    .item_v2
                    .or(item.item_v3)
                    .and_then(|item| item.data)
                    .and_then(InternalTrack::into_metadata)
                else {
                    continue;
                };
                if track.artwork_url.is_none() {
                    track.artwork_url = artwork.clone();
                }
                tracks.push(track);
            }
        }

        if tracks.is_empty() {
            return Err(ProviderError::Fatal(
                "Spotify playlist did not contain any playable tracks.".into(),
            ));
        }
        self.enrich_isrcs(token, &mut tracks, self.isrc_budget())
            .await;
        Ok(Metadata::Collection {
            name: name.unwrap_or_else(|| "Spotify playlist".into()),
            tracks,
        })
    }

    async fn playlist_page(
        &self,
        id: &str,
        offset: usize,
        token: &CachedToken,
    ) -> Result<InternalPlaylist, ProviderError> {
        let data = self
            .pathfinder(
                "fetchPlaylist",
                PLAYLIST_QUERY,
                json!({
                    "uri": format!("spotify:playlist:{id}"),
                    "offset": offset,
                    "limit": PAGE_SIZE,
                    "enableWatchFeedEntrypoint": false
                }),
                token,
            )
            .await?;
        let playlist = object(&data, "playlistV2", "playlist")?;
        serde_json::from_value(playlist.clone()).map_err(|error| {
            ProviderError::Fatal(format!(
                "Spotify returned an invalid playlist payload: {error}"
            ))
        })
    }

    /// Fetches playlist pages concurrently, bounded by the global resolve
    /// concurrency. This turns a large playlist from one round-trip per page
    /// into roughly one round-trip total.
    async fn fetch_playlist_pages(
        &self,
        id: &str,
        offsets: Vec<usize>,
        token: &CachedToken,
    ) -> Result<Vec<(usize, InternalPlaylist)>, ProviderError> {
        let concurrency = self.settings.concurrency.max(1);
        let id = id.to_string();
        let mut pages = Vec::with_capacity(offsets.len());
        for chunk in offsets.chunks(concurrency) {
            let mut tasks = JoinSet::new();
            for offset in chunk.iter().copied() {
                let source = self.clone();
                let token = token.clone();
                let id = id.clone();
                tasks.spawn(
                    async move { (offset, source.playlist_page(&id, offset, &token).await) },
                );
            }
            while let Some(joined) = tasks.join_next().await {
                match joined {
                    Ok((offset, Ok(page))) => pages.push((offset, page)),
                    Ok((_, Err(error))) => return Err(error),
                    Err(error) => {
                        return Err(ProviderError::Fatal(format!(
                            "Spotify playlist page task failed: {error}"
                        )))
                    }
                }
            }
        }
        Ok(pages)
    }

    async fn internal_artist(
        &self,
        id: &str,
        token: &CachedToken,
    ) -> Result<Metadata, ProviderError> {
        let data = self
            .pathfinder(
                "queryArtistOverview",
                ARTIST_QUERY,
                json!({
                    "uri": format!("spotify:artist:{id}"),
                    "locale": "en",
                    "includePrerelease": false
                }),
                token,
            )
            .await?;
        let artist = object(&data, "artistUnion", "artist")?;
        let artist: InternalArtist = serde_json::from_value(artist.clone()).map_err(|error| {
            ProviderError::Fatal(format!(
                "Spotify returned an invalid artist payload: {error}"
            ))
        })?;

        let name = artist
            .profile
            .and_then(|profile| profile.name)
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "Spotify artist".into());
        let mut tracks = artist
            .discography
            .and_then(|discography| discography.top_tracks)
            .map(|top| {
                top.items
                    .into_iter()
                    .filter_map(|item| item.track.and_then(InternalTrack::into_metadata))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        if tracks.is_empty() {
            return Err(ProviderError::Fatal(format!(
                "Spotify artist \"{name}\" did not have any playable top tracks."
            )));
        }

        self.enrich_isrcs(token, &mut tracks, self.isrc_budget())
            .await;
        Ok(Metadata::Collection {
            name: format!("{name}'s Top Tracks"),
            tracks,
        })
    }

    async fn internal_search(
        &self,
        query: &str,
        token: &CachedToken,
    ) -> Result<Metadata, ProviderError> {
        let data = self
            .pathfinder(
                "searchDesktop",
                SEARCH_QUERY,
                json!({
                    "searchTerm": query,
                    "offset": 0,
                    "limit": SEARCH_LIMIT,
                    "numberOfTopResults": 5,
                    "includeAudiobooks": false,
                    "includeArtistHasConcertsField": false,
                    "includePreReleases": false
                }),
                token,
            )
            .await?;
        let search = object(&data, "searchV2", "search")?;
        let search: InternalSearch = serde_json::from_value(search.clone()).map_err(|error| {
            ProviderError::Fatal(format!(
                "Spotify returned an invalid search payload: {error}"
            ))
        })?;

        let mut tracks = search
            .tracks_v2
            .map(|tracks| {
                tracks
                    .items
                    .into_iter()
                    .filter_map(|item| {
                        item.item
                            .and_then(|item| item.data)
                            .and_then(InternalTrack::into_metadata)
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        self.enrich_isrcs(token, &mut tracks, self.isrc_budget())
            .await;
        Ok(Metadata::Search(tracks))
    }

    async fn pathfinder(
        &self,
        operation: &str,
        hash: &str,
        variables: Value,
        token: &CachedToken,
    ) -> Result<Value, ProviderError> {
        let body = json!({
            "variables": variables,
            "operationName": operation,
            "extensions": {
                "persistedQuery": {
                    "version": 1,
                    "sha256Hash": hash
                }
            }
        });
        let request = self
            .internal_request(token, Method::POST, PATHFINDER_URL)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/json; charset=utf-8",
            )
            .json(&body);
        let response: Value = self.send_json(request).await?;

        if let Some(errors) = response.get("errors") {
            return Err(ProviderError::Fatal(format!(
                "Spotify's internal API rejected {operation}: {}",
                summarize_errors(errors)
            )));
        }
        response
            .get("data")
            .cloned()
            .filter(|data| !data.is_null())
            .ok_or_else(|| {
                ProviderError::Fatal(format!(
                    "Spotify's internal API returned no data for {operation}."
                ))
            })
    }

    async fn internal_isrc(
        &self,
        id: &str,
        token: &CachedToken,
    ) -> Result<Option<String>, ProviderError> {
        let hex = base62_to_hex(id).ok_or_else(|| {
            ProviderError::Fatal("Spotify track ID could not be converted for metadata.".into())
        })?;
        let url = format!("{SPCLIENT_URL}/{hex}?market=from_token");
        let request = self.internal_request(token, Method::GET, &url);
        let value: Value = self.send_json(request).await?;
        Ok(value
            .get("external_id")
            .and_then(Value::as_array)
            .and_then(|items| {
                items
                    .iter()
                    .find(|item| item.get("type").and_then(Value::as_str) == Some("isrc"))
            })
            .and_then(|item| item.get("id").and_then(Value::as_str))
            .map(str::to_string))
    }

    /// Best-effort ISRC enrichment. Anonymous web-player metadata does not
    /// include ISRC directly, so SpClient is asked for it. Failures are ignored:
    /// audio resolution still works from title/artist metadata.
    ///
    /// Lazy mode skips collection enrichment entirely (NodeLink does the same)
    /// because audio resolution happens later, track by track. In eager mode
    /// the configured budget is spent here so every resolved track gets the
    /// strongest match key.
    fn isrc_budget(&self) -> usize {
        match self.settings.mode {
            ResolveMode::Eager => self.settings.isrc_limit,
            ResolveMode::Lazy => 0,
        }
    }

    async fn enrich_isrcs(&self, token: &CachedToken, tracks: &mut [TrackMetadata], limit: usize) {
        if limit == 0 {
            return;
        }

        let mut pending: Vec<(usize, String)> = Vec::new();
        let targets: Vec<(usize, String)> = tracks
            .iter()
            .enumerate()
            .filter(|(_, track)| track.isrc.is_none())
            .take(limit)
            .map(|(index, track)| (index, track.id.clone()))
            .collect();

        for (index, id) in targets {
            if let Some(isrc) = self.isrc_cache.get(&id) {
                tracks[index].isrc = Some(isrc.to_string());
            } else {
                pending.push((index, id));
            }
        }

        let concurrency = self.settings.isrc_concurrency.max(1);
        for chunk in pending.chunks(concurrency) {
            let mut tasks = JoinSet::new();
            for (index, id) in chunk {
                let source = self.clone();
                let token = token.clone();
                let id = id.clone();
                let index = *index;
                tasks.spawn(async move { (index, source.cached_isrc(&id, &token).await) });
            }
            while let Some(joined) = tasks.join_next().await {
                let Ok((index, isrc)) = joined else {
                    continue;
                };
                if let Some(isrc) = isrc {
                    tracks[index].isrc = Some(isrc);
                }
            }
        }
    }

    /// Returns an ISRC from the shared cache, otherwise asks SpClient once and
    /// coalesces concurrent lookups for the same Spotify track id.
    async fn cached_isrc(&self, id: &str, token: &CachedToken) -> Option<String> {
        if let Some(isrc) = self.isrc_cache.get(id) {
            return Some(isrc.to_string());
        }
        let this = self.clone();
        let token = token.clone();
        let key = id.to_string();
        let flight_key: std::sync::Arc<str> = std::sync::Arc::from(id);
        self.isrc_flights
            .run(flight_key, move || async move {
                if let Some(isrc) = this.isrc_cache.get(&key) {
                    return Ok(Some(isrc.to_string()));
                }
                let result = this
                    .internal_isrc(&key, &token)
                    .await
                    .map_err(|error| error.message().to_string())?;
                if let Some(isrc) = &result {
                    this.isrc_cache.insert(
                        std::sync::Arc::from(key.as_str()),
                        std::sync::Arc::from(isrc.as_str()),
                    );
                }
                Ok(result)
            })
            .await
            .ok()
            .flatten()
    }
}

fn object<'a>(data: &'a Value, key: &str, label: &str) -> Result<&'a Value, ProviderError> {
    let value = data
        .get(key)
        .ok_or_else(|| ProviderError::Fatal(format!("Spotify returned no {label} metadata.")))?;
    if value.get("__typename").and_then(Value::as_str) == Some("NotFound") {
        return Err(ProviderError::Fatal(format!(
            "Spotify {label} was not found or is not available anonymously."
        )));
    }
    Ok(value)
}

fn summarize_errors(errors: &Value) -> String {
    let messages: Vec<String> = errors
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("message").and_then(Value::as_str))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    if messages.is_empty() {
        "unknown error".into()
    } else {
        messages.join("; ")
    }
}

fn artist_names(track: &InternalTrack) -> Vec<String> {
    let mut names = Vec::new();
    for connection in [
        track.artists.as_ref(),
        track.first_artist.as_ref(),
        track.other_artists.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        for item in &connection.items {
            let name = item
                .profile
                .as_ref()
                .and_then(|profile| profile.name.as_deref())
                .or(item.name.as_deref())
                .map(str::trim)
                .filter(|name| !name.is_empty());
            if let Some(name) = name {
                if !names.iter().any(|existing| existing == name) {
                    names.push(name.to_string());
                }
            }
        }
    }
    names
}

fn date_string(date: &InternalDate) -> Option<String> {
    if let Some(iso) = date
        .iso_string
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return Some(iso.split('T').next().unwrap_or(iso).to_string());
    }
    date.year.map(|year| year.to_string())
}

fn pick_largest(cover: &CoverArt) -> Option<String> {
    pick_largest_sources(&cover.sources)
}

fn pick_largest_sources(sources: &[ImageSource]) -> Option<String> {
    sources
        .iter()
        .filter_map(|source| {
            source
                .url
                .as_deref()
                .map(|url| (source.width.unwrap_or(0), url))
        })
        .max_by_key(|(width, _)| *width)
        .map(|(_, url)| url.to_string())
}

fn spotify_id(uri: &str, kind: &str) -> Option<String> {
    let mut parts = uri.split(':');
    if parts.next()? != "spotify" || parts.next()? != kind {
        return None;
    }
    let id = parts.next()?;
    if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return None;
    }
    Some(id.to_string())
}

/// Spotify IDs are base62-encoded 128-bit integers. SpClient expects hex.
fn base62_to_hex(id: &str) -> Option<String> {
    let mut value = 0u128;
    for byte in id.bytes() {
        let digit = match byte {
            b'0'..=b'9' => u128::from(byte - b'0'),
            b'a'..=b'z' => u128::from(byte - b'a') + 10,
            b'A'..=b'Z' => u128::from(byte - b'A') + 36,
            _ => return None,
        };
        value = value.checked_mul(62)?.checked_add(digit)?;
    }
    Some(format!("{value:032x}"))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct InternalTrack {
    uri: Option<String>,
    name: Option<String>,
    duration: Option<InternalDuration>,
    track_duration: Option<InternalDuration>,
    artists: Option<ArtistConnection>,
    first_artist: Option<ArtistConnection>,
    other_artists: Option<ArtistConnection>,
    album_of_track: Option<InternalAlbumRef>,
    content_rating: Option<ContentRating>,
    external_ids: Option<ExternalIds>,
}

impl InternalTrack {
    fn into_metadata(self) -> Option<TrackMetadata> {
        let InternalTrack {
            uri,
            name,
            duration,
            track_duration,
            artists,
            first_artist,
            other_artists,
            album_of_track,
            content_rating,
            external_ids,
        } = self;

        let uri = uri?;
        let id = spotify_id(&uri, "track")?;
        let title = name.filter(|value| !value.trim().is_empty())?;
        let duration_ms = duration
            .or(track_duration)
            .and_then(|duration| duration.total_milliseconds)
            .unwrap_or(0)
            .max(0);
        let artists = artist_names(&InternalTrack {
            artists,
            first_artist,
            other_artists,
            ..InternalTrack::default()
        });
        let (album_name, release_date, artwork_url) = match album_of_track {
            Some(album) => (
                album.name.filter(|value| !value.trim().is_empty()),
                album.date.as_ref().and_then(date_string),
                album.cover_art.as_ref().and_then(pick_largest),
            ),
            None => (None, None, None),
        };
        let explicit = content_rating
            .and_then(|rating| rating.label)
            .map(|label| label == "EXPLICIT");

        Some(TrackMetadata {
            id,
            title,
            artists,
            duration_ms,
            isrc: external_ids
                .and_then(|ids| ids.isrc)
                .filter(|isrc| !isrc.trim().is_empty()),
            artwork_url,
            album_name,
            release_date,
            explicit,
            uri: Some(uri),
        })
    }
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct InternalDuration {
    total_milliseconds: Option<i64>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ArtistConnection {
    items: Vec<ArtistItem>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ArtistItem {
    profile: Option<Profile>,
    name: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Profile {
    name: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct InternalAlbumRef {
    name: Option<String>,
    date: Option<InternalDate>,
    cover_art: Option<CoverArt>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct InternalDate {
    iso_string: Option<String>,
    year: Option<i64>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CoverArt {
    sources: Vec<ImageSource>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ImageSource {
    url: Option<String>,
    width: Option<u32>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ContentRating {
    label: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ExternalIds {
    isrc: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct InternalAlbum {
    name: Option<String>,
    date: Option<InternalDate>,
    cover_art: Option<CoverArt>,
    tracks_v2: Option<AlbumTracks>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct AlbumTracks {
    items: Vec<AlbumItem>,
    total_count: Option<usize>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct AlbumItem {
    track: Option<InternalTrack>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct InternalPlaylist {
    name: Option<String>,
    content: Option<PlaylistContent>,
    images: Option<PlaylistImages>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct PlaylistContent {
    items: Vec<PlaylistNode>,
    total_count: Option<usize>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct PlaylistNode {
    item_v2: Option<ItemData>,
    item_v3: Option<ItemData>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ItemData {
    data: Option<InternalTrack>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct PlaylistImages {
    items: Vec<PlaylistImage>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct PlaylistImage {
    sources: Vec<ImageSource>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct InternalArtist {
    profile: Option<Profile>,
    discography: Option<Discography>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct Discography {
    top_tracks: Option<TopTracks>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct TopTracks {
    items: Vec<TopTrackItem>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct TopTrackItem {
    track: Option<InternalTrack>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct InternalSearch {
    tracks_v2: Option<SearchTracks>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SearchTracks {
    items: Vec<SearchTrackItem>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SearchTrackItem {
    item: Option<ItemData>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_offsets_cover_every_page_after_the_first() {
        assert!(page_offsets(PAGE_SIZE).is_empty());
        assert_eq!(page_offsets(PAGE_SIZE + 1), vec![PAGE_SIZE]);
        assert_eq!(page_offsets(PAGE_SIZE * 3), vec![PAGE_SIZE, PAGE_SIZE * 2]);
        assert_eq!(
            page_offsets(PAGE_SIZE * 3 + 7),
            vec![PAGE_SIZE, PAGE_SIZE * 2, PAGE_SIZE * 3]
        );
    }

    #[test]
    fn converts_spotify_ids_to_spclient_hex() {
        assert_eq!(
            base62_to_hex("4cOdK2wGLETKBW3PvgPWqT").as_deref(),
            Some("8a37517ba69f47c3aeeee164eecee933")
        );
        assert!(base62_to_hex("not-an-id").is_none());
    }

    #[test]
    fn maps_a_pathfinder_track_with_artists_album_and_release_date() {
        let track: InternalTrack = serde_json::from_value(json!({
            "uri": "spotify:track:4cOdK2wGLETKBW3PvgPWqT",
            "name": "Never Gonna Give You Up",
            "duration": {"totalMilliseconds": 213573},
            "firstArtist": {"items": [{"profile": {"name": "Rick Astley"}}]},
            "otherArtists": {"items": []},
            "contentRating": {"label": "NONE"},
            "albumOfTrack": {
                "name": "Whenever You Need Somebody",
                "date": {"isoString": "1987-11-12T00:00:00Z", "precision": "DAY"},
                "coverArt": {"sources": [
                    {"url": "https://example.com/small.jpg", "width": 64},
                    {"url": "https://example.com/large.jpg", "width": 640}
                ]}
            }
        }))
        .unwrap();
        let metadata = track.into_metadata().unwrap();
        assert_eq!(metadata.id, "4cOdK2wGLETKBW3PvgPWqT");
        assert_eq!(metadata.artists, vec!["Rick Astley"]);
        assert_eq!(metadata.duration_ms, 213_573);
        assert_eq!(
            metadata.album_name.as_deref(),
            Some("Whenever You Need Somebody")
        );
        assert_eq!(metadata.release_date.as_deref(), Some("1987-11-12"));
        assert_eq!(
            metadata.artwork_url.as_deref(),
            Some("https://example.com/large.jpg")
        );
    }

    #[test]
    fn maps_album_tracks_using_the_artists_connection_shape() {
        let track: InternalTrack = serde_json::from_value(json!({
            "uri": "spotify:track:4HOryCnbme0zBnF8LWij3f",
            "name": "Getting Older",
            "duration": {"totalMilliseconds": 244221},
            "artists": {"items": [{"profile": {"name": "Billie Eilish"}}]},
            "contentRating": {"label": "EXPLICIT"}
        }))
        .unwrap();
        let metadata = track.into_metadata().unwrap();
        assert_eq!(metadata.artists, vec!["Billie Eilish"]);
        assert_eq!(metadata.explicit, Some(true));
        assert!(metadata.artwork_url.is_none());
    }

    #[test]
    fn maps_playlist_item_v2_payload() {
        let playlist: InternalPlaylist = serde_json::from_value(json!({
            "name": "Today's Top Hits",
            "content": {
                "totalCount": 1,
                "items": [{
                    "itemV2": {
                        "data": {
                            "uri": "spotify:track:3sK8wGT43QFpWrvNQsrQya",
                            "name": "DtMF",
                            "duration": {"totalMilliseconds": 237117},
                            "artists": {"items": [{"profile": {"name": "Bad Bunny"}}]},
                            "albumOfTrack": {
                                "name": "DeBÍ TiRAR MáS FOToS",
                                "date": {"isoString": "2025-01-05T00:00:00Z"},
                                "coverArt": {"sources": [{"url": "https://example.com/art.jpg", "width": 300}]}
                            }
                        }
                    }
                }]
            }
        }))
        .unwrap();
        let page = playlist.content.unwrap();
        assert_eq!(page.total_count, Some(1));
        let track = page.items[0]
            .item_v2
            .as_ref()
            .and_then(|item| item.data.as_ref())
            .unwrap();
        assert_eq!(artist_names(track), vec!["Bad Bunny"]);
        assert_eq!(
            pick_largest(
                track
                    .album_of_track
                    .as_ref()
                    .unwrap()
                    .cover_art
                    .as_ref()
                    .unwrap()
            )
            .as_deref(),
            Some("https://example.com/art.jpg")
        );
    }

    #[test]
    fn skips_local_or_non_track_uris() {
        let track: InternalTrack = serde_json::from_value(json!({
            "uri": "spotify:local:artist:album:title:123",
            "name": "Local file"
        }))
        .unwrap();
        assert!(track.into_metadata().is_none());
    }
}
