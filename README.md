# whimslink

A Lavalink v4-compatible audio node.

## Run it with just `index.js`

Copy [`index.js`](index.js) into an empty folder on any machine with Node.js,
make it your server's startup file, and run it:

```sh
node index.js
```

That's the whole install:

1. The first run downloads the correct binary for your OS/architecture from
   [GitHub releases](https://github.com/whims00/whimslink/releases)
   (linux/windows/macos, x64/arm64), verifies its SHA-256 checksum, and puts
   it in `./bin`.
2. It runs the binary. On first start a `config.toml` is created next to
   `index.js` with a randomly generated server password — it's printed in
   the log. Edit `config.toml` to change it (or set `WHIMSLINK_PASSWORD`).
3. Every 10 minutes it checks for a new release, installs it in place, and
   restarts. Each check is logged (`[update]`) with the release's name and
   description when a new version is found. If a new version crashes
   immediately after updating, the old
   one is restored automatically. Set `WHIMSLINK_AUTO_UPDATE=false` to
   disable this and pin whatever is in `./bin`.

`index.js` updates itself too: when a release includes a newer `index.js`, it
verifies the SHA-256 checksum and syntax, replaces the launcher file, and
relaunches itself (keeping the same process/panel lifetime and signals). Set
`WHIMSLINK_UPDATE_LAUNCHER=false` to update only the binary. Routine update
checks are silent — the log only speaks up when a version is actually
installed or a check starts failing. In a git checkout, launcher self-update
is skipped while `index.js` has uncommitted changes, so local development
isn't overwritten.

> **Upgrading from a very old launcher:** launchers from before launcher
> self-update existed (e.g. `v0.1.0-build.16`) can't fetch a new `index.js`
> themselves, but they *do* download the newest binary — and that binary
> checks on startup whether the `index.js` next to it matches the latest
> release, replaces it if not (SHA-256 verified), and hands over to the new
> launcher. So old servers upgrade their launcher automatically within one
> binary update cycle; no manual copy is needed.

`index.js` has no dependencies (no `npm install`, not even `package.json`),
so it works in a bare Node server/panel with `index.js` as the entrypoint.

### Environment variables

| Variable | Meaning |
| --- | --- |
| `PORT` / `HOST` | Bound address; generic hosts inject these (also honoured by the binary directly) |
| `WHIMSLINK_PORT`, `WHIMSLINK_HOST`, `WHIMSLINK_PASSWORD` | Override `config.toml` |
| `WHIMSLINK_AUTO_UPDATE=false` | Don't download or update; just run `./bin/whimslink` |
| `WHIMSLINK_UPDATE_LAUNCHER=false` | Keep the current `index.js` (binary updates still run) |
| `WHIMSLINK_UPDATE_MINUTES` | Update check interval (default `10`) |
| `WHIMSLINK_REPO` | Release repo to track (default `whims00/whimslink`) |
| `GITHUB_TOKEN` | Only needed if the release repo is private |
| `WHIMSLINK_*` (see `config.example.toml`) | Spotify keys, audio tools, resolve/cache tuning, … |

### Audio playback tools

Voice playback shells out to `ffmpeg` and `yt-dlp`; install them on the
server if you want playable audio (`WHIMSLINK_FFMPEG_PATH` /
`WHIMSLINK_YTDLP_PATH` override the paths). Without them the node still
starts and serves metadata/search — playback just fails with a clear
warning in the log.


### Setup and diagnosis commands

Run these from the folder with `config.toml` (or pass the paths where noted):

```sh
whimslink config check                 # validate config, unknown keys, typos and env overrides
whimslink doctor                       # config, tools, permissions, port, public URL, YouTube/Spotify reachability, auth
whimslink init local                   # create config.toml from a preset: local, pterodactyl, vps, proxy
whimslink init pterodactyl --path config.toml --force
whimslink install-tools                # download verified yt-dlp (and Linux ffmpeg) into ./tools
whimslink install-tools --write-config # also point audio.ffmpeg_path / audio.ytdlp_path at ./tools
whimslink get-oauth-token android-vr --write-config  # save a token into [sources.youtube] without losing comments
```

`doctor` checks ffmpeg and yt-dlp in parallel and reports the real reason for a failure (missing file, permission denied, wrong architecture, non-zero exit, timeout) with one fix per failure. Tool checks and public IP lookup are cached so repeated checks are cheap.

### New config options

All of these live in `config.example.toml` with comments:

- `server.public_port` and `server.public_url` (or `WHIMSLINK_PUBLIC_PORT` / `WHIMSLINK_PUBLIC_URL`) for NAT/Pterodactyl startup links.
- `[sources.youtube].proxies`, `[sources.spotify].proxies`, `[sources.soundcloud].proxies` for per-source proxies. YouTube rotates proxies on `LOGIN_REQUIRED`/403/network failures, cools down failing proxies and exposes health in logs, `/healthz` and `/metrics`.
- `[fallback]` for the fallback source chain (`enabled`, `sources`, `mirror_official_albums`).
- `[rate_limit]` with global, per-IP, per-route (`[[rate_limit.rules]]`) limits, independent windows/bursts, in-flight concurrency caps, trusted proxy headers and exempt paths.
- `cache.disk_preset` (`off`, `small`, `balanced`, `large`, `panel`) for restart-heavy panels.
- `[logging] level = "info"` accepts `error`, `warn`, `info`, `debug`, `trace`, `off`, friendly presets (`quiet`, `normal`, `verbose`, `everything`) or filter directives such as `"info,whimslink::ytstream=debug"`. `[logging.tags]` sets per-system levels, e.g. `youtube = "debug"` or `player = "warn"`.
- `[logging] format = "json"` (or `json = true`) for structured JSON lines.
- `player.prefetch_next` resolves the queued next track while the current one plays.
- SIGHUP hot reloads log level/tag overrides, YouTube OAuth tokens/cookies and proxies without dropping sessions (`kill -HUP <pid>`).
- `GET /healthz` returns secret-free readiness, auth, tool, cache and last upstream error status. `GET /metrics` exposes Prometheus text metrics.
- Built-in dashboard at `/` / `/dashboard` and documentation at `/docs` (both served by the node itself, no separate website needed).
- `POST /v4/loadtracks`, `GET/POST /v4/loadstream`, numbered search prefixes such as `ytsearch5:query`, and `amsearch:` as an alias for `admsearch:`.

## Development

```sh
cargo build --release
./target/release/whimslink
```

Pushing to `main` (or starting the workflow manually from the Actions tab)
builds a GitHub release — tagged `v<version>-build.<run>` (for example
`v0.1.0-build.15`), named `WhimsLink v0.1.0 (build 15)` and marked as
*latest*, which is what `index.js` polls. The same version is compiled into
the binary, so `whimslink --version` and the startup log show the exact
release that is running. Each release contains:

| File | What it is |
| --- | --- |
| `whimslink-linux-x64` | Binary for Linux x86_64 (static musl build, runs on any distro) |
| `whimslink-linux-arm64` | Binary for Linux ARM64 (e.g. Raspberry Pi, ARM servers) |
| `whimslink-win32-x64.exe` | Binary for Windows x86_64 |
| `whimslink-darwin-arm64` | Binary for macOS on Apple Silicon |
| `index.js` | The launcher — copy this one file to a server and you're done |
| `SHA256SUMS` | Checksums of the above; `index.js` verifies its download against this |

No source, config, or dependencies are included — each binary is
self-contained (it writes its own default `config.toml` on first run).
