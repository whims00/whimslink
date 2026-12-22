// whimslink/src/sources/spotify.rs
use crate::{
    cache::{CacheStats, SingleFlight, TtlCache},
    config::{CacheConfig, ResolveConfig, ResolveMode, SpotifyConfig},
    logger,
    sources::{track::Track, youtube::YoutubeSource},
};
use reqwest::{Client, Method, RequestBuilder, Response, StatusCode};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{sync::Semaphore, task::JoinSet, time::sleep};
use tracing::debug;

mod auth;
mod pathfinder;

use auth::{AuthSettings, CachedToken, Provider};

const SPOTIFY_API: &str = "https://api.spotify.com/v1";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const PAGE_LIMIT: usize = 50;
const MAX_REQUEST_ATTEMPTS: usize = 3;
const MAX_RETRY_DELAY: Duration = Duration::from_secs(5);
const WEB_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
     (KHTML, like Gecko) Chrome/146.0.0.0 Safari/537.36";
const SPOTIFY_WEB_VERSION: &str = "1.2.87.221.ge160d899";

#[derive(Clone)]
pub struct SpotifySource {
    client: Client,
    auth: auth::SpotifyAuth,
    enabled: bool,
    market: String,
    api_base: String,
    metadata_cache: Arc<TtlCache<Arc<Metadata>>>,
    metadata_flights: Arc<SingleFlight<Arc<Metadata>>>,
    pub(super) isrc_cache: Arc<TtlCache<Arc<str>>>,
    pub(super) isrc_flights: Arc<SingleFlight<Option<String>>>,
    settings: ResolveSettings,
    prefetch_slot: Arc<Semaphore>,
    proxy_pool: crate::http::ProxyPool,
}

/// Resolution behaviour copied out of the config so request handlers do not
/// have to carry the whole config around.
#[derive(Clone, Copy)]
struct ResolveSettings {
    mode: ResolveMode,
    concurrency: usize,
    prefetch: bool,
    prefetch_tracks: usize,
    pub(super) isrc_limit: usize,
    pub(super) isrc_concurrency: usize,
}

/// Human-readable auth chain used by startup logging.
pub fn describe_auth(config: &SpotifyConfig) -> String {
    AuthSettings::from_config(config).summary()
}

impl SpotifySource {
    pub fn new(
        config: &SpotifyConfig,
        resolve: &ResolveConfig,
        cache: &CacheConfig,
    ) -> Result<Self, reqwest::Error> {
        let proxy_pool = crate::http::ProxyPool::new(&config.proxies, REQUEST_TIMEOUT, false);
        let client = proxy_pool.client(0);
        let auth = auth::SpotifyAuth::new_with_client(AuthSettings::from_config(config), client.clone());
        let ttl = Duration::from_secs(cache.metadata_ttl_seconds.max(1));
        let capacity = cache.max_entries.max(1);
        Ok(Self {
            client,
            auth,
            enabled: config.enabled,
            market: config.country.clone(),
            api_base: SPOTIFY_API.into(),
            metadata_cache: Arc::new(TtlCache::new(cache.enabled, ttl, capacity)),
            metadata_flights: Arc::new(SingleFlight::new()),
            isrc_cache: Arc::new(TtlCache::new(cache.enabled, ttl, capacity)),
            isrc_flights: Arc::new(SingleFlight::new()),
            settings: ResolveSettings {
                mode: resolve.mode,
                concurrency: resolve.concurrency.max(1),
                prefetch: resolve.prefetch,
                prefetch_tracks: resolve.prefetch_tracks,
                isrc_limit: resolve.isrc_lookup_limit,
                isrc_concurrency: resolve.isrc_concurrency.max(1),
            },
            prefetch_slot: Arc::new(Semaphore::new(1)),
            proxy_pool,
        })
    }

    pub fn proxy_health(&self) -> Vec<crate::http::ProxyHealth> {
        self.proxy_pool.snapshot()
    }

    /// Whether collections should be returned as Spotify metadata only.
    fn lazy(&self, eager: bool) -> bool {
        !eager && self.settings.mode == ResolveMode::Lazy
    }

    pub async fn load_identifier(
        &self,
        identifier: &str,
        youtube: &YoutubeSource,
        limit: Option<usize>,
        eager: bool,
        refresh: bool,
    ) -> Result<Value, String> {
        self.ensure_enabled()?;
        let eager = eager || self.settings.mode == ResolveMode::Eager;
        match parse_spotify_identifier(identifier)
            .ok_or_else(|| "Invalid Spotify URL or URI.".to_string())?
        {
            SpotifyIdentifier::Track(id) => {
                let metadata = self.metadata_cached(MetadataOp::Track(id), refresh).await?;
                let Metadata::Track(track) = metadata.as_ref() else {
                    return Err("Spotify returned an unexpected track payload.".into());
                };
                let record = track.clone().into_record()?;
                if eager {
                    let resolved = self.resolve_all(&[&record], youtube, false).await?;
                    let track = resolved[0]
                        .as_ref()
                        .ok_or_else(|| "Spotify track could not be resolved.".to_string())?;
                    return Ok(json!({ "loadType": "track", "data": record.into_json(track) }));
                }
                let value = record.lazy_json();
                self.spawn_prefetch(vec![record], youtube);
                Ok(json!({ "loadType": "track", "data": value }))
            }
            SpotifyIdentifier::Playlist(id) => {
                let (name, tracks) = self
                    .metadata_cached(MetadataOp::Playlist(id), refresh)
                    .await?
                    .as_ref()
                    .clone()
                    .into_collection("Spotify playlist")?;
                self.collection_result(name, tracks, youtube, limit, eager)
                    .await
            }
            SpotifyIdentifier::Album(id) => {
                let (name, tracks) = self
                    .metadata_cached(MetadataOp::Album(id), refresh)
                    .await?
                    .as_ref()
                    .clone()
                    .into_collection("Spotify album")?;
                self.collection_result(name, tracks, youtube, limit, eager)
                    .await
            }
            SpotifyIdentifier::Artist(id) => {
                let (name, tracks) = self
                    .metadata_cached(MetadataOp::Artist(id), refresh)
                    .await?
                    .as_ref()
                    .clone()
                    .into_collection("Spotify artist")?;
                self.collection_result(name, tracks, youtube, limit, eager)
                    .await
            }
        }
    }

    pub async fn search(
        &self,
        query: &str,
        youtube: &YoutubeSource,
        limit: Option<usize>,
        eager: bool,
        refresh: bool,
    ) -> Result<Value, String> {
        self.ensure_enabled()?;
        let query = query.trim();
        if query.is_empty() || query.len() > 256 {
            return Err("Spotify search query must contain 1 to 256 characters.".into());
        }
        let eager = eager || self.settings.mode == ResolveMode::Eager;
        let metadata = self
            .metadata_cached(MetadataOp::Search(query.to_string()), refresh)
            .await?;
        let Metadata::Search(tracks) = metadata.as_ref() else {
            return Err("Spotify returned an unexpected search payload.".into());
        };
        let records = track_records(limit_tracks(tracks.clone(), limit))?;
        if records.is_empty() {
            return Ok(json!({ "loadType": "empty", "data": {} }));
        }

        if self.lazy(eager) {
            let values: Vec<Value> = records.iter().map(SpotifyTrackRecord::lazy_json).collect();
            self.spawn_prefetch(records, youtube);
            return Ok(json!({ "loadType": "search", "data": values }));
        }

        let values = self.render(records, youtube, true).await?;
        Ok(if values.is_empty() {
            json!({ "loadType": "empty", "data": {} })
        } else {
            json!({ "loadType": "search", "data": values })
        })
    }

    fn ensure_enabled(&self) -> Result<(), String> {
        if self.enabled {
            Ok(())
        } else {
            Err("Spotify source is disabled in the node configuration.".into())
        }
    }

    async fn collection_result(
        &self,
        name: String,
        tracks: Vec<TrackMetadata>,
        youtube: &YoutubeSource,
        limit: Option<usize>,
        eager: bool,
    ) -> Result<Value, String> {
        let total = tracks.len();
        let records = track_records(limit_tracks(tracks, limit))?;
        if records.is_empty() {
            return Ok(json!({ "loadType": "empty", "data": {} }));
        }

        if self.lazy(eager) {
            // NodeLink-style: answer from metadata immediately, then warm the
            // audio cache for the tracks a listener is most likely to play.
            let values: Vec<Value> = records.iter().map(SpotifyTrackRecord::lazy_json).collect();
            self.spawn_prefetch(records, youtube);
            return Ok(playlist_json(name, values, total));
        }

        let values = self.render(records, youtube, true).await?;
        if values.is_empty() {
            return Ok(json!({ "loadType": "empty", "data": {} }));
        }
        Ok(playlist_json(name, values, total))
    }

    async fn render(
        &self,
        records: Vec<SpotifyTrackRecord>,
        youtube: &YoutubeSource,
        skip_failures: bool,
    ) -> Result<Vec<Value>, String> {
        let refs = records.iter().collect::<Vec<_>>();
        let total = records.len();
        let resolved = self.resolve_all(&refs, youtube, skip_failures).await?;
        let mut values = Vec::with_capacity(records.len());
        let mut skipped = 0usize;
        for (record, track) in records.into_iter().zip(resolved) {
            match track {
                Some(track) => values.push(record.into_json(&track)),
                None => skipped += 1,
            }
        }
        if values.is_empty() && total > 0 {
            return Err(if skipped > 0 {
                format!("None of the {skipped} Spotify track(s) could be matched to YouTube audio.")
            } else {
                "Spotify track resolution was incomplete.".into()
            });
        }
        if skipped > 0 {
            debug!(
                tag = "spotify",
                "Skipped {skipped} Spotify track(s) with no usable YouTube match."
            );
        }
        Ok(values)
    }

    /// Resolves unique tracks once and maps the result back onto the input
    /// order. Duplicate playlist entries never trigger duplicate lookups.
    async fn resolve_all(
        &self,
        records: &[&SpotifyTrackRecord],
        youtube: &YoutubeSource,
        skip_failures: bool,
    ) -> Result<Vec<Option<Arc<Track>>>, String> {
        let (unique, mapping) = deduplicate_records(records);

        let mut resolved: Vec<Option<Arc<Track>>> = vec![None; unique.len()];
        let mut tasks = JoinSet::new();
        let window = (self.settings.concurrency * 2).clamp(1, 64);
        let mut next = 0usize;

        loop {
            while tasks.len() < window && next < unique.len() {
                let index = next;
                let track = unique[index].track.clone();
                let title = track.title.clone();
                let youtube = youtube.clone();
                tasks.spawn(async move {
                    let resolved = youtube
                        .resolve_spotify_track(&track)
                        .await
                        .map_err(|error| format!("Could not resolve \"{title}\": {error}"));
                    (index, resolved)
                });
                next += 1;
            }
            let Some(joined) = tasks.join_next().await else {
                break;
            };
            let (index, track) =
                joined.map_err(|error| format!("Spotify track resolver task failed: {error}"))?;
            match track {
                Ok(track) => resolved[index] = Some(track),
                Err(error) if skip_failures => debug!(tag = "spotify", "{error}"),
                Err(error) => return Err(error),
            }
        }

        Ok(mapping
            .into_iter()
            .map(|index| resolved[index].clone())
            .collect())
    }

    /// Warm the cache for the head of a lazily loaded collection. Only one
    /// prefetch runs at a time; if the node is busy, the prefetch is skipped
    /// instead of competing with real requests.
    fn spawn_prefetch(&self, records: Vec<SpotifyTrackRecord>, youtube: &YoutubeSource) {
        if !self.settings.prefetch || records.is_empty() {
            return;
        }
        let take = records.len().min(self.settings.prefetch_tracks);
        if take == 0 {
            return;
        }
        let Ok(permit) = self.prefetch_slot.clone().try_acquire_owned() else {
            return;
        };
        let targets: Vec<Track> = records
            .into_iter()
            .take(take)
            .map(|record| record.track)
            .filter(|track| !youtube.is_cached(track))
            .collect();
        if targets.is_empty() {
            return;
        }
        let youtube = youtube.clone();
        let started = Instant::now();
        tokio::spawn(async move {
            let _permit = permit;
            let mut resolved = 0usize;
            let progress =
                logger::progress_line("resolve", targets.len(), "Prefetching Spotify tracks");
            for chunk in targets.chunks(4) {
                let mut tasks = JoinSet::new();
                for track in chunk {
                    let youtube = youtube.clone();
                    let track = track.clone();
                    tasks.spawn(async move { youtube.resolve_spotify_track(&track).await.is_ok() });
                }
                while let Some(joined) = tasks.join_next().await {
                    if matches!(joined, Ok(true)) {
                        resolved += 1;
                    }
                    progress.inc();
                }
            }
            let summary = format!(
                "Prefetched {resolved} track(s) in {}ms.",
                started.elapsed().as_millis()
            );
            progress.finish(summary, |summary| {
                debug!(tag = "resolve", "{summary}");
            });
        });
    }

    pub fn metadata_cache_stats(&self) -> CacheStats {
        self.metadata_cache.stats()
    }

    pub fn isrc_cache_stats(&self) -> CacheStats {
        self.isrc_cache.stats()
    }

    /// Drops expired metadata/ISRC entries; called by the maintenance task.
    pub fn prune_caches(&self) {
        self.metadata_cache.prune();
        self.isrc_cache.prune();
    }

    pub fn mode(&self) -> ResolveMode {
        self.settings.mode
    }

    /// Fetches metadata through the cache, coalescing concurrent misses for the
    /// same resource into one upstream request.
    async fn metadata_cached(
        &self,
        operation: MetadataOp,
        refresh: bool,
    ) -> Result<Arc<Metadata>, String> {
        let key = metadata_key(&operation);
        if !refresh {
            if let Some(hit) = self.metadata_cache.get(&key) {
                return Ok(hit);
            }
        }
        let this = self.clone();
        let flight_key = key.clone();
        self.metadata_flights
            .run(key.clone(), move || async move {
                if !refresh {
                    if let Some(hit) = this.metadata_cache.get(&flight_key) {
                        return Ok(hit);
                    }
                }
                let value = Arc::new(this.metadata(&operation).await?);
                this.metadata_cache
                    .insert(flight_key.clone(), value.clone());
                Ok(value)
            })
            .await
    }

    /// Fetches metadata, moving to the next configured auth provider whenever
    /// the current one is rejected. Fatal resource errors are returned directly.
    async fn metadata(&self, operation: &MetadataOp) -> Result<Metadata, String> {
        let mut excluded = Vec::new();
        let mut failures: Vec<String> = Vec::new();

        loop {
            let token = match self.auth.token(&excluded).await {
                Ok(token) => token,
                Err(error) => {
                    if failures.is_empty() {
                        return Err(error);
                    }
                    return Err(format!(
                        "{error} Earlier provider failures: {}",
                        failures.join("; ")
                    ));
                }
            };

            match self.metadata_with_provider(operation, &token).await {
                Ok(metadata) => return Ok(metadata),
                Err(ProviderError::Auth(message)) => {
                    self.auth.invalidate(&token).await;
                    failures.push(format!("{}: {message}", token.provider.label()));
                    excluded.push(token.provider);
                    if excluded.len() >= auth::PROVIDER_COUNT {
                        return Err(format!(
                            "Spotify authentication fallback was exhausted. {}",
                            failures.join("; ")
                        ));
                    }
                }
                Err(ProviderError::Fatal(message)) => return Err(message),
            }
        }
    }

    async fn metadata_with_provider(
        &self,
        operation: &MetadataOp,
        token: &CachedToken,
    ) -> Result<Metadata, ProviderError> {
        match token.provider {
            Provider::Official => self.official_metadata(operation, token).await,
            Provider::Anonymous | Provider::External => {
                self.internal_metadata(operation, token).await
            }
        }
    }

    async fn official_metadata(
        &self,
        operation: &MetadataOp,
        token: &CachedToken,
    ) -> Result<Metadata, ProviderError> {
        match operation {
            MetadataOp::Track(id) => self.official_track(id, token).await.map(Metadata::Track),
            MetadataOp::Album(id) => self.official_album(id, token).await,
            MetadataOp::Playlist(id) => self.official_playlist(id, token).await,
            MetadataOp::Artist(id) => self.official_artist(id, token).await,
            MetadataOp::Search(query) => self.official_search(query, token).await,
        }
    }

    async fn official_track(
        &self,
        id: &str,
        token: &CachedToken,
    ) -> Result<TrackMetadata, ProviderError> {
        let url = format!("{}/tracks/{id}", self.api_base);
        let track: SpotifyTrack = self
            .send_json(self.api_get(token, &url, &[("market".into(), self.market.clone())]))
            .await?;
        track.into_metadata(None)
    }

    async fn official_album(
        &self,
        id: &str,
        token: &CachedToken,
    ) -> Result<Metadata, ProviderError> {
        let url = format!("{}/albums/{id}", self.api_base);
        let album: AlbumMetadata = self
            .send_json(self.api_get(token, &url, &[("market".into(), self.market.clone())]))
            .await?;
        let name = album
            .name
            .clone()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "Spotify album".into());

        let tracks: Vec<SpotifyTrack> = self
            .get_all_pages(
                token,
                &format!("{}/albums/{id}/tracks", self.api_base),
                &[("market".into(), self.market.clone())],
            )
            .await?;
        let tracks = tracks
            .into_iter()
            .map(|track| track.into_metadata(Some(&album)))
            .collect::<Result<Vec<_>, _>>()?;
        if tracks.is_empty() {
            return Err(ProviderError::Fatal(
                "Spotify album did not contain any playable tracks.".into(),
            ));
        }
        Ok(Metadata::Collection { name, tracks })
    }

    async fn official_playlist(
        &self,
        id: &str,
        token: &CachedToken,
    ) -> Result<Metadata, ProviderError> {
        let url = format!("{}/playlists/{id}", self.api_base);
        let playlist: PlaylistMetadata = self
            .send_json(self.api_get(token, &url, &[("market".into(), self.market.clone())]))
            .await?;

        let items: Vec<PlaylistItem> = self
            .get_all_pages(
                token,
                &format!("{}/playlists/{id}/tracks", self.api_base),
                &[("market".into(), self.market.clone())],
            )
            .await?;
        let tracks = items
            .into_iter()
            .filter_map(|item| item.item.or(item.track))
            .map(|track| track.into_metadata(None))
            .collect::<Result<Vec<_>, _>>()?;
        if tracks.is_empty() {
            return Err(ProviderError::Fatal(
                "Spotify playlist did not contain any playable tracks.".into(),
            ));
        }
        Ok(Metadata::Collection {
            name: playlist.name,
            tracks,
        })
    }

    async fn official_artist(
        &self,
        id: &str,
        token: &CachedToken,
    ) -> Result<Metadata, ProviderError> {
        let artist: ArtistMetadata = self
            .send_json(self.api_get(token, &format!("{}/artists/{id}", self.api_base), &[]))
            .await?;
        let albums: Vec<AlbumMetadata> = self
            .get_all_pages(
                token,
                &format!("{}/artists/{id}/albums", self.api_base),
                &[
                    ("market".into(), self.market.clone()),
                    ("include_groups".into(), "album,single,compilation".into()),
                ],
            )
            .await?;

        let mut tracks = Vec::new();
        for album in albums {
            let Some(album_id) = album.id.clone() else {
                continue;
            };
            let album_tracks: Vec<SpotifyTrack> = self
                .get_all_pages(
                    token,
                    &format!("{}/albums/{album_id}/tracks", self.api_base),
                    &[("market".into(), self.market.clone())],
                )
                .await?;
            tracks.extend(
                album_tracks
                    .into_iter()
                    .map(|track| track.into_metadata(Some(&album)))
                    .collect::<Result<Vec<_>, _>>()?,
            );
        }
        if tracks.is_empty() {
            return Err(ProviderError::Fatal(format!(
                "Spotify artist \"{}\" did not have any playable tracks.",
                artist.name
            )));
        }
        Ok(Metadata::Collection {
            name: artist.name,
            tracks,
        })
    }

    async fn official_search(
        &self,
        query: &str,
        token: &CachedToken,
    ) -> Result<Metadata, ProviderError> {
        let response: SearchResponse = self
            .send_json(self.api_get(
                token,
                &format!("{}/search", self.api_base),
                &[
                    ("q".into(), query.into()),
                    ("type".into(), "track".into()),
                    ("market".into(), self.market.clone()),
                    ("limit".into(), "10".into()),
                ],
            ))
            .await?;
        let tracks = response
            .tracks
            .items
            .into_iter()
            .map(|track| track.into_metadata(None))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Metadata::Search(tracks))
    }

    fn api_get(
        &self,
        token: &CachedToken,
        url: &str,
        query: &[(String, String)],
    ) -> RequestBuilder {
        self.client
            .get(url)
            .bearer_auth(&token.access_token)
            .query(query)
            .header(reqwest::header::USER_AGENT, WEB_USER_AGENT)
            .header(reqwest::header::ACCEPT, "application/json")
    }

    /// Headers used by the Spotify web player's internal endpoints.
    pub(super) fn internal_request(
        &self,
        token: &CachedToken,
        method: Method,
        url: &str,
    ) -> RequestBuilder {
        self.client
            .request(method, url)
            .bearer_auth(&token.access_token)
            .header(reqwest::header::USER_AGENT, WEB_USER_AGENT)
            .header(reqwest::header::ACCEPT, "application/json")
            .header(reqwest::header::REFERER, "https://open.spotify.com/")
            .header(reqwest::header::ACCEPT_LANGUAGE, "en-US,en;q=0.9")
            .header("App-Platform", "WebPlayer")
            .header("Spotify-App-Version", SPOTIFY_WEB_VERSION)
    }

    pub(super) async fn send_json<T: DeserializeOwned>(
        &self,
        request: RequestBuilder,
    ) -> Result<T, ProviderError> {
        let response = self
            .send_with_retries(request)
            .await
            .map_err(ProviderError::Fatal)?;
        let status = response.status();

        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            let detail = response_detail(response).await;
            return Err(ProviderError::Auth(format!("HTTP {status}{detail}")));
        }
        if !status.is_success() {
            return Err(ProviderError::Fatal(api_error(response).await));
        }
        response.json().await.map_err(|error| {
            ProviderError::Fatal(format!("Spotify returned invalid API data: {error}"))
        })
    }

    async fn send_with_retries(&self, request: RequestBuilder) -> Result<Response, String> {
        for attempt in 0..MAX_REQUEST_ATTEMPTS {
            let Some(request) = request.try_clone() else {
                return Err("Spotify request body could not be cloned for retries.".into());
            };
            let response = request.send().await;
            let response = match response {
                Ok(response) => response,
                Err(error) if attempt + 1 < MAX_REQUEST_ATTEMPTS => {
                    debug!(tag = "spotify", "Spotify request failed, retrying: {error}");
                    sleep(retry_delay(None, attempt)).await;
                    continue;
                }
                Err(error) => {
                    return Err(format!("Could not request Spotify API data: {error}"));
                }
            };

            let status = response.status();
            if is_retryable(status) && attempt + 1 < MAX_REQUEST_ATTEMPTS {
                let delay = retry_delay(
                    response.headers().get(reqwest::header::RETRY_AFTER),
                    attempt,
                );
                drop(response);
                sleep(delay).await;
                continue;
            }
            return Ok(response);
        }
        Err("Spotify API request exhausted its retries.".into())
    }

    async fn get_all_pages<T: DeserializeOwned>(
        &self,
        token: &CachedToken,
        url: &str,
        fixed_query: &[(String, String)],
    ) -> Result<Vec<T>, ProviderError> {
        let mut items = Vec::new();
        let mut offset = 0usize;
        loop {
            let mut query = fixed_query.to_vec();
            query.push(("limit".into(), PAGE_LIMIT.to_string()));
            query.push(("offset".into(), offset.to_string()));
            let page: SpotifyPage<T> = self.send_json(self.api_get(token, url, &query)).await?;
            let count = page.items.len();
            let has_more = page_has_more(&page, offset, count);
            if count == 0 && has_more {
                return Err(ProviderError::Fatal(
                    "Spotify pagination reported more data but returned an empty page.".into(),
                ));
            }
            items.extend(page.items);
            if !has_more {
                return Ok(items);
            }
            offset = offset.checked_add(count).ok_or_else(|| {
                ProviderError::Fatal("Spotify pagination offset overflowed.".into())
            })?;
        }
    }
}

fn playlist_json(name: String, tracks: Vec<Value>, total: usize) -> Value {
    json!({
        "loadType": "playlist",
        "data": {
            "info": { "name": name, "selectedTrack": 0 },
            "pluginInfo": { "totalTracks": total, "isPartial": tracks.len() < total },
            "tracks": tracks
        }
    })
}

fn track_records(tracks: Vec<TrackMetadata>) -> Result<Vec<SpotifyTrackRecord>, String> {
    tracks.into_iter().map(TrackMetadata::into_record).collect()
}

/// Cache key for one metadata request.
fn metadata_key(operation: &MetadataOp) -> Arc<str> {
    let key = match operation {
        MetadataOp::Track(id) => format!("track:{id}"),
        MetadataOp::Album(id) => format!("album:{id}"),
        MetadataOp::Playlist(id) => format!("playlist:{id}"),
        MetadataOp::Artist(id) => format!("artist:{id}"),
        MetadataOp::Search(query) => format!("search:{}", query.to_lowercase()),
    };
    Arc::from(key.as_str())
}

#[derive(Clone)]
pub(super) enum MetadataOp {
    Track(String),
    Album(String),
    Playlist(String),
    Artist(String),
    Search(String),
}

pub(super) enum Metadata {
    Track(TrackMetadata),
    Collection {
        name: String,
        tracks: Vec<TrackMetadata>,
    },
    Search(Vec<TrackMetadata>),
}

impl Clone for Metadata {
    fn clone(&self) -> Self {
        match self {
            Metadata::Track(track) => Metadata::Track(track.clone()),
            Metadata::Collection { name, tracks } => Metadata::Collection {
                name: name.clone(),
                tracks: tracks.clone(),
            },
            Metadata::Search(tracks) => Metadata::Search(tracks.clone()),
        }
    }
}

impl Metadata {
    fn into_collection(self, label: &str) -> Result<(String, Vec<TrackMetadata>), String> {
        match self {
            Metadata::Collection { name, tracks } => Ok((name, tracks)),
            _ => Err(format!("Spotify returned an unexpected {label} payload.")),
        }
    }
}

/// Maps every input record to its position in a de-duplicated list. Playlists
/// often repeat songs; this makes each unique Spotify track resolve once while
/// preserving the original order.
fn deduplicate_records<'a>(
    records: &[&'a SpotifyTrackRecord],
) -> (Vec<&'a SpotifyTrackRecord>, Vec<usize>) {
    let mut index_by_id: HashMap<&str, usize> = HashMap::new();
    let mut unique = Vec::new();
    let mut mapping = Vec::with_capacity(records.len());
    for record in records {
        let id = record.track.identifier.as_str();
        match index_by_id.get(id) {
            Some(&index) => mapping.push(index),
            None => {
                index_by_id.insert(id, unique.len());
                mapping.push(unique.len());
                unique.push(*record);
            }
        }
    }
    (unique, mapping)
}

fn limit_tracks(mut tracks: Vec<TrackMetadata>, limit: Option<usize>) -> Vec<TrackMetadata> {
    if let Some(limit) = limit {
        tracks.truncate(limit.max(1));
    }
    tracks
}

#[derive(Debug)]
pub(super) enum ProviderError {
    /// The token was rejected; try the next configured provider.
    Auth(String),
    /// The resource itself failed; retrying with another provider will not help.
    Fatal(String),
}

impl ProviderError {
    pub(super) fn message(&self) -> &str {
        match self {
            ProviderError::Auth(message) | ProviderError::Fatal(message) => message,
        }
    }
}

/// Provider-independent track metadata. Official Web API and anonymous
/// Pathfinder responses are both normalised into this shape, keeping audio
/// resolution identical for every auth mode.
#[derive(Clone)]
pub(super) struct TrackMetadata {
    id: String,
    title: String,
    artists: Vec<String>,
    duration_ms: i64,
    isrc: Option<String>,
    artwork_url: Option<String>,
    album_name: Option<String>,
    release_date: Option<String>,
    explicit: Option<bool>,
    uri: Option<String>,
}

impl TrackMetadata {
    fn into_record(self) -> Result<SpotifyTrackRecord, String> {
        if self.id.is_empty() || !self.id.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
            return Err("Spotify returned a track with an invalid ID.".into());
        }
        // Spotify's own API gives a `spotify:track:ID` uri, which Discord cannot
        // turn into a clickable title. Players need the web link in `info.uri`.
        let web_url = format!("https://open.spotify.com/track/{}", self.id);
        let spotify_uri = self
            .uri
            .filter(|uri| uri.starts_with("spotify:"))
            .or_else(|| Some(web_url.clone()));
        let uri = Some(web_url);
        let author = if self.artists.is_empty() {
            "Unknown".to_string()
        } else {
            self.artists.join(", ")
        };
        let track = Track {
            identifier: self.id,
            title: self.title,
            author,
            length: self.duration_ms.max(0),
            is_stream: false,
            uri: uri.clone(),
            artwork_url: self.artwork_url,
            isrc: self.isrc,
            source_name: "spotify".into(),
        };
        Ok(SpotifyTrackRecord {
            track,
            spotify_uri,
            album_name: self.album_name,
            release_date: self.release_date,
            explicit: self.explicit,
        })
    }
}

fn is_retryable(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

fn page_has_more<T>(page: &SpotifyPage<T>, offset: usize, count: usize) -> bool {
    page.next.is_some()
        || page
            .total
            .map(|total| offset.saturating_add(count) < total)
            .unwrap_or(count == PAGE_LIMIT)
}

fn retry_delay(retry_after: Option<&reqwest::header::HeaderValue>, attempt: usize) -> Duration {
    let seconds = retry_after
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or_else(|| Duration::from_millis(250 * (1u64 << attempt.min(4))));
    seconds.min(MAX_RETRY_DELAY)
}

async fn api_error(response: Response) -> String {
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    let detail = serde_json::from_str::<Value>(&body)
        .ok()
        .and_then(|value| {
            value
                .pointer("/error/message")
                .or_else(|| value.get("error_description"))
                .or_else(|| value.get("error"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .filter(|detail| !detail.is_empty())
        .map(|detail| format!(" {detail}"))
        .unwrap_or_default();
    match status {
        StatusCode::NOT_FOUND => {
            format!("Spotify item was not found or is not accessible (HTTP {status}).{detail}")
        }
        StatusCode::FORBIDDEN => format!(
            "Spotify denied this request (HTTP {status}); check the app's API access and market.{detail}"
        ),
        _ => format!("Spotify API request failed with HTTP {status}.{detail}"),
    }
}

async fn response_detail(response: Response) -> String {
    let body = response.text().await.unwrap_or_default();
    if body.trim().is_empty() {
        return String::new();
    }
    let detail = serde_json::from_str::<Value>(&body)
        .ok()
        .and_then(|value| {
            value
                .pointer("/error/message")
                .or_else(|| value.get("error_description"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| {
            body.chars()
                .map(|character| {
                    if character.is_control() {
                        ' '
                    } else {
                        character
                    }
                })
                .take(300)
                .collect()
        });
    format!(": {detail}")
}

#[derive(Debug, PartialEq, Eq)]
enum SpotifyIdentifier {
    Track(String),
    Playlist(String),
    Album(String),
    Artist(String),
}

pub fn is_spotify_identifier(value: &str) -> bool {
    parse_spotify_identifier(value).is_some()
}

fn parse_spotify_identifier(value: &str) -> Option<SpotifyIdentifier> {
    if let Some(uri) = value.strip_prefix("spotify:") {
        let (kind, id) = uri.split_once(':')?;
        return make_identifier(kind, id);
    }
    let url = reqwest::Url::parse(value).ok()?;
    if url.host_str()? != "open.spotify.com" {
        return None;
    }
    let segments: Vec<_> = url.path_segments()?.collect();
    let (index, kind) = segments.iter().enumerate().find_map(|(index, segment)| {
        matches!(*segment, "track" | "playlist" | "album" | "artist").then_some((index, *segment))
    })?;
    make_identifier(kind, segments.get(index + 1)?)
}

fn make_identifier(kind: &str, id: &str) -> Option<SpotifyIdentifier> {
    if id.is_empty() || id.len() > 128 || !id.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return None;
    }
    match kind {
        "track" => Some(SpotifyIdentifier::Track(id.into())),
        "playlist" => Some(SpotifyIdentifier::Playlist(id.into())),
        "album" => Some(SpotifyIdentifier::Album(id.into())),
        "artist" => Some(SpotifyIdentifier::Artist(id.into())),
        _ => None,
    }
}

#[derive(Deserialize)]
#[serde(bound(deserialize = "T: Deserialize<'de>"))]
struct SpotifyPage<T> {
    #[serde(default)]
    items: Vec<T>,
    next: Option<String>,
    total: Option<usize>,
}

#[derive(Deserialize)]
struct PlaylistMetadata {
    name: String,
}

#[derive(Deserialize)]
struct PlaylistItem {
    track: Option<SpotifyTrack>,
    item: Option<SpotifyTrack>,
}

#[derive(Deserialize)]
struct SearchResponse {
    tracks: SearchTracks,
}

#[derive(Deserialize)]
struct SearchTracks {
    #[serde(default)]
    items: Vec<SpotifyTrack>,
}

#[derive(Deserialize)]
struct SpotifyTrack {
    id: Option<String>,
    name: String,
    #[serde(default)]
    artists: Vec<Artist>,
    #[serde(default)]
    duration_ms: i64,
    #[serde(default)]
    external_urls: ExternalUrls,
    album: Option<AlbumMetadata>,
    #[serde(default)]
    external_ids: ExternalIds,
    explicit: Option<bool>,
}

impl SpotifyTrack {
    fn into_metadata(
        self,
        parent_album: Option<&AlbumMetadata>,
    ) -> Result<TrackMetadata, ProviderError> {
        let identifier = self.id.ok_or_else(|| {
            ProviderError::Fatal("Spotify returned a track without an ID.".into())
        })?;
        let album = self.album.or_else(|| parent_album.cloned());
        let uri = self
            .external_urls
            .spotify
            .clone()
            .or_else(|| Some(format!("https://open.spotify.com/track/{identifier}")));
        Ok(TrackMetadata {
            id: identifier,
            title: self.name,
            artists: self.artists.into_iter().map(|artist| artist.name).collect(),
            duration_ms: self.duration_ms.max(0),
            isrc: self.external_ids.isrc,
            artwork_url: album
                .as_ref()
                .and_then(|album| album.images.first())
                .map(|image| image.url.clone()),
            album_name: album.as_ref().and_then(|album| album.name.clone()),
            release_date: album.and_then(|album| album.release_date),
            explicit: self.explicit,
            uri,
        })
    }
}

pub(super) struct SpotifyTrackRecord {
    track: Track,
    spotify_uri: Option<String>,
    album_name: Option<String>,
    release_date: Option<String>,
    explicit: Option<bool>,
}

impl SpotifyTrackRecord {
    fn plugin_info(&self) -> Value {
        json!({
            "spotify": {
                "id": self.track.identifier,
                "uri": self.spotify_uri,
                "album": self.album_name,
                "releaseDate": self.release_date,
                "explicit": self.explicit,
                "isrc": self.track.isrc
            }
        })
    }

    /// Spotify metadata as served by NodeLink: no YouTube lookup required.
    fn lazy_json(&self) -> Value {
        let mut value = self.track.to_json();
        value["pluginInfo"] = self.plugin_info();
        value
    }

    fn into_json(self, resolved: &Track) -> Value {
        let mut value = resolved.to_json();
        value["pluginInfo"] = self.plugin_info();
        value
    }
}

#[derive(Deserialize)]
struct Artist {
    name: String,
}

#[derive(Deserialize)]
struct ArtistMetadata {
    name: String,
}

#[derive(Clone, Deserialize)]
struct AlbumMetadata {
    id: Option<String>,
    name: Option<String>,
    release_date: Option<String>,
    #[serde(default)]
    images: Vec<Image>,
}

#[derive(Clone, Deserialize)]
struct Image {
    url: String,
}

#[derive(Default, Deserialize)]
struct ExternalUrls {
    spotify: Option<String>,
}

#[derive(Default, Deserialize)]
struct ExternalIds {
    isrc: Option<String>,
}

#[cfg(test)]
mod tests {
    #[test]
    fn spotify_uris_become_clickable_web_links() {
        let record = TrackMetadata {
            id: "4cOdK2wGLETKBW3PvgPWqT".into(),
            title: "Song".into(),
            artists: vec!["Artist".into()],
            duration_ms: 1000,
            isrc: None,
            artwork_url: None,
            album_name: None,
            release_date: None,
            explicit: None,
            uri: Some("spotify:track:4cOdK2wGLETKBW3PvgPWqT".into()),
        }
        .into_record()
        .unwrap();
        assert_eq!(
            record.track.uri.as_deref(),
            Some("https://open.spotify.com/track/4cOdK2wGLETKBW3PvgPWqT")
        );
        assert_eq!(
            record.spotify_uri.as_deref(),
            Some("spotify:track:4cOdK2wGLETKBW3PvgPWqT")
        );
    }

    use super::*;
    use crate::config::SpotifyConfig;

    #[test]
    fn parses_spotify_urls_and_uris_for_supported_item_types() {
        assert_eq!(
            parse_spotify_identifier(
                "https://open.spotify.com/intl-au/playlist/39JFxYWbBXksKrhW9EcO1o?si=share"
            ),
            Some(SpotifyIdentifier::Playlist("39JFxYWbBXksKrhW9EcO1o".into()))
        );
        assert_eq!(
            parse_spotify_identifier("spotify:track:dQw4w9WgXcQ"),
            Some(SpotifyIdentifier::Track("dQw4w9WgXcQ".into()))
        );
        assert_eq!(
            parse_spotify_identifier("spotify:album:album123"),
            Some(SpotifyIdentifier::Album("album123".into()))
        );
        assert_eq!(
            parse_spotify_identifier("https://open.spotify.com/artist/artist123"),
            Some(SpotifyIdentifier::Artist("artist123".into()))
        );
    }

    #[test]
    fn rejects_spoofed_hosts_and_invalid_ids() {
        assert!(!is_spotify_identifier(
            "https://open.spotify.com.evil/playlist/abc"
        ));
        assert!(!is_spotify_identifier("https://example.com/playlist/abc"));
        assert!(!is_spotify_identifier("spotify:playlist:not-an-id"));
    }

    #[test]
    fn maps_spotify_metadata_and_supports_both_playlist_item_shapes() {
        let item: PlaylistItem = serde_json::from_value(json!({
            "item": {
                "id": "track123",
                "name": "Example song",
                "artists": [{"name": "Artist One"}, {"name": "Artist Two"}],
                "duration_ms": 123000,
                "external_urls": {"spotify": "https://open.spotify.com/track/track123"},
                "external_ids": {"isrc": "USABC1234567"},
                "explicit": true,
                "album": {
                    "name": "Example album",
                    "release_date": "2024-01-02",
                    "images": [{"url": "https://example.com/art.jpg"}]
                }
            }
        }))
        .unwrap();
        let record = item
            .item
            .unwrap()
            .into_metadata(None)
            .unwrap()
            .into_record()
            .unwrap();
        assert_eq!(record.track.author, "Artist One, Artist Two");
        assert_eq!(record.track.isrc.as_deref(), Some("USABC1234567"));
        assert_eq!(record.album_name.as_deref(), Some("Example album"));
        assert_eq!(record.release_date.as_deref(), Some("2024-01-02"));
        assert_eq!(record.explicit, Some(true));
        assert_eq!(
            record.track.artwork_url.as_deref(),
            Some("https://example.com/art.jpg")
        );
    }

    fn metadata(id: &str) -> TrackMetadata {
        TrackMetadata {
            id: id.into(),
            title: format!("Track {id}"),
            artists: vec!["Artist".into()],
            duration_ms: 1_000,
            isrc: None,
            artwork_url: None,
            album_name: None,
            release_date: None,
            explicit: None,
            uri: None,
        }
    }

    #[test]
    fn duplicate_playlist_entries_resolve_once_and_keep_order() {
        let a = metadata("a").into_record().unwrap();
        let b = metadata("b").into_record().unwrap();
        let refs = vec![&a, &b, &a, &b, &a];
        let (unique, mapping) = deduplicate_records(&refs);
        assert_eq!(unique.len(), 2);
        assert_eq!(unique[0].track.identifier, "a");
        assert_eq!(unique[1].track.identifier, "b");
        assert_eq!(mapping, vec![0, 1, 0, 1, 0]);
    }

    #[test]
    fn collection_limits_truncate_before_resolution() {
        let tracks = || vec![metadata("a"), metadata("b"), metadata("c")];
        assert_eq!(limit_tracks(tracks(), Some(2)).len(), 2);
        assert_eq!(limit_tracks(tracks(), Some(0)).len(), 1);
        assert_eq!(limit_tracks(tracks(), None).len(), 3);
    }

    #[test]
    fn lazy_json_keeps_spotify_identity_and_metadata() {
        let record = metadata("track123").into_record().unwrap();
        let value = record.lazy_json();
        assert_eq!(value["info"]["sourceName"], "spotify");
        assert_eq!(
            value["info"]["uri"],
            "https://open.spotify.com/track/track123"
        );
        assert_eq!(value["info"]["identifier"], "track123");
        assert_eq!(value["pluginInfo"]["spotify"]["id"], "track123");
        assert!(Track::decode(value["encoded"].as_str().unwrap()).is_ok());
    }

    #[test]
    fn metadata_cache_keys_are_distinct_per_resource() {
        assert_eq!(
            metadata_key(&MetadataOp::Track("abc".into())).as_ref(),
            "track:abc"
        );
        assert_eq!(
            metadata_key(&MetadataOp::Search("Hello World".into())).as_ref(),
            "search:hello world"
        );
        assert_ne!(
            metadata_key(&MetadataOp::Playlist("x".into())),
            metadata_key(&MetadataOp::Album("x".into()))
        );
    }

    #[test]
    fn pagination_boundaries_are_detected() {
        let first_page: SpotifyPage<u8> = serde_json::from_value(json!({
            "items": [1],
            "total": 2,
            "next": "next-page"
        }))
        .unwrap();
        let last_page: SpotifyPage<u8> = serde_json::from_value(json!({
            "items": [2],
            "total": 2,
            "next": null
        }))
        .unwrap();
        assert!(page_has_more(&first_page, 0, 1));
        assert!(!page_has_more(&last_page, 1, 1));
    }

    fn anonymous_config() -> SpotifyConfig {
        SpotifyConfig {
            enabled: true,
            ..SpotifyConfig::default()
        }
    }

    fn test_source(config: &SpotifyConfig) -> SpotifySource {
        let resolve = ResolveConfig {
            mode: ResolveMode::Lazy,
            ..ResolveConfig::default()
        };
        let cache = CacheConfig::default();
        SpotifySource::new(config, &resolve, &cache).unwrap()
    }

    fn live_source() -> SpotifySource {
        test_source(&anonymous_config())
    }

    #[tokio::test]
    #[ignore = "hits the live Spotify anonymous web-player endpoints"]
    async fn live_anonymous_metadata_smoke_test() {
        let source = live_source();
        let metadata = source
            .metadata(&MetadataOp::Track("4cOdK2wGLETKBW3PvgPWqT".into()))
            .await
            .unwrap();
        let Metadata::Track(track) = metadata else {
            panic!("expected a track");
        };
        assert_eq!(track.title, "Never Gonna Give You Up");
        assert_eq!(track.artists, vec!["Rick Astley"]);
        assert_eq!(track.duration_ms, 213_573);
        assert_eq!(track.isrc.as_deref(), Some("GBARL9300135"));
        assert_eq!(track.release_date.as_deref(), Some("1987-11-12"));
        assert!(track.artwork_url.is_some());
    }

    #[tokio::test]
    #[ignore = "hits the live Spotify anonymous web-player endpoints"]
    async fn live_anonymous_album_paginates() {
        let source = live_source();
        let (name, tracks) = source
            .metadata(&MetadataOp::Album("5Z9iiGl2FcIfa3BMiv6OIw".into()))
            .await
            .unwrap()
            .into_collection("album")
            .unwrap();
        assert_eq!(name, "Whenever You Need Somebody");
        assert_eq!(tracks.len(), 10);
        assert!(tracks.iter().any(|track| track.isrc.is_some()));
    }

    #[tokio::test]
    #[ignore = "hits the live Spotify anonymous web-player endpoints"]
    async fn live_anonymous_large_playlist_paginates() {
        let source = live_source();
        let (name, tracks) = source
            .metadata(&MetadataOp::Playlist("37i9dQZF1DX4UtSsGT1Sbe".into()))
            .await
            .unwrap()
            .into_collection("playlist")
            .unwrap();
        assert_eq!(name, "All Out 80s");
        assert_eq!(tracks.len(), 150);
        assert!(tracks.iter().all(|track| !track.title.is_empty()));
    }

    #[tokio::test]
    #[ignore = "hits the live Spotify anonymous web-player endpoints"]
    async fn live_anonymous_artist_and_search() {
        let source = live_source();
        let (name, tracks) = source
            .metadata(&MetadataOp::Artist("0gxyHStUsqpMadRV0Di1Qt".into()))
            .await
            .unwrap()
            .into_collection("artist")
            .unwrap();
        assert!(name.contains("Rick Astley"));
        assert!(!tracks.is_empty());

        let metadata = source
            .metadata(&MetadataOp::Search("never gonna give you up".into()))
            .await
            .unwrap();
        let Metadata::Search(tracks) = metadata else {
            panic!("expected search results");
        };
        assert!(!tracks.is_empty());
        assert!(tracks
            .iter()
            .any(|track| track.title.contains("Never Gonna")));
    }
}
