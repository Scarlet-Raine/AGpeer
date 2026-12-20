export type Backend = "torrent" | "soulseek" | "hook";

export type ExtractStrategy = "table" | "detail" | "regex";

/**
 * A user-configured magnet-search site template (rendered by the built-in
 * parser; nothing site-specific is compiled into the binary).
 */
export interface SiteTemplate {
  domain: string;
  /** Search URL template with `{query}` substituted at search time. */
  search: string;
  /** `table` (direct magnet links), `detail` (follow detail pages), or `regex`. */
  extract: ExtractStrategy;
  /** For `detail`: how many detail pages to follow. */
  max_pages?: number | null;
  /** For `regex`: the literal regex to apply. */
  pattern?: string | null;
}

export type TransferState =
  | "queued" | "resolving" | "downloading" | "paused" | "verifying"
  | "completed" | "postprocessing" | "ready" | "failed" | "cancelled" | "orphaned";

export type PostprocessState = "none" | "pending" | "running" | "completed" | "failed";

export interface TransferFile {
  index: string;
  path: string;
  size: number;
  selected: boolean;
  bytes_completed: number;
}

export interface Transfer {
  id: string;
  backend: Backend;
  source: string;
  display_name: string;
  state: TransferState;
  progress: number; // 0..1
  bytes_total: number | null;
  bytes_completed: number;
  download_rate: number | null; // bytes/s
  upload_rate: number | null;
  eta: number | null; // seconds
  destination: string;
  created_at: string;
  started_at: string | null;
  completed_at: string | null;
  error: string | null;
  files: TransferFile[];
  postprocess_state: PostprocessState;
  metadata: Record<string, unknown>;
}

export interface BackendStatus {
  backend: string;
  transfer_available: boolean;
  search_available: boolean;
  state: string;
}

export interface StatusResponse {
  version: string;
  uptime_secs: number;
  server_time: string;
  db: string;
  backends: BackendStatus[];
}

export interface AddTransferRequest {
  backend: Backend;
  source: string;
  destination?: string | null;
  display_name?: string | null;
}

export interface AddTransferResponse {
  transfer_id: string;
}

export interface SearchResult {
  result_id: string;
  search_id: string;
  username: string;
  path: string;
  filename: string;
  size: number | null;
  extension: string | null;
  bitrate: number | null;
  duration: number | null;
  queue_length: number | null;
  free_upload_slots: boolean | null;
  upload_speed: number | null;
  attributes: Record<string, unknown>;
  backend_metadata: Record<string, unknown>;
}

export interface AppEvent {
  kind: string;
  payload: Record<string, unknown>;
  ts: string;
}

export interface LibraryEntry {
  path: string;
  absolute_path: string;
  size: number | null;
  is_dir: boolean;
}

/** Where a playlist's track list came from. */
export type PlaylistSourceKind = "text" | "file" | "url";

export type PlaylistState =
  | "ready" | "running" | "completed" | "partial" | "failed" | "stopped";

export type PlaylistTrackState =
  | "pending" | "searching" | "matched" | "downloading" | "completed" | "failed" | "skipped";

/** Filters and knobs for one playlist job (snake_case, as the API returns them). */
export interface PlaylistOptions {
  format: string | null;
  format_strict: boolean;
  min_bitrate: number | null;
  length_tolerance_secs: number;
  concurrent_downloads: number;
  search_timeout_secs: number;
  min_score: number;
  title_scrub_regex: string | null;
  destination: string | null;
  max_peer_retries: number;
  keep_candidates: number;
  track_timeout_secs: number;
}

/** A scored search result considered for a track (best first on the track). */
export interface TrackCandidate {
  result_id: string;
  username: string;
  filename: string;
  size: number | null;
  extension: string | null;
  bitrate: number | null;
  duration: number | null;
  free_upload_slots: boolean | null;
  queue_length: number | null;
  score: number;
}

/** One wanted track and everything known about its search/download. */
export interface PlaylistTrack {
  index: number;
  artist: string;
  title: string;
  album: string | null;
  duration_secs: number | null;
  source_url: string | null;
  state: PlaylistTrackState;
  query: string | null;
  attempts: number;
  candidates: TrackCandidate[];
  selected: TrackCandidate | null;
  /**
   * Set by a "highest available quality" retry: the configured format no longer
   * gates this track, so the best-quality match wins whatever its extension.
   */
  any_format: boolean;
  transfer_id: string | null;
  file: string | null;
  error: string | null;
  updated_at: string;
}

/** A peer agpeer is skipping for a while because it kept failing. */
export interface IgnoredPeer {
  username: string;
  /** Failed attempts recorded inside the current timeout window. */
  failures: number;
  /** Seconds until this peer is tried again. */
  remaining_secs: number;
}

export interface Playlist {
  id: string;
  name: string;
  source: string;
  source_kind: PlaylistSourceKind;
  state: PlaylistState;
  options: PlaylistOptions;
  tracks: PlaylistTrack[];
  error: string | null;
  created_at: string;
  updated_at: string;
}

/** Result of a dry-run resolution: nothing was persisted. */
export interface PlaylistPreview {
  source_kind: PlaylistSourceKind;
  track_count: number;
  tracks: PlaylistTrack[];
  /** Caveat about the listing, e.g. a Spotify playlist longer than the embed lists. */
  note?: string;
}
