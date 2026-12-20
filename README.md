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

`index.js` has no dependencies (no `npm install`, not even `package.json`),
so it works in a bare Node server/panel with `index.js` as the entrypoint.

### Environment variables

| Variable | Meaning |
| --- | --- |
| `PORT` / `HOST` | Bound address; generic hosts inject these (also honoured by the binary directly) |
| `WHIMSLINK_PORT`, `WHIMSLINK_HOST`, `WHIMSLINK_PASSWORD` | Override `config.toml` |
| `WHIMSLINK_AUTO_UPDATE=false` | Don't download or update; just run `./bin/whimslink` |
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

## Development

```sh
cargo build --release
./target/release/whimslink
```

Pushing to `main` (or starting the workflow manually from the Actions tab)
builds a GitHub release — tagged `build-<run>-<attempt>` and marked as
*latest*, which is what `index.js` polls. Each release contains:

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
