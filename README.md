# ttyreview

Search and review NetHack **ttyrec** recordings from public servers ([NAO](https://www.alt.org/nethack/) / [Hardfought](https://www.hardfought.org/)), pick one in a TUI, cache it, and play with `ipbt` or `ttyplay`.

## Install

From source:

```bash
cargo install --path .
```

Release binaries (after tagging): see [GitHub Releases](https://github.com/TheLocehiliosan/ttyreview/releases).

## Usage

```bash
ttyreview <player> [player…]       # search + TUI (one or more accounts)
ttyreview                          # config default_players, or open TUI player editor
```

**Terminology:** each positional `PLAYER` is a NetHack account name (CLI and/or `default_players` in config). The ttyrec tool (`ipbt` / `ttyplay`) is the **viewer** (`viewers` / `default_viewer`). When the merged list includes more than one account, the TUI shows a player column.

### Config

No config file is required. Defaults enable NAO recent and Hardfought (www browse for default game ids `nethack`/`nh343`/`tnnt`/`nethackathon` × `us`; see [hardfought ttyrecs](https://www.hardfought.org/nethack/ttyrecs/) and `ttyreview hdf games`); NAO archive browse is off until you opt in. Named viewers default to detected `ipbt` / `ttyplay`.

Useful knobs:

- `default_players` — omit CLI `PLAYER`s when set (legacy `default_player` still loads)
- `viewers` / `default_viewer` — named ttyrec tools; Enter uses the default
- `hdf_games` — Hardfought game ids (see `ttyreview hdf games`)
- `nao_archive_enabled = true` — Chromium-backed NAO archive browse

```bash
ttyreview init              # write commented config.toml (XDG / Application Support)
ttyreview config path
ttyreview config show
ttyreview config edit       # init if missing, then $EDITOR
ttyreview hdf games         # list Hardfought game ids for hdf_games
ttyreview cache path
ttyreview cache clear              # ttyrecs + NAO archive lists
ttyreview cache clear --lists-only # NAO archive lists only
```

See [config.example.toml](config.example.toml).

### NAO archive / Cloudflare

alt.org’s `browsettyrec.php` is often behind Cloudflare. When `nao_archive_enabled` is on, ttyreview opens a Chromium window (persistent profile under your config dir as `nao-chromium-profile/`), waits for you to finish any check, then scrapes the page. Clearance usually sticks for later searches. Requires a Chromium-family browser (not Safari); override with `TTYREVIEW_BROWSER` if needed. NAO recent userdata and Hardfought do not use Chromium.

Hardfought listings query only `www.hardfought.org` browse pages (the same player-search forms linked from [/nethack/ttyrecs/](https://www.hardfought.org/nethack/ttyrecs/)). Regional hosts like `us.hardfought.org` are not contacted.

Successful non-empty **NAO archive lists** are cached under `cache_dir/archive-lists/` for 24 hours so repeat searches skip Chromium. Hardfought browse results are not list-cached. Use `ttyreview cache clear --lists-only` to force a fresh browse.

### TUI keys

| Key | Action |
| --- | --- |
| `↑/↓` or `k/j` | Move one row |
| `PgUp` / `PgDn` | Page up / down |
| `Ctrl-U` / `Ctrl-D` | Half-page up / down |
| `gg` / `G` | Top / bottom of list |
| `Enter` | Download (if needed) + play with default viewer |
| `r` | Refresh — clear list and re-fetch (uses list cache as usual) |
| `p` | Edit player list (add / remove accounts, then search) |
| `l` | Load more |
| `v` | Pick a named viewer, then play |
| `q` | Quit |

The header shows live terminal size as `COLSxROWS` (resize-aware). Footer shows the current viewer name (not full argv).

### Releases

Semantic versions live in `Cargo.toml`. Push a tag such as `v0.1.0` to trigger **cargo-dist** GitHub Actions, which builds Linux / macOS / Windows archives and attaches them to the GitHub Release.

## License

MIT © Tim Byrne
