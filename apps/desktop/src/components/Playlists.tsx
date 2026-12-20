import { Fragment, useCallback, useEffect, useRef, useState } from "react";
import {
  listPlaylists,
  previewPlaylist,
  createPlaylist,
  startPlaylist,
  stopPlaylist,
  retryPlaylist,
  deletePlaylist,
  listPeerTimeouts,
  clearPeerTimeouts,
  getSettings,
  formatBytes,
  stateLabel,
  ApiError,
} from "../api/client";
import type { PlaylistOptionsUpdate, RetryMode } from "../api/client";
import { subscribeEvents } from "../api/events";
import type {
  IgnoredPeer,
  Playlist,
  PlaylistPreview,
  PlaylistTrack,
  TrackCandidate,
} from "../api/types";

// A playlist can hold hundreds of tracks; a bounded page keeps the renderer
// responsive (same reasoning as Search.tsx's result cap).
const MAX_TRACKS = 200;
// Preview is a dry run — show enough to confirm the resolution worked.
const MAX_PREVIEW_TRACKS = 20;
// Candidates listed for a failed track, so "why did it not match" is answerable.
const MAX_CANDIDATES = 3;
// Progress poll for running jobs; the SSE stream drives refreshes in between.
const POLL_MS = 3000;

// Playlist/track states do not all have a dedicated `--state-*` variable, so
// they are mapped onto the palette that exists.
const PLAYLIST_STATE_COLOR: Record<string, string> = {
  ready: "var(--state-queued)",
  running: "var(--state-downloading)",
  completed: "var(--state-completed)",
  partial: "var(--warning)",
  failed: "var(--state-failed)",
  stopped: "var(--state-cancelled)",
};

const TRACK_STATE_COLOR: Record<string, string> = {
  pending: "var(--text-muted)",
  searching: "var(--state-downloading)",
  matched: "var(--state-postprocessing)",
  downloading: "var(--state-downloading)",
  completed: "var(--state-completed)",
  failed: "var(--state-failed)",
  skipped: "var(--state-cancelled)",
};

function colorFor(colors: Record<string, string>, state: string): string {
  return colors[state] ?? "var(--text-muted)";
}

/** `Artist - Title`, mirroring the server's track label. */
function trackLabel(t: PlaylistTrack): string {
  const artist = t.artist.trim();
  const title = t.title.trim();
  if (!artist) return title || `track ${t.index}`;
  return `${artist} - ${title}`;
}

/** Peer-side paths arrive with either separator; only the leaf is interesting. */
function basename(path: string): string {
  const parts = path.split(/[\\/]/);
  return parts[parts.length - 1] || path;
}

/** One `Artist,Title`-shaped line for the create card's textarea preview. */
function sourcePreview(src: string): string {
  const line = src.split("\n").find((l) => l.trim() !== "") ?? src;
  return line.length > 100 ? `${line.slice(0, 100)}…` : line;
}

function candidateLine(c: TrackCandidate): string {
  const bits = [c.username, basename(c.filename)];
  if (c.extension) bits.push(c.extension.toUpperCase());
  if (c.size) bits.push(formatBytes(c.size));
  if (c.bitrate) bits.push(`${c.bitrate} kbps`);
  bits.push(`score ${c.score.toFixed(2)}`);
  return bits.join(" · ");
}

function counts(p: Playlist) {
  let completed = 0;
  let failed = 0;
  for (const t of p.tracks) {
    if (t.state === "completed") completed += 1;
    else if (t.state === "failed") failed += 1;
  }
  return { completed, failed, total: p.tracks.length };
}

function shortDuration(seconds: number): string {
  if (seconds < 60) return `${seconds}s`;
  return `${Math.floor(seconds / 60)}m ${seconds % 60}s`;
}

function shortTime(iso: string): string {
  const d = new Date(iso);
  return Number.isNaN(d.getTime()) ? iso : d.toLocaleString();
}

/** Settings value rendered as a form field (blank when unset). */
function numField(value: unknown): string {
  if (typeof value === "number") return String(value);
  if (typeof value === "string") return value;
  return "";
}

/** Per-track detail: state, chosen peer, and what else was on offer. */
function TrackTable({
  playlist,
  busy,
  onRetryTrack,
}: {
  playlist: Playlist;
  busy: boolean;
  onRetryTrack: (index: number, mode?: RetryMode) => void;
}) {
  const tracks = playlist.tracks.slice(0, MAX_TRACKS);
  const hidden = playlist.tracks.length - tracks.length;
  return (
    <div style={{ marginTop: 10, overflow: "auto" }}>
      <table style={{ width: "100%", borderCollapse: "collapse" }}>
        <thead>
          <tr className="muted" style={{ textAlign: "left", boxShadow: "inset 0 -1px 0 var(--border)" }}>
            <th>#</th>
            <th>Track</th>
            <th>State</th>
            <th>File</th>
            <th>Peer</th>
            <th>Score</th>
            <th />
          </tr>
        </thead>
        <tbody>
          {tracks.map((t) => (
            <Fragment key={t.index}>
              <tr style={{ borderTop: "1px solid var(--border)" }}>
                <td className="muted">{t.index}</td>
                <td>
                  <strong>{trackLabel(t)}</strong>
                  {t.any_format && (
                    <span
                      className="badge"
                      title="The configured format filter was dropped for this track by a best-quality retry."
                    >
                      any format
                    </span>
                  )}
                  {t.album && <div className="muted">{t.album}</div>}
                </td>
                <td style={{ whiteSpace: "nowrap" }}>
                  <span className="badge" style={{ color: colorFor(TRACK_STATE_COLOR, t.state) }}>
                    {stateLabel(t.state)}
                  </span>
                </td>
                <td
                  className="muted"
                  title={t.file ?? undefined}
                  style={{ maxWidth: 240, overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }}
                >
                  {t.file ? basename(t.file) : "—"}
                </td>
                <td className="muted">{t.selected ? t.selected.username : "—"}</td>
                <td className="muted">{t.selected ? t.selected.score.toFixed(2) : "—"}</td>
                <td style={{ whiteSpace: "nowrap" }}>
                  {t.state === "failed" && (
                    <>
                      <button className="btn" disabled={busy} onClick={() => onRetryTrack(t.index)}>
                        Retry
                      </button>{" "}
                      <button
                        className="btn"
                        disabled={busy}
                        title="Retry this track without the format filter: take the highest-quality file on the network, whatever its extension."
                        onClick={() => onRetryTrack(t.index, "highest")}
                      >
                        Best quality
                      </button>
                    </>
                  )}
                </td>
              </tr>
              {t.state === "failed" && (
                <tr>
                  <td />
                  <td colSpan={6}>
                    {t.error && (
                      <div className="muted" style={{ color: "var(--danger)" }}>
                        {t.error}
                      </div>
                    )}
                    {t.candidates.length > 0 ? (
                      <div className="muted" style={{ marginTop: 4 }}>
                        Closest candidates (none cleared the score threshold):
                        <ul style={{ margin: "4px 0 0", paddingLeft: 18 }}>
                          {t.candidates.slice(0, MAX_CANDIDATES).map((c) => (
                            <li key={c.result_id}>{candidateLine(c)}</li>
                          ))}
                        </ul>
                      </div>
                    ) : (
                      <div className="muted" style={{ marginTop: 4 }}>
                        No candidates were kept for this track
                        {t.query ? ` (last query: "${t.query}")` : ""}.
                      </div>
                    )}
                  </td>
                </tr>
              )}
            </Fragment>
          ))}
        </tbody>
      </table>
      {hidden > 0 && (
        <div className="muted" style={{ marginTop: 6 }}>
          {hidden} more track(s) not shown.
        </div>
      )}
    </div>
  );
}

export default function Playlists() {
  const [source, setSource] = useState("");
  const [kind, setKind] = useState("auto");
  const [format, setFormat] = useState("flac");
  const [strict, setStrict] = useState(false);
  const [tolerance, setTolerance] = useState("");
  const [concurrency, setConcurrency] = useState("");
  const [searchTimeout, setSearchTimeout] = useState("");
  const [minScore, setMinScore] = useState("");
  const [preview, setPreview] = useState<PlaylistPreview | null>(null);
  const [busy, setBusy] = useState<"preview" | "download" | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [jobs, setJobs] = useState<Playlist[]>([]);
  const [open, setOpen] = useState<string | null>(null);
  const [acting, setActing] = useState<string | null>(null);
  // Peers the service is skipping after repeated failures (job-independent).
  const [peers, setPeers] = useState<IgnoredPeer[]>([]);
  // Set when the backend rejects us outright (401/403/404): stop polling.
  const [halted, setHalted] = useState(false);
  const inFlightRef = useRef(false);

  // Seed the filter controls from the runtime `playlist.*` settings so the card
  // shows what the server would use, and an untouched field keeps it.
  useEffect(() => {
    getSettings()
      .then((all) => {
        const fmt = all["playlist.format"];
        if (fmt !== undefined) setFormat(typeof fmt === "string" ? fmt : "");
        const strictDefault = all["playlist.format_strict"];
        if (typeof strictDefault === "boolean") setStrict(strictDefault);
        setTolerance(numField(all["playlist.length_tolerance_secs"]));
        setConcurrency(numField(all["playlist.concurrent_downloads"]));
        setSearchTimeout(numField(all["playlist.search_timeout_secs"]));
        setMinScore(numField(all["playlist.min_score"]));
      })
      .catch((e) => console.warn("[agpeer] playlist settings unavailable", e));
  }, []);

  const refresh = useCallback(async () => {
    // Guard against an event burst (or the poll) stacking overlapping requests.
    if (inFlightRef.current) return;
    inFlightRef.current = true;
    try {
      const [list, timeouts] = await Promise.all([
        listPlaylists(),
        listPeerTimeouts().catch(() => [] as IgnoredPeer[]),
      ]);
      setJobs(list);
      setPeers(timeouts);
      setHalted(false);
    } catch (e) {
      // A timeout/transient error must not kill the poll loop: keep it running
      // so a later attempt can succeed. Only terminal responses stop it.
      setError(e instanceof Error ? e.message : String(e));
      if (e instanceof ApiError && (e.status === 401 || e.status === 403 || e.status === 404)) {
        setHalted(true);
      }
    } finally {
      inFlightRef.current = false;
    }
  }, []);

  const upsert = useCallback((p: Playlist) => {
    setJobs((list) => {
      const i = list.findIndex((j) => j.id === p.id);
      if (i < 0) return [p, ...list];
      const next = list.slice();
      next[i] = p;
      return next;
    });
  }, []);

  useEffect(() => {
    void refresh();
    const off = subscribeEvents((ev) => {
      if (ev.kind.startsWith("playlist.")) void refresh();
    });
    return off;
  }, [refresh]);

  // Progress must move even when SSE is unavailable, so a running job polls;
  // everything else only refreshes on events or on user action.
  const anyRunning = jobs.some((p) => p.state === "running");
  useEffect(() => {
    if (!anyRunning || halted) return;
    const t = window.setInterval(() => void refresh(), POLL_MS);
    return () => window.clearInterval(t);
  }, [anyRunning, halted, refresh]);

  /** Only send overrides the user actually set; the rest keeps server defaults. */
  function buildOptions(): PlaylistOptionsUpdate {
    const opts: PlaylistOptionsUpdate = { format: format.trim(), format_strict: strict };
    const tol = parseInt(tolerance, 10);
    if (Number.isFinite(tol) && tol >= 0) opts.length_tolerance_secs = tol;
    const conc = parseInt(concurrency, 10);
    if (Number.isFinite(conc) && conc >= 1) opts.concurrent_downloads = conc;
    const timeout = parseInt(searchTimeout, 10);
    if (Number.isFinite(timeout) && timeout >= 1) opts.search_timeout_secs = timeout;
    const score = parseFloat(minScore);
    if (Number.isFinite(score) && score >= 0) opts.min_score = score;
    return opts;
  }

  async function submit(mode: "preview" | "download") {
    const src = source.trim();
    if (!src || busy) return;
    setError(null);
    setNotice(null);
    if (mode === "preview") setPreview(null);
    setBusy(mode);
    try {
      const kindArg = kind === "auto" ? null : kind;
      const options = buildOptions();
      if (mode === "preview") {
        const result = await previewPlaylist(src, kindArg, options);
        setPreview(result);
        setNotice(
          `Resolved ${result.track_count} track(s) from a ${result.source_kind} source — preview only, nothing saved.`,
        );
      } else {
        const created = await createPlaylist({ source: src, kind: kindArg, start: true, options });
        upsert(created);
        setOpen(created.id);
        setNotice(`Job "${created.name}" created with ${created.tracks.length} track(s); downloading.`);
        void refresh();
      }
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(null);
    }
  }

  async function act(
    id: string,
    action: "start" | "stop" | "retry" | "delete" | "clear-peers",
    trackIndex?: number,
    mode?: RetryMode,
  ) {
    setActing(`${action}:${id}`);
    setError(null);
    setNotice(null);
    try {
      if (action === "clear-peers") {
        const { message } = await clearPeerTimeouts();
        setNotice(message);
      } else if (action === "delete") {
        const { message } = await deletePlaylist(id);
        setJobs((list) => list.filter((j) => j.id !== id));
        setOpen((o) => (o === id ? null : o));
        setNotice(message);
      } else {
        const updated =
          action === "start"
            ? await startPlaylist(id)
            : action === "stop"
              ? await stopPlaylist(id)
              : await retryPlaylist(id, trackIndex, mode);
        upsert(updated);
        setOpen(id);
      }
      void refresh();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setActing(null);
    }
  }

  function onDelete(p: Playlist) {
    if (!confirm(`Delete the job "${p.name}"? Downloaded files are kept on disk.`)) return;
    void act(p.id, "delete");
  }

  const isActing = (action: string, id: string) => acting === `${action}:${id}`;

  return (
    <div>
      <h2>Playlists</h2>
      {error && <div className="muted" style={{ color: "var(--danger)" }}>{error}</div>}
      {peers.length > 0 && (
        <div className="card muted" style={{ display: "flex", gap: 10, alignItems: "center", flexWrap: "wrap" }}>
          <span>
            {peers.length} peer(s) in timeout after repeated failures — skipped while other peers are
            available, and retried automatically once the timeout is up:
          </span>
          <span title={peers.map((peer) => `${peer.username} (${peer.failures} failed)`).join(", ")}>
            {peers
              .slice(0, 4)
              .map((peer) => `${peer.username} (${shortDuration(peer.remaining_secs)})`)
              .join(", ")}
            {peers.length > 4 ? ` +${peers.length - 4} more` : ""}
          </span>
          <button
            className="btn"
            disabled={acting !== null}
            onClick={() => void act("peers", "clear-peers")}
          >
            {isActing("clear-peers", "peers") && <span className="spinner" aria-hidden="true" />}
            Clear peer timeouts
          </button>
        </div>
      )}
      {notice && <div className="muted" style={{ color: "var(--success)" }}>{notice}</div>}

      <div className="card">
        <h3>New playlist</h3>
        <form
          onSubmit={(e) => {
            e.preventDefault();
            void submit("download");
          }}
        >
          <textarea
            placeholder={"https://www.youtube.com/playlist?list=…\n\n…or paste a list:\nMinami,Crying For Rain\nLeslie Parrish - Killing My Love\n/tmp/tracks.csv  (a path also works)"}
            value={source}
            onChange={(e) => setSource(e.target.value)}
            spellCheck={false}
            style={{
              width: "100%",
              minHeight: 110,
              fontFamily: "ui-monospace, SFMono-Regular, Menlo, monospace",
              fontSize: 12,
            }}
          />
          <p className="muted">
            A link is resolved through the configured resolver command (
            <code>playlist.resolver_command</code>, yt-dlp by default); a pasted{" "}
            <code>Artist,Title</code> list or a path to a local list file is read directly. Spotify
            playlists cannot be resolved by the API — paste the track list instead.
          </p>
          <div className="form-row" style={{ flexWrap: "wrap", alignItems: "flex-start" }}>
            <label className="muted" style={{ display: "flex", flexDirection: "column", gap: 4 }}>
              Source kind
              <select value={kind} onChange={(e) => setKind(e.target.value)} style={{ width: 110 }}>
                <option value="auto">auto</option>
                <option value="text">text</option>
                <option value="file">file</option>
                <option value="url">url</option>
              </select>
            </label>
            <label className="muted" style={{ display: "flex", flexDirection: "column", gap: 4 }}>
              Format
              <input
                value={format}
                onChange={(e) => setFormat(e.target.value)}
                placeholder="flac (blank = any)"
                title="Required extension; leave blank to accept any format."
                style={{ width: 160 }}
              />
            </label>
            <label
              className="muted"
              style={{ display: "flex", alignItems: "center", gap: 6, whiteSpace: "nowrap", marginTop: 22 }}
              title="Reject a candidate whose extension differs from the format outright."
            >
              <input type="checkbox" checked={strict} onChange={(e) => setStrict(e.target.checked)} />
              Strict format
            </label>
            <label className="muted" style={{ display: "flex", flexDirection: "column", gap: 4 }}>
              Length tolerance (s)
              <input
                type="number"
                min="0"
                max="600"
                value={tolerance}
                onChange={(e) => setTolerance(e.target.value)}
                style={{ width: 140 }}
              />
            </label>
            <label className="muted" style={{ display: "flex", flexDirection: "column", gap: 4 }}>
              Concurrent downloads
              <input
                type="number"
                min="1"
                max="16"
                value={concurrency}
                onChange={(e) => setConcurrency(e.target.value)}
                style={{ width: 160 }}
              />
            </label>
            <label className="muted" style={{ display: "flex", flexDirection: "column", gap: 4 }}>
              Search timeout (s)
              <input
                type="number"
                min="1"
                max="600"
                value={searchTimeout}
                onChange={(e) => setSearchTimeout(e.target.value)}
                style={{ width: 140 }}
              />
            </label>
            <label className="muted" style={{ display: "flex", flexDirection: "column", gap: 4 }}>
              Min score (0–1)
              <input
                type="number"
                min="0"
                max="1"
                step="0.05"
                value={minScore}
                onChange={(e) => setMinScore(e.target.value)}
                style={{ width: 130 }}
              />
            </label>
          </div>
          <div className="form-row">
            <button type="submit" className="btn" disabled={busy !== null || !source.trim()}>
              {busy === "download" && <span className="spinner" aria-hidden="true" />}
              {busy === "download" ? "Creating…" : "Download"}
            </button>
            <button
              type="button"
              className="btn"
              onClick={() => void submit("preview")}
              disabled={busy !== null || !source.trim()}
            >
              {busy === "preview" && <span className="spinner" aria-hidden="true" />}
              {busy === "preview" ? "Resolving…" : "Preview"}
            </button>
          </div>
        </form>
        {preview && (
          <div>
            <div className="muted">
              {preview.source_kind} source · {preview.track_count} track(s) resolved
              {preview.track_count > MAX_PREVIEW_TRACKS ? ` (first ${MAX_PREVIEW_TRACKS} shown)` : ""}
            </div>
            {preview.note && <p className="muted small">{preview.note}</p>}
            {preview.tracks.length === 0 ? (
              <p className="muted">The source produced no tracks.</p>
            ) : (
              <ul className="muted" style={{ margin: "8px 0 0", paddingLeft: 18 }}>
                {preview.tracks.slice(0, MAX_PREVIEW_TRACKS).map((t) => (
                  <li key={t.index}>{trackLabel(t)}</li>
                ))}
              </ul>
            )}
          </div>
        )}
      </div>

      {jobs.length === 0 && (
        <div className="card muted">No playlist jobs yet.</div>
      )}
      {jobs.map((p) => {
        const c = counts(p);
        const isOpen = open === p.id;
        return (
          <div className="card" key={p.id}>
            <div style={{ display: "flex", alignItems: "center", gap: 8, flexWrap: "wrap" }}>
              <strong>{p.name}</strong>
              <span className="badge">{p.source_kind}</span>
              <span className="badge" style={{ color: colorFor(PLAYLIST_STATE_COLOR, p.state) }}>
                {stateLabel(p.state)}
              </span>
              <span className="muted">
                {c.completed} completed · {c.failed} failed · {c.total} total · created{" "}
                {shortTime(p.created_at)}
              </span>
            </div>
            <div
              className="muted"
              title={p.source}
              style={{ marginTop: 6, overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }}
            >
              {p.source_kind}: {sourcePreview(p.source)}
            </div>
            {p.error && <div className="muted" style={{ color: "var(--danger)" }}>{p.error}</div>}
            <div className="form-row" style={{ flexWrap: "wrap" }}>
              {(p.state === "ready" || p.state === "stopped" || p.state === "failed" || p.state === "partial") && (
                <button className="btn" disabled={acting !== null} onClick={() => void act(p.id, "start")}>
                  {isActing("start", p.id) && <span className="spinner" aria-hidden="true" />}
                  Start
                </button>
              )}
              {p.state === "running" && (
                <button className="btn" disabled={acting !== null} onClick={() => void act(p.id, "stop")}>
                  {isActing("stop", p.id) && <span className="spinner" aria-hidden="true" />}
                  Stop
                </button>
              )}
              {c.failed > 0 && (
                <>
                  <button className="btn" disabled={acting !== null} onClick={() => void act(p.id, "retry")}>
                    {isActing("retry", p.id) && <span className="spinner" aria-hidden="true" />}
                    Retry failed
                  </button>
                  <button
                    className="btn"
                    disabled={acting !== null}
                    title={
                      "Retry the failed tracks without the format filter: for each one, take the " +
                      "highest-quality file on the network (lossless first, then the highest " +
                      "bitrate), whatever its extension."
                    }
                    onClick={() => void act(p.id, "retry", undefined, "highest")}
                  >
                    {isActing("retry", p.id) && <span className="spinner" aria-hidden="true" />}
                    Retry at best quality
                  </button>
                </>
              )}
              <button className="btn" onClick={() => setOpen(isOpen ? null : p.id)}>
                {isOpen ? "Hide tracks" : `Tracks (${c.total})`}
              </button>
              <button className="btn danger" disabled={acting !== null} onClick={() => onDelete(p)}>
                {isActing("delete", p.id) && <span className="spinner" aria-hidden="true" />}
                Delete job (keeps files)
              </button>
            </div>
            {isOpen && (
              <TrackTable
                playlist={p}
                busy={acting !== null}
                onRetryTrack={(index, mode) => void act(p.id, "retry", index, mode)}
              />
            )}
          </div>
        );
      })}
    </div>
  );
}
