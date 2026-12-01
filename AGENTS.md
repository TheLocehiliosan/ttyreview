# AGENTS.md — ttyreview

CLI to search public NetHack ttyrec servers (NAO + Hardfought), list recordings in a TUI, cache downloads as gzip, and play via an external player (`ipbt` / `ttyplay`).

Repository: https://github.com/TheLocehiliosan/ttyreview

## Commands

```bash
cargo run -- <player> [player…]
cargo run --                          # default_players, or TUI player editor (`p`)
cargo run -- init
cargo run -- config path|show|edit
cargo run -- cache path|clear [--lists-only]
cargo run -- hdf games                # list Hardfought game ids for hdf_games
# hidden: --fixtures (mock TUI list), --list (stdout debug dump)
```

Config (optional): `ttyreview config path` (XDG, e.g. `~/.config/ttyreview/config.toml`).  
`default_players`, `viewers` / `default_viewer`. Legacy `default_player` / `viewer_cmd` still load.  
Cache: XDG cache dir / `cache_dir` in config; ttyrecs as `.ttyrec.gz`, NAO archive lists under `archive-lists/` (24h TTL). Clear with `ttyreview cache clear` / `--lists-only`.  
NAO archive (`nao_archive_enabled`): Chromium CDP browse into persistent `nao-chromium-profile/` beside config; wait for CF in-window. Override browser with `TTYREVIEW_BROWSER`. Soft warning when CF times out.  
Hardfought: www.hardfought.org `/nh/{game_id}/browsettyrec-{region}.php` only (index: `/nethack/ttyrecs/`); no regional userdata hosts.  
`hdf_games` holds Hardfought **game ids** (e.g. `nethack`, `evil`, `xnh`); list them with `ttyreview hdf games`. Defaults: `nethack`, `nh343`, `tnnt`, `nethackathon`.

**Terminology:** CLI `PLAYER`(s) / `default_players` = NetHack accounts; `viewers` = ttyrec tools (`ipbt`/`ttyplay`). Multi-account lists show a player column.  
TUI: `r` refresh fetch; `p` edit players (Enter add/apply, Del remove, Ctrl-S search).

Default viewer argv: `ipbt --utf8-linedraw -u -T {file}`.

## Locked decisions

- Rust + Tokio + ratatui; suspend-and-exec playback (not embedded PTY)
- Cache stores uniform `.ttyrec.gz`; decompress to temp for the viewer
- No auto-write of config on normal runs; use `init` / `config edit`
- SemVer in `Cargo.toml`; MIT license
- Prefer “viewer” for the ttyrec tool; “player” for the NetHack name
- NAO Cloudflare: archive browse via Chromium CDP + persistent profile (no separate unlock command)
- TUI: Enter plays default viewer; `v` opens named viewer picker
