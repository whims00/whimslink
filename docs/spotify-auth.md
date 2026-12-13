# Spotify authentication

WhimsLink resolves Spotify URLs and `spsearch:` queries with no mandatory
Spotify account. Authentication providers are tried in this order:

| Priority | Provider | Requirements | Used for |
| --- | --- | --- | --- |
| 1 | Official client credentials | `client_id` **and** `client_secret` | Spotify Web API (`api.spotify.com/v1`) |
| 2 | Native anonymous web player | none (default) | Spotify Pathfinder GraphQL + SpClient metadata |
| 3 | External token service | explicitly enabled | Pathfinder GraphQL + SpClient, like anonymous |

The first provider that returns a token wins. If Spotify rejects a token with
HTTP 401/403, WhimsLink invalidates it, moves on to the next provider, and
retries the load. Empty or partial credentials never stop startup: with only
one client credential set, official auth is skipped with a warning.

## Configuration

`config.toml`:

```toml
[sources.spotify]
enabled = true
country = "AU"
client_id = ""
client_secret = ""
external_auth_enabled = false
external_auth_url = "http://get.1lucas1apk.fun/spotify/gettoken"
```

Environment overrides (`WHIMSLINK_*` wins when both are set):

| Variable | Purpose |
| --- | --- |
| `WHIMSLINK_SPOTIFY_CLIENT_ID` / `SPOTIFY_CLIENT_ID` | Official app client ID |
| `WHIMSLINK_SPOTIFY_CLIENT_SECRET` / `SPOTIFY_CLIENT_SECRET` | Official app client secret |
| `WHIMSLINK_SPOTIFY_EXTERNAL_AUTH_ENABLED` / `SPOTIFY_EXTERNAL_AUTH_ENABLED` | `true`/`false`; opt in to the external service |
| `WHIMSLINK_SPOTIFY_EXTERNAL_AUTH_URL` / `SPOTIFY_EXTERNAL_AUTH_URL` | External endpoint URL |

The external service is only contacted when enabled, and always last. It must
return JSON containing `accessToken` (or `access_token`) and may include
`accessTokenExpirationTimestampMs` or `expires_in`. Plain HTTP is accepted for
the default endpoint; both schemes require a host.

## Native anonymous implementation

This mirrors NodeLink's bootstrap flow:

1. Fetch Spotify server time from `https://open.spotify.com/api/server-time`.
2. Decode the embedded obfuscated TOTP secret (`version 61`, with 60/59
   fallbacks) and generate RFC 6238 codes (HMAC-SHA1, 6 digits).
3. Exchange `totp`, `totpServer` and `totpVer` for a web-player token at
   `https://open.spotify.com/api/token`.
4. Cache the token with a 60 s refresh margin and renew automatically.
5. If every embedded secret is rejected, fetch the community secret dictionary
   from `xyloflake/spot-secrets-go` (cached for one hour) and retry once.

No access token is written to a log or included in an error message.

Anonymous tokens are web-player tokens, so metadata uses the internal APIs the
Spotify web player itself calls:

* Pathfinder GraphQL (`api-partner.spotify.com/pathfinder/v2/query`) for tracks,
  albums, playlists, artists and search.
* SpClient (`spclient.wg.spotify.com/metadata/4/track/<hex>`) for ISRC, release
  date, duration and cover art. Spotify track IDs are converted from base62 to
  hex for this endpoint.

Collections are paginated (100 items per request); pages after the first are
fetched concurrently, bounded by `resolve.concurrency`, so a large playlist
costs roughly one round-trip instead of one per page. Metadata is normalised
into one provider-independent shape, so audio resolution is identical in every
auth mode and still uses the existing YouTube Music / YouTube resolvers.

## Supported identifiers

* `https://open.spotify.com/track/<id>` and `spotify:track:<id>`
* `https://open.spotify.com/album/<id>` and `spotify:album:<id>`
* `https://open.spotify.com/playlist/<id>` and `spotify:playlist:<id>`
* `https://open.spotify.com/artist/<id>` and `spotify:artist:<id>`
* `spsearch:<query>` (up to 10 tracks)

Returned track metadata includes title, artists, duration, ISRC, artwork, album
name, release date and the explicit flag.

`/v4/loadtracks` also accepts an optional `limit` query parameter (1-500) for
collection identifiers. WhimsLink then resolves only that many tracks before
answering, instead of resolving an entire playlist. Standard Lavalink clients
omit it and get the full collection. Unmatchable tracks in a collection are
skipped rather than failing the whole load; a single track identifier still
fails hard if no audio match exists.

## Verified providers

Checked against the live Spotify endpoints on 2026-12-10:

* Native anonymous: **working** — token granted (`isAnonymous: true`), all
  metadata queries and ISRC enrichment succeed.
* External token service: **not working at the default URL** — it redirects to
  HTTPS and currently returns a Cloudflare Tunnel error. The fallback path
  handles the failure safely; enable it only with a service you control.
* Official client credentials: **implemented but not exercised** — no
  credentials were available during testing. It uses the standard
  `accounts.spotify.com/api/token` client-credentials flow and the public Web
  API. Private/user library data still requires user-authorized OAuth and is
  out of scope.

## Tests

```sh
cargo fmt
cargo check
cargo test                      # unit tests, no network
cargo test live_ -- --ignored   # live Spotify smoke tests
```

Live results at the time of writing:

* single track: title, artist, 213 573 ms duration, ISRC `GBARL9300135`,
  release date `1987-11-12`, artwork present;
* album `Whenever You Need Somebody`: 10/10 tracks resolved;
* playlist `All Out 80s`: 150 tracks returned across two pages;
* artist top tracks and `spsearch:` results returned and resolved;
* end-to-end `loadtracks?resolve=audio` (eager) returned a YouTube track with
  Spotify `pluginInfo` (ID, URI, album, release date, explicit flag, ISRC);
  without `resolve=audio` the same request returns the Spotify metadata track
  immediately and the audio is resolved when it is played. See
  [`resolution.md`](resolution.md);
* excluding anonymous auth with the external service enabled produced a clear
  error without hanging or leaking a token.
