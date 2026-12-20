//! Playlist integration for the core service.
//!
//! Three jobs live here:
//!
//! 1. Resolve the *effective* playlist behaviour: an explicitly stored
//!    `playlist.*` runtime setting wins over the bootstrap TOML value, so the
//!    WebUI and the API can retune the filter without a restart.
//! 2. Bridge playlist job events onto the core event bus (and therefore the SSE
//!    stream the UI watches).
//! 3. Seed the `playlist.*` settings from config at startup so the WebUI always
//!    shows a complete, editable set of values.
//!
//! No playlist logic lives here — it is all in `agpeer-playlist`; this module is
//! the wiring.

use crate::config::PlaylistConfig;
use crate::event::EventBus;
use agpeer_common::{Error, Result};
use agpeer_playlist::{EventSink, PlaylistOptions, ResolverConfig};
use agpeer_storage::SettingsStore;
use serde_json::{json, Value};

/// Parse the folder mode, defaulting to one folder per playlist job.
fn folder_mode_setting(value: &str) -> agpeer_playlist::FolderMode {
    match value.trim().to_ascii_lowercase().as_str() {
        "artist" => agpeer_playlist::FolderMode::Artist,
        _ => agpeer_playlist::FolderMode::Playlist,
    }
}

/// Runtime setting keys that control playlist downloads.
pub const PLAYLIST_SETTING_KEYS: &[&str] = &[
    "playlist.enabled",
    "playlist.format",
    "playlist.format_strict",
    "playlist.min_bitrate",
    "playlist.length_tolerance_secs",
    "playlist.concurrent_downloads",
    "playlist.search_timeout_secs",
    "playlist.min_score",
    "playlist.title_scrub_regex",
    "playlist.destination",
    "playlist.track_timeout_secs",
    "playlist.peer_timeout_secs",
    "playlist.peer_ignore_failures",
    "playlist.peer_ignore_secs",
    "playlist.auto_retry_rounds",
    "playlist.folder_mode",
    "playlist.max_peer_retries",
    "playlist.resolver_command",
    "playlist.resolver_timeout_secs",
];

/// Effective playlist configuration after runtime settings are applied.
#[derive(Debug, Clone, PartialEq)]
pub struct EffectivePlaylistSettings {
    pub enabled: bool,
    pub options: PlaylistOptions,
    pub resolver: ResolverConfig,
}

/// Read a boolean setting, ignoring values of the wrong type.
async fn bool_setting(store: &SettingsStore<'_>, key: &str) -> Option<bool> {
    match store.get(key).await.ok().flatten() {
        Some(Value::Bool(value)) => Some(value),
        _ => None,
    }
}

async fn u64_setting(store: &SettingsStore<'_>, key: &str) -> Option<u64> {
    match store.get(key).await.ok().flatten() {
        Some(Value::Number(number)) => number.as_u64(),
        _ => None,
    }
}

async fn f64_setting(store: &SettingsStore<'_>, key: &str) -> Option<f64> {
    match store.get(key).await.ok().flatten() {
        Some(Value::Number(number)) => number.as_f64(),
        _ => None,
    }
}

/// `Ok(None)` = the key is not stored (use config); `Ok(Some(None))` = stored
/// but explicitly cleared; `Ok(Some(Some(value)))` = stored value wins.
async fn nullable_string(store: &SettingsStore<'_>, key: &str) -> Result<Option<Option<String>>> {
    match store.get(key).await? {
        None => Ok(None),
        Some(Value::String(text)) => {
            let text = text.trim().to_string();
            Ok(Some(if text.is_empty() { None } else { Some(text) }))
        }
        Some(Value::Null) => Ok(Some(None)),
        Some(_) => Err(Error::InvalidSetting(format!("{key}: expected a string"))),
    }
}

async fn string_list_setting(store: &SettingsStore<'_>, key: &str) -> Option<Vec<String>> {
    match store.get(key).await.ok().flatten() {
        Some(Value::Array(items)) => Some(
            items
                .into_iter()
                .filter_map(|item| match item {
                    Value::String(text) => Some(text),
                    _ => None,
                })
                .collect(),
        ),
        _ => None,
    }
}

/// Resolve the effective settings for playlist jobs.
pub async fn effective_settings(
    store: &SettingsStore<'_>,
    config: &PlaylistConfig,
) -> EffectivePlaylistSettings {
    let mut options = PlaylistOptions {
        format: config
            .format
            .clone()
            .filter(|format| !format.trim().is_empty()),
        format_strict: config.format_strict,
        length_tolerance_secs: config.length_tolerance_secs,
        concurrent_downloads: config.concurrent_downloads,
        search_timeout_secs: config.search_timeout_secs,
        min_score: config.min_score,
        title_scrub_regex: config.title_scrub_regex.clone(),
        destination: config
            .destination
            .clone()
            .filter(|path| !path.trim().is_empty()),
        track_timeout_secs: config.track_timeout_secs,
        peer_timeout_secs: config.peer_timeout_secs,
        peer_ignore_failures: config.peer_ignore_failures,
        peer_ignore_secs: config.peer_ignore_secs,
        auto_retry_rounds: config.auto_retry_rounds,
        folder_mode: folder_mode_setting(config.folder_mode.as_str()),
        ..PlaylistOptions::default()
    };

    if let Some(value) = nullable_string(store, "playlist.format")
        .await
        .ok()
        .flatten()
    {
        options.format = value;
    }
    if let Some(value) = bool_setting(store, "playlist.format_strict").await {
        options.format_strict = value;
    }
    if let Some(value) = u64_setting(store, "playlist.min_bitrate").await {
        options.min_bitrate = Some(value as u32);
    }
    if let Some(value) = u64_setting(store, "playlist.length_tolerance_secs").await {
        options.length_tolerance_secs = value as u32;
    }
    if let Some(value) = u64_setting(store, "playlist.concurrent_downloads").await {
        options.concurrent_downloads = (value as usize).clamp(1, 16);
    }
    if let Some(value) = u64_setting(store, "playlist.search_timeout_secs").await {
        options.search_timeout_secs = value.clamp(1, 600);
    }
    if let Some(value) = f64_setting(store, "playlist.min_score").await {
        options.min_score = value.clamp(0.0, 1.0);
    }
    if let Some(value) = nullable_string(store, "playlist.title_scrub_regex")
        .await
        .ok()
        .flatten()
    {
        options.title_scrub_regex = value;
    }
    if let Some(value) = nullable_string(store, "playlist.destination")
        .await
        .ok()
        .flatten()
    {
        options.destination = value.filter(|path| agpeer_common::is_absolute_path(path));
    }
    if let Some(value) = u64_setting(store, "playlist.track_timeout_secs").await {
        options.track_timeout_secs = value.clamp(30, 86_400);
    }
    if let Some(value) = u64_setting(store, "playlist.peer_timeout_secs").await {
        // 0 keeps its meaning (no stall check), so this is not clamped up.
        options.peer_timeout_secs = value.min(3_600);
    }
    if let Some(value) = u64_setting(store, "playlist.peer_ignore_failures").await {
        // 0 disables peer timeouts, so it is not clamped up either.
        options.peer_ignore_failures = (value as u32).min(100);
    }
    if let Some(value) = u64_setting(store, "playlist.peer_ignore_secs").await {
        options.peer_ignore_secs = value.min(86_400);
    }
    if let Some(value) = u64_setting(store, "playlist.auto_retry_rounds").await {
        options.auto_retry_rounds = (value as u32).min(10);
    }
    // `effective_settings` is infallible, so a malformed value falls back to the
    // configured default rather than failing the whole settings read.
    if let Some(value) = nullable_string(store, "playlist.folder_mode")
        .await
        .ok()
        .flatten()
        .flatten()
    {
        options.folder_mode = folder_mode_setting(&value);
    }
    if let Some(value) = u64_setting(store, "playlist.max_peer_retries").await {
        options.max_peer_retries = (value as u32).min(10);
    }

    let mut resolver = ResolverConfig {
        command: config.resolver_command.clone(),
        timeout_secs: config.resolver_timeout_secs,
    };
    if let Some(command) = string_list_setting(store, "playlist.resolver_command").await {
        resolver.command = command;
    }
    if let Some(value) = u64_setting(store, "playlist.resolver_timeout_secs").await {
        resolver.timeout_secs = value.clamp(5, 1800);
    }

    EffectivePlaylistSettings {
        enabled: bool_setting(store, "playlist.enabled")
            .await
            .unwrap_or(config.enabled),
        options,
        resolver,
    }
}

/// Seed `playlist.*` settings from config when they are absent, so the WebUI
/// always shows the complete editable set instead of an empty panel.
pub async fn seed_settings(store: &SettingsStore<'_>, config: &PlaylistConfig) -> Result<()> {
    let seeds: Vec<(&str, Value)> = vec![
        ("playlist.enabled", json!(config.enabled)),
        ("playlist.format", json!(config.format)),
        ("playlist.format_strict", json!(config.format_strict)),
        (
            "playlist.length_tolerance_secs",
            json!(config.length_tolerance_secs),
        ),
        (
            "playlist.concurrent_downloads",
            json!(config.concurrent_downloads),
        ),
        (
            "playlist.search_timeout_secs",
            json!(config.search_timeout_secs),
        ),
        ("playlist.min_score", json!(config.min_score)),
        ("playlist.min_bitrate", Value::Null),
        (
            "playlist.max_peer_retries",
            json!(agpeer_playlist::PlaylistOptions::default().max_peer_retries),
        ),
        (
            "playlist.title_scrub_regex",
            json!(config.title_scrub_regex),
        ),
        ("playlist.destination", json!(config.destination)),
        (
            "playlist.track_timeout_secs",
            json!(config.track_timeout_secs),
        ),
        (
            "playlist.peer_timeout_secs",
            json!(config.peer_timeout_secs),
        ),
        (
            "playlist.peer_ignore_failures",
            json!(config.peer_ignore_failures),
        ),
        ("playlist.peer_ignore_secs", json!(config.peer_ignore_secs)),
        (
            "playlist.auto_retry_rounds",
            json!(config.auto_retry_rounds),
        ),
        ("playlist.folder_mode", json!(config.folder_mode)),
        ("playlist.resolver_command", json!(config.resolver_command)),
        (
            "playlist.resolver_timeout_secs",
            json!(config.resolver_timeout_secs),
        ),
    ];
    for (key, value) in seeds {
        if store.get(key).await?.is_none() {
            store.set(key, &value).await?;
        }
    }
    Ok(())
}

/// Publishes playlist job events onto the core event bus.
#[derive(Clone)]
pub struct PlaylistEvents {
    bus: EventBus,
}

impl PlaylistEvents {
    pub fn new(bus: EventBus) -> Self {
        Self { bus }
    }
}

impl EventSink for PlaylistEvents {
    fn publish(&self, kind: &str, payload: Value) {
        self.bus.publish(kind, payload);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agpeer_storage::Database;

    async fn mem_db() -> Database {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("connect in-memory db");
        let db = Database::from_pool(pool);
        db.migrate().await.expect("migrate");
        db
    }

    #[tokio::test]
    async fn config_defaults_apply_without_runtime_settings() {
        let db = mem_db().await;
        let store = SettingsStore::new(&db);
        let config = PlaylistConfig::default();
        let settings = effective_settings(&store, &config).await;

        assert!(settings.enabled);
        assert_eq!(settings.options.format.as_deref(), Some("flac"));
        assert!(settings.options.format_strict);
        assert_eq!(settings.options.length_tolerance_secs, 10);
        assert_eq!(settings.options.concurrent_downloads, 4);
        assert_eq!(settings.resolver.command, config.resolver_command);
    }

    #[tokio::test]
    async fn runtime_settings_win_over_config() {
        let db = mem_db().await;
        let store = SettingsStore::new(&db);
        store.set("playlist.format", &json!("mp3")).await.unwrap();
        store
            .set("playlist.format_strict", &json!(false))
            .await
            .unwrap();
        store.set("playlist.min_score", &json!(0.9)).await.unwrap();
        store
            .set("playlist.concurrent_downloads", &json!(2))
            .await
            .unwrap();
        store.set("playlist.enabled", &json!(false)).await.unwrap();
        store
            .set("playlist.resolver_command", &json!(["mytool", "{url}"]))
            .await
            .unwrap();

        let settings = effective_settings(&store, &PlaylistConfig::default()).await;
        assert!(!settings.enabled);
        assert_eq!(settings.options.format.as_deref(), Some("mp3"));
        assert!(!settings.options.format_strict);
        assert!((settings.options.min_score - 0.9).abs() < f64::EPSILON);
        assert_eq!(settings.options.concurrent_downloads, 2);
        assert_eq!(settings.resolver.command, vec!["mytool", "{url}"]);
    }

    #[tokio::test]
    async fn explicit_null_clears_a_config_value() {
        let db = mem_db().await;
        let store = SettingsStore::new(&db);
        store.set("playlist.format", &Value::Null).await.unwrap();
        store.set("playlist.destination", &json!("")).await.unwrap();

        let settings = effective_settings(&store, &PlaylistConfig::default()).await;
        assert_eq!(settings.options.format, None);
        assert_eq!(settings.options.destination, None);
        // Strictness stays on: clearing the format is not the same as asking for
        // any quality.
        assert!(settings.options.format_strict);
    }

    #[tokio::test]
    async fn out_of_range_values_are_clamped_not_rejected() {
        let db = mem_db().await;
        let store = SettingsStore::new(&db);
        store
            .set("playlist.concurrent_downloads", &json!(1000))
            .await
            .unwrap();
        store.set("playlist.min_score", &json!(5)).await.unwrap();
        store
            .set("playlist.search_timeout_secs", &json!(0))
            .await
            .unwrap();

        let settings = effective_settings(&store, &PlaylistConfig::default()).await;
        assert_eq!(settings.options.concurrent_downloads, 16);
        assert!((settings.options.min_score - 1.0).abs() < f64::EPSILON);
        assert_eq!(settings.options.search_timeout_secs, 1);
    }

    #[tokio::test]
    async fn a_relative_destination_setting_is_ignored() {
        let db = mem_db().await;
        let store = SettingsStore::new(&db);
        store
            .set("playlist.destination", &json!("relative/path"))
            .await
            .unwrap();
        let config = PlaylistConfig::default();
        let settings = effective_settings(&store, &config).await;
        assert_eq!(settings.options.destination, None);
    }

    #[tokio::test]
    async fn a_wrongly_typed_setting_is_reported() {
        let db = mem_db().await;
        let store = SettingsStore::new(&db);
        store.set("playlist.format", &json!(42)).await.unwrap();
        // effective_settings degrades gracefully (keeps the config value)…
        let settings = effective_settings(&store, &PlaylistConfig::default()).await;
        assert_eq!(settings.options.format.as_deref(), Some("flac"));
        // …while the raw accessor still reports the type error for callers that
        // care (the settings API validates on write).
        assert!(nullable_string(&store, "playlist.format").await.is_err());
    }

    #[tokio::test]
    async fn seeding_fills_only_missing_keys() {
        let db = mem_db().await;
        let store = SettingsStore::new(&db);
        store.set("playlist.format", &json!("alac")).await.unwrap();

        seed_settings(&store, &PlaylistConfig::default())
            .await
            .unwrap();
        assert_eq!(
            store
                .get_typed::<String>("playlist.format")
                .await
                .unwrap()
                .as_deref(),
            Some("alac")
        );
        for key in PLAYLIST_SETTING_KEYS {
            assert!(
                store.get(key).await.unwrap().is_some(),
                "missing seed {key}"
            );
        }

        // Idempotent: a second seed changes nothing.
        seed_settings(&store, &PlaylistConfig::default())
            .await
            .unwrap();
        assert_eq!(
            store
                .get_typed::<String>("playlist.format")
                .await
                .unwrap()
                .as_deref(),
            Some("alac")
        );
    }

    #[tokio::test]
    async fn events_reach_the_bus() {
        let bus = EventBus::new();
        let sink = PlaylistEvents::new(bus.clone());
        sink.publish("playlist.created", json!({ "id": "x" }));
        let recent = bus.recent();
        assert!(recent.iter().any(|event| event.kind == "playlist.created"));
    }
}
