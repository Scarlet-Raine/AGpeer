# Playlist downloads

A playlist download turns **a list of wanted tracks** into matched Soulseek
transfers: give it a playlist link, a pasted track list, or a list file, pick a
filter (for example FLAC only), and it searches the network per track, picks the
best-scoring peer file, downloads it, and organizes it into the music library.

The track list is the unit of work; every track has its own state, so one
unavailable track never fails the other thirty.

## Sources

| Kind | Input | Resolved by |
|---|---|---|
| `text` | Pasted CSV, `Artist - Title` lines, or one title per line | Built in (no dependencies) |
| `file` | A path to a file in the same formats | Built in |
| `url` | `http(s)://…` | The configured **resolver command** (default `yt-dlp`) |
| `spotify` | A public `open.spotify.com` playlist/album/track link, or a `spotify:…` URI | Built in — the public embed payload, metadata only |

`kind` may be forced in the request; otherwise it is detected (a Spotify link →
spotify, `http(s)://` → url, existing file path → file, anything else → text).

### Accepted list formats

```text
artist,title                 # CSV with or without a header row
Artist,Title,Album           # optional third column
Leslie Parrish - Killing My Love
Crying For Rain              # title only: needs a near-exact filename match
"Gijs Slaghuis,Matthijs Konings",Côte d'Azur   # quoted commas are handled
# comments and blank lines are ignored
```

Duplicates are preserved in source order. Column headers are recognized
case-insensitively (`artist`/`artists`/`artist name`, `title`/`track`/`song`/
`name`, `album`); a headerless two-column file is treated as data, never as a
header.

### Link resolution

The URL is handed to an external command — never to a bundled scraper:

```toml
[playlist]
resolver_command = ["yt-dlp", "-J", "--flat-playlist", "--force-ipv4", "--no-warnings", "--skip-download", "{url}"]
resolver_timeout_secs = 120
```

- Arg 0 is the program. The literal `{url}` is substituted; when absent the URL
  is appended as the final argument. **No shell is used**, so nothing in the URL
  is interpreted.
- The command runs in *metadata-only* mode: it prints a track list, agpeer
  downloads no media from it. `--force-ipv4` is part of the default because on
  networks with a broken IPv6 path the first request otherwise hangs; drop it if
  your link resolution works without it.
- Stdout may be a JSON document (`yt-dlp -J`), newline-delimited JSON
  (`yt-dlp -j`), or a plain text list. Artist/title/album/duration/page URL are
  read when present.
- Output is capped (64 MB) and bounded by the timeout; a non-zero exit surfaces
  the last 300 characters of stderr as a typed `ResolverFailed` error.
- Only the scheme/host/path of the source reaches the logs — query strings and
  fragments (which can carry tokens) are stripped.
- Clearing `playlist.resolver_command` disables link sources; pasted lists and
  files keep working.

### Spotify listings

Spotify links do not go through `resolver_command` at all: agpeer lists them
itself, without credentials.

- The link (or `spotify:playlist:…` URI) is turned into the public **embed**
  payload that `open.spotify.com` serves to any browser for an open
  playlist/album/track. Only `artist`, `title` and duration are read — no audio,
  no preview files, no DRM, no session or cookies.
- The Spotify **Web API is deliberately not used**: `GET /v1/playlists/{id}`
  needs a client-credentials token, and Spotify now refuses those tokens unless
  the app owner has Premium (`403 Active premium subscription required for the
  owner of the app`). The token endpoint still answers, so that failure only
  surfaces on the first data call — which is why it looks like broken
  credentials when it is a subscription policy.
- The embed payload lists at most **100 tracks**, so a longer playlist resolves
  to its first 100 only. The preview response carries a `note` saying so and the
  core logs a warning rather than silently shortening the job. To cover the
  rest, create a second job from the pasted remainder as a `text` source, or
  point `resolver_command` at a tool that paginates.
- A private playlist returns a typed `ResolverFailed` (422) explaining that the
  embed payload carried no listing.

YouTube, YouTube Music, SoundCloud, Bandcamp and the rest of yt-dlp's sites
still work through the default command.

## Filtering and matching

A candidate must clear every hard gate before it is scored:

| Gate | Rule |
|---|---|
| Format | `format` (default `flac`). With `format_strict` a file whose extension differs is **not a match at all** |
| Bitrate | `min_bitrate` applies to lossy candidates only; lossless files are never rejected for a missing bitrate |
| Length | `|wanted − offered|` must be within `length_tolerance_secs` (default 10 s) when both durations are known |

Scoring then ranks what survived:

```text
score = 0.62 * title_similarity + 0.28 * artist_similarity + 0.10 * peer_quality
```

- **Title similarity** — the wanted title's tokens inside the peer's path plus
  filename. The whole title found in the peer's **file name** is the strongest
  signal (1.0); found only in the **folder** it is still a match but ranks below
  a file-name hit, because a folder named after the album/track
  (`1980 Lepa Brena - Cacak, Cacak/02 ... Otisla Si Sa Salasa.mp3`) otherwise
  makes every sibling song of that album tie with the real file. Text is folded: lowercase,
  Latin diacritics → ASCII (`Côte d'Azur` matches `Cote d'Azur`), `&` → `and`,
  punctuation dropped, video noise (`Official Video`, `[HD]`, `【…】`, stop
  words) scrubbed first. A user-supplied `title_scrub_regex` runs before the
  built-in scrub.
- **Artist similarity** — how much of the wanted artist appears. A candidate
  that carries *none* of the artist is only a same-titled song (a cover,
  another artist's compilation) and is demoted by half, which puts it below the
  default `min_score` of 0.6. It stays in the candidate list so "why did it not
  match" is answerable.
- **Peer quality** — free upload slots, queue depth, reported speed.

A candidate is downloaded only when it clears `min_score`. The best few
candidates (`keep_candidates`, default 5) are stored on the track with their
scores.

## Retrying at the highest available quality

A job that asks for FLAC fails every track whose file simply is not shared in
FLAC, even when a perfectly good 320 kbps MP3 of the same track is on the
network. `POST /playlists/{id}/retry` therefore has two modes:

| `mode` | Effect |
|---|---|
| `strict` (default, and what an empty body means) | The configured `format` / `min_bitrate` filter stays in force |
| `highest` | For the tracks being retried, the format requirement is dropped and the **best-quality match on offer** wins: a lossless container first, then the highest bitrate |

In `highest` mode:

- The extension gate and the `min_bitrate` floor no longer apply, and the
  backend search is issued without an extension filter, so OGG/WAV/MP3/anything
  is considered.
- Title and artist matching still apply, and so does `min_score`: the downgrade
  changes *which container* is accepted, never *which song*. A high-bitrate
  file whose title match is weak is still rejected, and the
  duration tolerance still holds.
- Candidates are ranked by quality (lossless, then bitrate) with the match
  score only breaking ties, so the order the download tries is
  best-quality-first too.
- The exception is per track and persisted: a job can hold strict tracks and
  relaxed ones side by side, a restart keeps them, and a plain (`strict`) retry
  of the same track re-arms the configured format. The UI marks such tracks with
  an `any format` badge.
- A relaxed track that still finds nothing says so honestly:
  `no match found in any format (312 results, 0 passed the filters)`.

The WebUI exposes both on a job with failed tracks — **Retry failed** and
**Retry at best quality** — plus the same two buttons per failed track, and the
MCP tool takes `{"id": …, "mode": "highest"}`.

## Job lifecycle

```text
playlist:  ready → running → completed | partial | failed | stopped
track:     pending → searching → matched → downloading → completed | failed
```

- Up to `concurrent_downloads` (default 4) tracks run at once per job, and the
  same number is a **global** cap across playlists — a Soulseek client that
  floods the network gets banned, so this stays low.
- Per track: the search collects peer answers for `search_timeout_secs`
  (default 30, with an early exit once a >0.92 candidate is in a decent sample),
  then scores. No acceptable candidate → a second, broader query variant is
  tried (`title` alone, or the first four title words), then the track fails
  with a reason such as
  `no flac match found (312 results, 4 passed the filters)`.
- On download: the best candidate is used first; if that peer refuses or dies,
  the next-best candidate is tried (`max_peer_retries`, default 4), so one bad
  peer does not lose the track. A peer that stays queued past
  `track_timeout_secs` (default 900) moves the track on.
- Every state change is persisted and published on the SSE stream, so the UI
  and an agent watch the same picture.

### Stalled and dead peers

A peer that accepts the request and then never starts is the normal case on
Soulseek, not an exception: the peer parks you in its upload queue and the
position may never improve. Every transfer is therefore watched for **byte
progress**, not just for a terminal state:

- No byte progress for `peer_timeout_secs` (default 60) and the transfer is
  **cancelled**, its partial data dropped, and the next-best candidate is tried.
  The failure reason says which of the two it was (`peer never started (queued,
  no data after 60s)` or `peer stalled after N bytes (no progress for 60s)`).
  While the swap happens the track keeps its `downloading` state but carries
  `<peer>: <reason>; trying the next peer` in `error`, and each swap emits
  `playlist.track.retrying`, so the screen shows movement rather than a stall.
- A peer that fails, refuses, is cancelled or disappears from the backend moves
  on immediately, without waiting out the window.
- `max_peer_retries` (default 4) bounds how many peers one track may try, and
  `track_timeout_secs` (default 900) bounds the whole track across all peers, so
  a run of dead peers cannot keep a track alive indefinitely.
- When every peer is exhausted the track fails with the peers it tried and why,
  for example `tried 2 peers: peer-one: peer never started (queued, no data
  after 60s); peer-two: peer never started (queued, no data after 60s)`.
  That message is the difference between "nobody shares this in FLAC" and
  "everyone who has it put us in a queue".
- Among candidates whose scores are within 0.05 of each other, a peer with a
  free upload slot and a shorter queue is tried first, so a likely-immediate
  download is not blocked behind a saturated peer.

Set `peer_timeout_secs = 0` to disable the stall check and wait purely on
`track_timeout_secs`.

### Peers that keep failing: timeouts and the automatic retry

One saturated or offline peer can otherwise dominate a whole playlist: it scores
highest for many tracks, every attempt spends its window, and the tracks that
share it fail together. Two things stop that:

- **One attempt per peer per track.** `max_peer_retries` counts *peers*, not
  files: a user who shares five matching files gets tried once, and the other
  candidates are still asked inside the same budget.
- **Peer timeouts.** Every failed attempt is a strike. After
  `peer_ignore_failures` strikes (default 2) inside the window, the peer is put
  on a timeout for `peer_ignore_secs` (default 300) and, from then on, it goes
  **last** — skipped entirely while any candidate that has not been failing is
  available. A peer that delivers something is cleared immediately. When *every*
  candidate is on a timeout the track still gets its best shot, so a track never
  fails merely because the whole network is in a timeout.
- **Offline and firewalled peers.** A peer the server will not give us an
  address for (or whose connection is refused) is reported as
  `peer unreachable (… : the user is offline or firewalled)` — `PeerUnavailable`
  in the API, never `BackendUnavailable`, which would blame agpeer. That failure
  is *decisive*: one of them is enough to put the peer on a timeout, whatever
  `peer_ignore_failures` says, because an offline user is not going to answer on
  the next track either.
- **Widened search.** When every candidate a query found turns out to be
  unreachable, the track asks a second, wider query (`artist title` → `title`
  alone) before giving up: a different question surfaces different sharers.
  Nothing like this happens for a peer that merely refused a file, where the
  same peers would answer the same way.
- **Automatic retry.** A job that ends with failures *caused by peers* (the ones
  that reached a peer before failing) waits out the earliest peer timeout and
  retries those tracks by itself, for `auto_retry_rounds` rounds (default 1, `0`
  disables). An unreachable peer therefore always leaves something to wait for,
  so such a job comes back on its own instead of ending with nothing pending. The wait is bounded by `peer_ignore_secs` and is interruptible:
  stopping the job ends it. A track that never found an acceptable candidate is
  **not** retried — repeating that search cannot change the answer; that is what
  the quality retry is for.

The timeouts are service-wide and in memory: a saturated peer is bad for every
track and every job, and "unreachable ten minutes ago" says nothing about a run
next week, so a restart clears the table. They are visible while they last —
`GET /api/v1/playlists/peers` (the WebUI shows a banner, `list_peer_timeouts` via
MCP gives an agent the same view) — and `DELETE /api/v1/playlists/peers` (or the
banner's button, `clear_peer_timeouts`) forgets them when the user knows a peer
is back.

`peer_ignore_failures = 0` turns the whole mechanism off (no timeouts, and
therefore no automatic retry, which waits them out).

### Restart behaviour

A job that was `running` when the process stopped is marked `stopped` with
`interrupted by an agent restart; start the playlist to resume`; its
`searching`/`matched`/`downloading` tracks return to `pending`. `POST
/playlists/{id}/start` resumes it: a track whose peer file already exists in the
destination with the expected size is marked completed instead of being
downloaded twice.

## Library placement

Every track's transfer carries a post-process hint
(`metadata.postprocess.music_path`), and with `[postprocess].auto_organize`
enabled the completed file lands under `<library_root>/Music/<hint>`. Folder
components are sanitized: no separators, no traversal, no control characters.

`folder_mode` decides what that folder is:

| Mode | Result | Use when |
|---|---|---|
| `playlist` (default) | `<Music>/<playlist name>/<file>` — the whole job in one folder | Playlists and pasted lists of unrelated songs |
| `artist` | `<Music>/<Artist>/<Album>/<file>` | Album-style filing |

`playlist` is the default because a playlist is a set of unrelated songs: filing
per artist shreds one download into a folder per song. The folder is the job's
name, which for a Spotify link is the playlist's own title (and for a `yt-dlp`
link the document's `title`), so a link does not need manual naming. A job name
that sanitizes to nothing falls back to the artist, so a file is never left
unfiled. For a pasted list shorter than two tracks the name is the track; longer
lists become `<first track> +N more`.

Downloads stage in `playlist.destination` when set, otherwise the Soulseek
download root, and are moved into the library tree when post-processing runs —
so a playlist pulled before this behaviour existed can simply be moved by hand
(`<Music>/<playlist name>/`).

## API

| Method | Path | Description |
|---|---|---|
| `POST` | `/api/v1/playlists/preview` | Resolve a source, return the tracks, persist nothing |
| `POST` | `/api/v1/playlists` | Create a job (`start: true` begins immediately) |
| `GET` | `/api/v1/playlists` | List jobs with their tracks |
| `GET` | `/api/v1/playlists/{id}` | One job, including candidates and scores |
| `POST` | `/api/v1/playlists/{id}/start` | Start or resume |
| `POST` | `/api/v1/playlists/{id}/stop` | Stop scheduling; in-flight downloads continue |
| `POST` | `/api/v1/playlists/{id}/retry` | Requeue failed tracks (all, or `{ "track_index": n }`) and start; `{ "mode": "highest" }` drops the format filter for them |
| `GET` | `/api/v1/playlists/peers` | Peers currently on a timeout, soonest to expire first |
| `DELETE` | `/api/v1/playlists/peers` | Forget every peer timeout |
| `DELETE` | `/api/v1/playlists/{id}` | Remove the job record (files are never deleted) |

Create a job from a pasted list, FLAC only:

```bash
curl -sS -X POST http://127.0.0.1:41000/api/v1/playlists \
  -H "Authorization: Bearer $AGPEER_TOKEN" -H 'Content-Type: application/json' \
  -d '{"source":"Minami,Crying For Rain\nSara,Burning Up For You\n","name":"eurobeat","start":true,
       "options":{"format":"flac","format_strict":true,"length_tolerance_secs":10}}'
```

Preview a link before committing to it:

```bash
curl -sS -X POST http://127.0.0.1:41000/api/v1/playlists/preview \
  -H "Authorization: Bearer $AGPEER_TOKEN" -H 'Content-Type: application/json' \
  -d '{"source":"https://www.youtube.com/playlist?list=..."}'
```

`options` accepts `format`, `format_strict`, `min_bitrate`,
`length_tolerance_secs`, `concurrent_downloads`, `search_timeout_secs`,
`min_score`, `title_scrub_regex`, `destination`, `max_peer_retries`,
`keep_candidates`, `track_timeout_secs`, `peer_timeout_secs`,
`peer_ignore_failures`, `peer_ignore_secs`, `auto_retry_rounds`, `folder_mode`.
Anything omitted
keeps the effective runtime setting; out-of-range numbers are clamped rather than
rejected (`peer_timeout_secs` accepts `0`, meaning "no stall check"). An empty
string clears `format`, `title_scrub_regex` or `destination`.

A completed track records the file it received in its *staging* location
(`playlist.destination`, or the Soulseek download root). With
`[postprocess].auto_organize` enabled the organizer then moves it under
`<library_root>/Music/…`; the track's `file` field keeps the staging path, so
query `GET /api/v1/library` (or `list_library`) for the final location.

### Events

```text
playlist.created   playlist.started   playlist.stopped   playlist.removed
playlist.track.searching   playlist.track.matched
playlist.track.completed   playlist.track.failed   playlist.track.retrying
playlist.peer.timed_out   playlist.peer.cleared
playlist.auto_retry   playlist.completed   playlist.failed
```

## Settings

All of these live in the `settings` table, are seeded from `[playlist]` on
startup, and are editable at runtime (WebUI Settings, `PUT /api/v1/settings`):

```text
playlist.enabled                   playlist.format
playlist.format_strict             playlist.min_bitrate
playlist.length_tolerance_secs     playlist.concurrent_downloads
playlist.search_timeout_secs       playlist.min_score
playlist.title_scrub_regex         playlist.destination
playlist.track_timeout_secs        playlist.peer_timeout_secs
playlist.peer_ignore_failures      playlist.peer_ignore_secs
playlist.auto_retry_rounds         playlist.folder_mode
playlist.max_peer_retries
playlist.resolver_command          playlist.resolver_timeout_secs
```

`playlist.destination` must be an absolute path. Sliders are clamped to sane
ranges (concurrency 1–16, `min_score` 0–1, search timeout 1–600 s, track timeout
30–86 400 s, peer timeout 0–3600 s, peer ignore 0–86 400 s, auto-retry rounds
0–10). `peer_ignore_failures = 0` disables peer timeouts.

## Safety

- The resolver command is a user-configured program, run without a shell, with a
  timeout and an output cap. It is never used to fetch media.
- Nothing is deleted: stopping a job leaves in-flight downloads alone, and
  deleting a job removes only the record. Use the transfer API if you really
  want files removed.
- Downloads stay inside the configured roots; folder names derived from source
  metadata are sanitized against traversal.
- A job requires a registered Soulseek backend and `playlist.enabled`; both are
  reported through `/api/v1/backends` and `/api/v1/settings`.
