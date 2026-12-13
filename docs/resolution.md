# Resolution, caching and performance

How WhimsLink turns Spotify metadata into playable audio, and why it loads
collections as fast as NodeLink.

## Lazy by default

NodeLink answers a Spotify load with Spotify metadata — `sourceName` is
`"spotify"`, `uri` is the `open.spotify.com` URL — and resolves the YouTube
audio when a track is actually played. WhimsLink defaults to the same
behaviour:

| | `mode = "lazy"` (default) | `mode = "eager"` |
| --- | --- | --- |
| Playlist/album/artist/search response | Spotify metadata immediately | Every track resolved to YouTube first |
| `loadtracks` latency | One metadata request | Metadata + N audio lookups |
| First play | Resolved then cached | Instant |
| `?resolve=audio`, `?eager=true` | Forces eager for one request | no-op |

Lazy loads also **warm the cache**: the first `prefetch_tracks` (default 10)
tracks are resolved in a bounded background task, so the first few plays are
already fast without delaying the response. `prefetch = false` disables this.

Clients that need YouTube URIs up front (for example a load test) can ask for
them per request without changing the config:

```sh
GET /v4/loadtracks?identifier=https://open.spotify.com/playlist/...&resolve=audio
```

## Pipeline

1. **Spotify metadata** — official client credentials → native anonymous web
   player → optional external token service. Only the token provider differs;
   Pathfinder GraphQL and SpClient are shared.
2. **Deduplicate** — duplicate tracks in a playlist are resolved once.
3. **YouTube search** — YouTube Music InnerTube (`WEB_REMIX`, songs filter)
   first, which returns structured artist/album/duration; then plain `WEB`
   search, then a `WEB` ISRC search when the source track has an ISRC.
4. **Match** — title/artist similarity plus a duration gate (±10 % or 10 s).
   Remix/live/instrumental/karaoke/cover/sped-up/acoustic variants are rejected
   unless the source asked for them, and required when the source includes
   them.
5. **Cache** — the result is stored under an ISRC key when possible, otherwise
   a normalized `title|artist|duration-bucket` key.

## Caches

| Cache | Key | Default TTL | Purpose |
| --- | --- | --- | --- |
| Spotify metadata | resource + id/query | 1 hour | Re-load the same playlist without hitting Pathfinder |
| ISRC | Spotify track id | 1 hour | Avoid re-asking SpClient |
| Resolved tracks | resolution key | 24 hours | Instant repeated loads/plays |
| Negative | resolution key | 5 minutes | Fail fast on tracks with no match |

All caches are bounded and sharded with TTL + LRU eviction. Concurrent misses
for the same key are coalesced by single-flight, so ten clients asking for the
same playlist cause one upstream lookup, not ten.

Set `cache.disk = true` to persist the resolved-track cache across restarts
(`disk_path`, default `whimslink-cache.json`). It is flushed periodically and
on graceful shutdown.

## Reliability

* **Bounded concurrency** — `resolve.concurrency` caps simultaneous upstream
  lookups node-wide.
* **Retries** — transient failures are retried with exponential backoff and
  jitter (`request_attempts`, default 2).
* **Circuit breaker** — after `breaker_threshold` consecutive failures the
  source is skipped for `breaker_cooldown_seconds`, then a single probe is
  allowed. State is visible in `/v4/stats`.
* **Negative cache** — unmatched tracks are remembered briefly so a bad playlist
  cannot cause repeated searches.
* **Session ownership** — players belong to their WebSocket session. Closing the
  socket removes that session's players, so a stopped or crashed client cannot
  leave stale entries behind. The registry is also bounded: at `max_players` it
  evicts the least recently updated player instead of refusing new ones.

## Observability

Interactive terminals update consecutive identical log entries in place and show
Spotify cache-prefetch progress. Redirected and non-interactive output keeps the
normal one-line log format.

`GET /v4/stats` includes:

```json
{
  "cache": {
    "metadata": { "entries": 12, "hits": 40, "misses": 3, "hitRate": 0.93 },
    "isrc":     { "entries": 90, "hits": 5,  "misses": 1, "hitRate": 0.83 },
    "tracks":   { "entries": 150, "hits": 120, "misses": 30, "hitRate": 0.8 },
    "misses":   { "entries": 1, "hits": 8, "misses": 1, "hitRate": 0.88 }
  },
  "resolve": {
    "mode": "lazy",
    "resolved": 150,
    "failed": 0,
    "freeSlots": 12,
    "breakerOpen": false
  }
}
```

## Tuning

* More CPU/network headroom: raise `resolve.concurrency` (16 is a good start).
* Large playlists and cold cache: raise `prefetch_tracks` so more of the first
  session is warm.
* Shared node with many guilds: keep prefetch modest and let the 24 h track
  cache absorb repeat plays.
* Memory: `cache.max_entries` bounds each cache; 20 000 resolved tracks is
  small (a few MB).
* Slow or flaky upstream: lower `concurrency`, keep `request_attempts = 2`,
  raise `negative_ttl_seconds` slightly.

## Tests

```sh
cargo fmt --check
cargo check
cargo clippy --all-targets
cargo test                       # unit tests, no network
cargo test live_ -- --ignored    # live Spotify smoke tests
```

Unit tests cover cache expiry/LRU, single-flight coalescing and cancellation,
retries, the circuit breaker, disk round-trips, playlist pagination/deduplication,
matching (artist, duration, variants), and collection limits.

## Measured performance

Environment: Apple M1, macOS 26.5, anonymous Spotify web-player, market `US`,
loopback HTTP, one run per row (network-bound, so expect variance). All rows
were measured after a warm-up request, so they exclude the one-off anonymous
token bootstrap. "Before" is the previous eager-only build running as a debug
binary with no server-side cache; "after" is the optimized release binary. A
Spotify playlist of 150 tracks and a 544-track playlist were used, plus a
17-track album.

| Scenario | Before | After (lazy) | After (eager) |
| --- | --- | --- | --- |
| Single track, first load | 4.9 s | **0.57 s** | — |
| Single track, repeat load | 2.8 s | **0.001 s** | — |
| 10-track eager playlist | 11.5 s | — | — |
| 150-track lazy playlist | — | **1.85 s** | — |
| 544-track lazy playlist | — | **1.70 s** | — |
| 25-track limited eager load | — | — | **2.90 s** |
| 17-track album eager load | — | 0.47 s (metadata) | **1.78 s** |
| First play of a lazy track | — | **0.72 s** | 0 s (pre-resolved) |
| Second play of the same track | — | **0.06 s** | 0 s |
| 10 concurrent cold playlist loads | 10 upstream fetches | **1.30 s each, one fetch** | — |
| Resident memory after the run | — | **34 MB** | **34 MB** |

The debug build of the same code measured 0.58 s / 2.1 s / 2.6 s for the single
track / 150-track / 544-track cases, so the gains are architectural (lazy
metadata, parallel pagination, caching, single-flight) rather than only the
optimizer. The 544-track playlist is fetched as six pages concurrently, which
is why it is not slower than the 150-track playlist.

Notes:

* Repeat loads and plays are served from the in-memory cache in about 1 ms.
* The first play pays the YouTube search; subsequent plays of the same track
  (including from another guild) are cache hits.
* `prefetch_tracks = 10` means the first ten tracks of a lazy collection are
  already resolved before the first player asks for them, so their first play
  is usually a cache hit too.
* These numbers are single-run observations over a normal internet connection.
  They are not a substitute for benchmarking on your own host.

## Audio streaming

WhimsLink now decodes and streams audio to Discord. When `[audio] enabled = true`
(the default) and a player update carries voice credentials (`token`,
`endpoint`, `sessionId`, `channelId`), WhimsLink:

1. Resolves Spotify tracks to YouTube audio lazily (cached, single-flight).
2. Starts ffmpeg, which decodes the source to 48 kHz stereo Opus in an Ogg
   stream.
3. Opens the Discord voice gateway (WebSocket `?v=8`), identifies, discovers
   the public UDP address, and selects `aead_xchacha20_poly1305_rtpsize`
   transport encryption.
4. Negotiates DAVE end-to-end encryption via the `davey` crate (OpenMLS):
   sends the MLS key package, processes proposals/commits/welcome, and executes
   transitions so Opus frames are E2EE-encrypted.
5. Paces and sends encrypted Opus frames over UDP in real time, with RTP
   headers, sequence numbers, timestamps, and an incrementing nonce.

Voice connections are owned by the Lavalink session: when the client's WebSocket
closes, its players, voice connections, and playback tracks are released
automatically. A track that fails to start (bad URL, missing codec, timeout)
emits a `TrackExceptionEvent` and a `TrackEndEvent` with reason `loadFailed`
instead of silently playing silence.

Audio can be disabled entirely with `[audio] enabled = false`, in which case
WhimsLink keeps resolving metadata and tracks but never connects to a voice
server — useful for nodes that only expose the loadtracks/stats API.
