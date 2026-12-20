# Architecture

This document describes the runtime architecture of agpeer. It is the design
reference for contributors; `AGENTS.md` remains the authoritative spec.

## Components

The workspace is split into library crates plus a desktop shell. All
protocol-specific behavior stays behind adapters.

| Component | Responsibility |
|---|---|
| `crates/common` | Shared typed models (`Transfer`, `TransferState`, `SearchResult`, …), opaque IDs (`TransferId`, `SearchId`, `ResultId`), the typed `Error` enum, and the backend abstraction traits. Single source of truth for the normalized model. |
| `crates/storage` | SQLite persistence via `sqlx`: migrations plus stores for transfers, transfer files, searches, search results, post-processing jobs and steps, settings, events/audit, and backend state. |
| `crates/core` | Application state, TOML bootstrap config loading, the secret-store abstraction, and the event bus (tokio broadcast → SSE fan-out with per-stream throttling). |
| `crates/api` | Axum HTTP server: versioned `/api/v1` routes, bearer-token middleware, SSE endpoint, OpenAPI generation (`utoipa`). |
| `crates/torrent` | `TransferBackend` implementation over embedded `librqbit`. Normalizes rqbit state into `TransferState`; backend metadata lives in a namespaced `metadata` field. |
| `crates/hook` | Magnet-search backend (`SearchBackend` only). Default path is the **built-in** domain-neutral search (generic search engines scoped to user-configured domains + user-configured site templates); an optional external command overrides it. |
| `crates/soulseek` | Thin adapter mapping the `rustsoseek` native Soulseek client (`SearchBackend` + `TransferBackend`) into the shared model. Wire-format types stay in `rustsoseek`. |
| `crates/jobs` | Post-processing job and step model (`Job`, `Step`, `StepKind`, states). |
| `crates/playlist` | Playlist downloads: source resolution (pasted list/file/url → tracks), Soulseek candidate matching and scoring, and the job orchestrator that drives search → pick → download → retry. Knows nothing about HTTP, SQLite or the UI: it takes a `PlaylistRepo` + `EventSink` and the shared backend traits. |
| `crates/postprocess` | Post-processing engine: classifier, `Extractor` adapter, media organization, installer policy (Phase 3). |
| `apps/desktop` | React + TypeScript UI. Runs in a Tauri shell (spawns the core, injects the bearer token) or — with the `webui` build feature — embedded into the core binary and served from `GET /` by the core. It renders over the core API only. |

## Process model

- A single core binary, `agpeer`, provides `serve` and `migrate` subcommands.
  The root package builds this binary.
- `agpeer migrate` applies SQLite migrations; `agpeer serve` starts the Axum
  API, initializes backends, and reconciles state.
- With the `webui` feature (`cargo build --release --features webui`), the
  Desktop UI's `dist/` is embedded into the binary and served by the core from
  `GET /` — **one process, one port**. This is the deployment surface for
  headless machines and containers: NSSM on Windows (`run/service-install.ps1`),
  systemd (`run/systemd/agpeer.service`) and Docker (`Dockerfile` +
  `docker-compose.example`). The feature is off by default so plain
  builds/tests never require the frontend.
- The Tauri desktop shell spawns the core as a child process and health-polls
  it until ready. The core also runs standalone, so the REST API is usable
  without any UI.
- The Soulseek wire protocol is handled directly by the `rustsoseek` library
  (login, search, download, distributed search) over TCP to the Soulseek
  server; no sidecar process is involved.

## Configuration split

- **TOML** is static bootstrap configuration: ports, paths, credential
  references. Loaded by `crates/core`.
- **Environment variables** overlay the bootstrap config per-run (headless /
  service / container friendly): `AGPEER_CONFIG`, `AGPEER_HOST`,
  `AGPEER_PORT`, `AGPEER_DATA_DIR`, `AGPEER_SOULSEEK_*`.
- **SQLite `settings` table** holds runtime-settable settings exposed via
  `/api/v1/settings` (`hook_search.enabled`, `hook_search.domains`,
  `hook_search.sites`, `playlist.*`, queue rate limits). The TOML file is not
  rewritten at runtime.

## Backend abstraction

Every transfer and search backend normalizes into traits in `crates/common`.
The rest of the application never touches provider-specific types.

```rust
#[async_trait]
pub trait TransferBackend: Send + Sync {
    fn backend(&self) -> Backend;
    async fn add(&self, request: AddTransferRequest) -> Result<Transfer>;
    async fn get(&self, id: &TransferId) -> Result<Transfer>;
    async fn list(&self) -> Result<Vec<Transfer>>;
    async fn pause(&self, id: &TransferId) -> Result<()>;
    async fn resume(&self, id: &TransferId) -> Result<()>;
    async fn cancel(&self, id: &TransferId, delete_data: bool) -> Result<()>;
    async fn forget(&self, id: &TransferId) -> Result<()> { ... }
}

#[async_trait]
pub trait SearchBackend: Send + Sync {
    fn backend(&self) -> Backend;
    async fn search(&self, request: SearchRequest) -> Result<SearchId>;
    async fn results(&self, id: &SearchId) -> Result<Vec<SearchResult>>;
    async fn stop(&self, id: &SearchId) -> Result<()>;
}
```

For v1:

- Torrent implements `TransferBackend`.
- Soulseek implements both `SearchBackend` and `TransferBackend`.
- Hook (`crates/hook`) implements `SearchBackend` only and is **always
  registered**:
  - **Default (built-in):** a domain-neutral search that queries generic
    search engines (`html.duckduckgo.com` → `lite.duckduckgo.com` → Bing) with
    a `site:<domain> <query> magnet:?xt=urn:btih:` query per
    `hook_search.domains` entry, plus user-configured `hook_search.sites`
    templates. Zero external files; **no site is compiled in** — the CI
    domain-neutrality guard enforces this (`src/` and `crates/` contain no
    torrent-site/tracker strings).
  - **Override:** a user-configured `[hook_search].command` runs instead. The
    command returns magnet links, which are pulled through the torrent backend
    like any other caller-supplied source. It never owns transfers.
  - The runtime `hook_search.domains` and `hook_search.sites` settings
    (editable in Settings) drive the built-in path at search time.
- HTTP/direct downloads may implement `TransferBackend` later.

IDs are opaque, application-owned UUIDs; backend IDs are never exposed as the
canonical identity of a transfer or search result.

## Event bus and SSE

`crates/core` hosts an in-memory event bus (tokio broadcast). `crates/api`
fans events out to connected SSE clients on `GET /api/v1/events` with
per-stream throttling so progress events cannot flood UI or agents.

Event kinds (see `AGENTS.md`):

```text
backend.ready            backend.degraded
search.started           search.result        search.completed   search.failed
transfer.added           transfer.started     transfer.progress  transfer.paused
transfer.completed       transfer.failed      transfer.removed
postprocess.started      postprocess.step_started   postprocess.step_completed
postprocess.completed    postprocess.failed
playlist.created         playlist.started     playlist.stopped   playlist.removed
playlist.track.searching playlist.track.matched playlist.track.completed
playlist.track.failed    playlist.completed   playlist.failed
```

Progress events are throttled.

## Persistence and reconciliation

SQLite is the source of truth for application-owned state. Tables:
`transfers`, `transfer_files`, `searches`, `search_results`, `postprocess_jobs`,
`postprocess_steps`, `playlists`, `playlist_tracks`, `settings`, `events`,
`backend_state`.

Reconciliation rules:

- **Backend is authoritative.** Never assume a backend still contains a
  transfer simply because the database says it does.
- **Orphaned terminal state.** A transfer present in the database but missing
  from its backend at startup is marked `orphaned` (a terminal state). Files
  are **never auto-deleted**.
- **Import backend-only transfers.** Transfers present in the backend but not
  in the database are imported on reconciliation.
- **Reconcile on startup and after backend recovery.** The Soulseek backend
  restart path marks the backend degraded, preserves job records, captures
  logs, restarts with bounded exponential backoff, then reconciles active
  transfers and emits recovery events.

Search results are bounded and expiring (default TTL 24 h); transfer records
persist.

## One-binary WebUI

With the `webui` feature, `crates/api` embeds `apps/desktop/dist` (via
`rust-embed`) and serves it from the core:

- `GET /` and unknown non-`api/` paths serve the SPA (index.html or the exact
  embedded asset); `api/`-prefixed misses answer JSON 404.
- `GET /__agpeer_token` bootstraps the browser UI with the bearer token. It is
  **loopback-only** (non-loopback peers get `403`); the router is served with
  `into_make_service_with_connect_info` so the peer address is available.
- For containers/LAN where the browser cannot reach loopback, setting
  `AGPEER_UI_TOKEN_INJECT=1` makes the core inject
  `window.__AGPEER_TOKEN__` into the served page instead. This is a
  **widening-exposure setting**: any client that can fetch the page gets the
  API token, so it must only be used on private ports/networks.
- The frontend API client uses same-origin relative `/api/v1` calls when
  served by the core, so `AGPEER_HOST`/`AGPEER_PORT` overrides work without
  reconfiguring the UI.
