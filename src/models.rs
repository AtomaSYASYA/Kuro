use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

const MAX_COMPLETED_IDS: usize = 500;
const MAX_TASTE_ENTRIES: usize = 400;
const MAX_TRANSITION_KEYS: usize = 200;
const MAX_TRANSITION_EDGES: usize = 10;

fn default_volume() -> u8 {
    80
}

fn default_true() -> bool {
    true
}

fn default_visualizer_style() -> String {
    "bars".to_string()
}

fn default_theme_preset() -> String {
    "mono".to_string()
}

fn default_custom_accent() -> [u8; 3] {
    [245, 245, 245]
}

fn default_discovery() -> f32 {
    0.5
}

fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum VideoMode {
    #[default]
    Off,
    Embedded,
    PopOut,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum RepeatMode {
    #[default]
    Off,
    All,
    One,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum MediaSource {
    #[default]
    YouTube,
    SoundCloud,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum SearchSource {
    #[default]
    All,
    YouTube,
    SoundCloud,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Track {
    pub id: String,
    pub title: String,
    pub channel: String,
    pub duration_secs: u64,
    pub url: String,
    #[serde(default)]
    pub thumbnail_url: Option<String>,
    #[serde(default)]
    pub source: MediaSource,
}

impl Track {
    pub fn effective_source(&self) -> MediaSource {
        let lower = self.url.to_ascii_lowercase();
        if self.source == MediaSource::SoundCloud
            || lower.contains("soundcloud.com")
            || lower.contains("sndcdn.com")
        {
            MediaSource::SoundCloud
        } else {
            MediaSource::YouTube
        }
    }

    pub fn supports_video(&self) -> bool {
        self.effective_source() == MediaSource::YouTube
    }

    pub fn formatted_duration(&self) -> String {
        if self.duration_secs == 0 {
            "--:--".to_string()
        } else {
            format_time(self.duration_secs as f64)
        }
    }

    /// Returns a JPEG/PNG/WebP thumbnail URL.
    /// For YouTube tracks, always prefers clean `mqdefault.jpg` (skipping expiring `?sqp=...` URLs).
    /// Returns empty string for local files and SoundCloud tracks without artwork.
    pub fn thumb_url(&self) -> String {
        if self.channel == "Local file" {
            return String::new();
        }
        if self.effective_source() == MediaSource::YouTube && !self.id.is_empty() {
            if let Some(ref u) = self.thumbnail_url {
                let trimmed = u.trim();
                let lower = trimmed.to_ascii_lowercase();
                if !trimmed.is_empty()
                    && !lower.contains("sqp=")
                    && !lower.contains(".webp")
                    && !lower.contains("/vi_webp/")
                {
                    return trimmed.to_string();
                }
            }
            return format!("https://i.ytimg.com/vi/{}/mqdefault.jpg", self.id);
        }
        if let Some(ref u) = self.thumbnail_url {
            let trimmed = u.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
        String::new()
    }
}

/// Lightweight metadata entry returned when searching YouTube / SoundCloud playlists.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaylistSearchResult {
    pub id: String,
    pub title: String,
    pub author: String,
    pub url: String,
    pub source: MediaSource,
    pub track_count: Option<u32>,
    pub thumbnail_url: Option<String>,
}

/// Artist / channel profile entry used for Discover `PROFILES` search and `Library` subscriptions.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProfileSearchResult {
    pub id: String,
    pub name: String,
    pub url: String,
    #[serde(default)]
    pub source: MediaSource,
    #[serde(default)]
    pub avatar_url: Option<String>,
    #[serde(default)]
    pub subtitle: Option<String>,
}

/// A themed mix folder displayed in the "For You" showcase home.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForYouMix {
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub tag: String,
    pub accent_rgb: [u8; 3],
    pub tracks: Vec<Track>,
}

/// Personal "For You" recommendations feed with themed mix folders and quick picks.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ForYouFeed {
    pub seed_titles: Vec<String>,
    pub tracks: Vec<Track>,
    pub mixes: Vec<ForYouMix>,
    pub quick_picks: Vec<Track>,
}

/// Thread-safe snapshot of `Library`'s taste profile and current session mood
/// for background ranking/filtering.
#[derive(Debug, Clone)]
pub struct TasteSnapshot {
    pub artist_scores: HashMap<String, f32>,
    pub keyword_scores: HashMap<String, f32>,
    pub genre_scores: HashMap<String, f32>,
    pub transition_boost: HashMap<String, f32>,
    pub disliked_ids: HashSet<String>,
    pub completed_ids: HashSet<String>,
    pub favorite_ids: HashSet<String>,
    pub session_artists: Vec<String>,
    pub session_keywords: Vec<String>,
    pub discovery_level: f32,
    pub allows_long_recs: bool,
}

impl Default for TasteSnapshot {
    fn default() -> Self {
        Self {
            artist_scores: HashMap::new(),
            keyword_scores: HashMap::new(),
            genre_scores: HashMap::new(),
            transition_boost: HashMap::new(),
            disliked_ids: HashSet::new(),
            completed_ids: HashSet::new(),
            favorite_ids: HashSet::new(),
            session_artists: Vec::new(),
            session_keywords: Vec::new(),
            discovery_level: default_discovery(),
            allows_long_recs: false,
        }
    }
}

impl TasteSnapshot {
    pub fn from_library(lib: &Library) -> Self {
        let allows_long_recs = lib
            .favorites
            .iter()
            .any(|t| t.duration_secs > 3600 || title_has_long_loop_marker(&t.title));
        let mut artist_scores = lib.taste_artist_scores.clone();
        for prof in &lib.subscribed_profiles {
            if let Some(key) = normalize_artist_key(&prof.name) {
                let slot = artist_scores.entry(key).or_insert(0.0);
                if *slot < 2.5 {
                    *slot = (*slot + 2.5).min(40.0);
                }
            }
        }
        Self {
            artist_scores,
            keyword_scores: lib.taste_keyword_scores.clone(),
            genre_scores: lib.taste_genre_scores.clone(),
            transition_boost: HashMap::new(),
            disliked_ids: lib.disliked_ids.clone(),
            completed_ids: lib.completed_ids.clone(),
            favorite_ids: lib.favorites.iter().map(|t| t.id.clone()).collect(),
            session_artists: Vec::new(),
            session_keywords: Vec::new(),
            discovery_level: lib.discovery_level.clamp(0.0, 1.0),
            allows_long_recs,
        }
    }

    /// Attaches co-occurrence transition boosts for artists that frequently follow `current`.
    pub fn with_transition_from(mut self, lib: &Library, current: &Track) -> Self {
        if let Some(key) = normalize_artist_key(&current.channel) {
            if let Some(edges) = lib.transition_graph.get(&key) {
                for (next_artist, &count) in edges {
                    let boost = (count as f32).sqrt().min(5.0);
                    self.transition_boost.insert(next_artist.clone(), boost);
                }
            }
        }
        self
    }

    /// Populates session mood (artists + keywords) from the last 3-5 played tracks.
    pub fn with_session_tracks(mut self, recent_tracks: &[Track]) -> Self {
        let mut artists = Vec::new();
        let mut seen_a = HashSet::new();
        let mut keywords = Vec::new();
        let mut seen_k = HashSet::new();

        for track in recent_tracks.iter().rev().take(5) {
            if let Some(a) = normalize_artist_key(&track.channel) {
                if seen_a.insert(a.clone()) {
                    artists.push(a);
                }
            }
            for kw in extract_taste_keywords(&track.title) {
                if seen_k.insert(kw.clone()) {
                    keywords.push(kw);
                    if keywords.len() >= 18 {
                        break;
                    }
                }
            }
        }
        self.session_artists = artists;
        self.session_keywords = keywords;
        self
    }

    pub fn is_disliked(&self, track_id: &str) -> bool {
        self.disliked_ids.contains(track_id)
    }

    pub fn score_candidate(&self, track: &Track, recent_artists: &[String]) -> f32 {
        score_candidate_inner(
            &self.artist_scores,
            &self.keyword_scores,
            &self.genre_scores,
            &self.transition_boost,
            &self.disliked_ids,
            &self.completed_ids,
            &self.favorite_ids,
            &self.session_artists,
            &self.session_keywords,
            self.discovery_level,
            track,
            recent_artists,
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Playlist {
    pub name: String,
    pub tracks: Vec<Track>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Library {
    #[serde(default)]
    pub favorites: Vec<Track>,
    #[serde(default)]
    pub playlists: Vec<Playlist>,
    #[serde(default)]
    pub cookies_browser: Option<String>,
    #[serde(default = "default_volume")]
    pub volume: u8,
    #[serde(default)]
    pub shuffle: bool,
    #[serde(default)]
    pub repeat: RepeatMode,
    #[serde(default)]
    pub search_source: SearchSource,
    #[serde(default)]
    pub downloads: Vec<Track>,
    #[serde(default = "default_true")]
    pub auto_proxy: bool,
    #[serde(default)]
    pub proxy_enabled: bool,
    #[serde(default)]
    pub proxy_url: String,
    #[serde(default = "default_true")]
    pub autoplay: bool,
    #[serde(default = "default_theme_preset")]
    pub theme_preset: String,
    #[serde(default = "default_custom_accent")]
    pub custom_accent: [u8; 3],
    #[serde(default = "default_true")]
    pub animations_enabled: bool,
    #[serde(default = "default_true")]
    pub smooth_transitions: bool,
    #[serde(default)]
    pub eco_mode: bool,
    #[serde(default = "default_true")]
    pub visualizer_enabled: bool,
    #[serde(default = "default_visualizer_style")]
    pub visualizer_style: String,
    #[serde(default = "default_true")]
    pub loudness_normalize: bool,
    #[serde(default)]
    pub taste_artist_scores: HashMap<String, f32>,
    #[serde(default)]
    pub taste_keyword_scores: HashMap<String, f32>,
    #[serde(default)]
    pub disliked_ids: HashSet<String>,
    #[serde(default)]
    pub disliked_tracks: Vec<Track>,
    #[serde(default)]
    pub subscribed_profiles: Vec<ProfileSearchResult>,
    #[serde(default)]
    pub completed_ids: HashSet<String>,
    #[serde(default)]
    pub taste_last_decay_ts: u64,
    #[serde(default = "default_discovery")]
    pub discovery_level: f32,
    #[serde(default)]
    pub taste_genre_scores: HashMap<String, f32>,
    #[serde(default)]
    pub transition_graph: HashMap<String, HashMap<String, u16>>,
}

impl Default for Library {
    fn default() -> Self {
        Self {
            favorites: Vec::new(),
            playlists: Vec::new(),
            cookies_browser: None,
            volume: default_volume(),
            shuffle: false,
            repeat: RepeatMode::Off,
            search_source: SearchSource::All,
            downloads: Vec::new(),
            auto_proxy: true,
            proxy_enabled: false,
            proxy_url: String::new(),
            autoplay: true,
            theme_preset: default_theme_preset(),
            custom_accent: default_custom_accent(),
            animations_enabled: true,
            smooth_transitions: true,
            eco_mode: false,
            visualizer_enabled: true,
            visualizer_style: default_visualizer_style(),
            loudness_normalize: true,
            taste_artist_scores: HashMap::new(),
            taste_keyword_scores: HashMap::new(),
            disliked_ids: HashSet::new(),
            disliked_tracks: Vec::new(),
            subscribed_profiles: Vec::new(),
            completed_ids: HashSet::new(),
            taste_last_decay_ts: now_unix_secs(),
            discovery_level: default_discovery(),
            taste_genre_scores: HashMap::new(),
            transition_graph: HashMap::new(),
        }
    }
}

/// Normalizes user proxy input for yt-dlp, mpv/libcurl, and curl.exe.
/// Upgrades `socks5://` to `socks5h://` so DNS resolves through the proxy,
/// and prefixes bare `host:port` values with `http://`.
pub fn normalize_proxy(enabled: bool, raw: &str) -> Option<String> {
    if !enabled {
        return None;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("socks5://") {
        let orig_rest = &trimmed[trimmed.len() - rest.len()..];
        return Some(format!("socks5h://{orig_rest}"));
    }
    if trimmed.contains("://") {
        Some(trimmed.to_string())
    } else {
        Some(format!("http://{trimmed}"))
    }
}

impl Library {
    pub fn is_favorite(&self, track_id: &str) -> bool {
        self.favorites.iter().any(|t| t.id == track_id)
    }

    /// Toggles a track in favorites. Returns `true` if added, `false` if removed.
    /// Inserts new favorites at index 0 so newest tracks always appear on top.
    pub fn toggle_favorite(&mut self, track: Track) -> bool {
        if let Some(pos) = self.favorites.iter().position(|t| t.id == track.id) {
            self.favorites.remove(pos);
            false
        } else {
            self.favorites.insert(0, track);
            true
        }
    }

    /// Adds a new playlist if the name is non-empty and unique (case-insensitive).
    pub fn add_playlist(&mut self, name: String) -> bool {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return false;
        }
        if self
            .playlists
            .iter()
            .any(|p| p.name.eq_ignore_ascii_case(trimmed))
        {
            return false;
        }
        self.playlists.push(Playlist {
            name: trimmed.to_string(),
            tracks: Vec::new(),
        });
        true
    }

    pub fn remove_playlist(&mut self, index: usize) -> Option<Playlist> {
        if index < self.playlists.len() {
            Some(self.playlists.remove(index))
        } else {
            None
        }
    }

    /// Adds a track to a playlist if not already present by id (newest at top).
    pub fn add_track_to_playlist(&mut self, playlist_index: usize, track: Track) -> bool {
        let Some(pl) = self.playlists.get_mut(playlist_index) else {
            return false;
        };
        if pl.tracks.iter().any(|t| t.id == track.id) {
            return false;
        }
        pl.tracks.insert(0, track);
        true
    }

    pub fn remove_track_from_playlist(
        &mut self,
        playlist_index: usize,
        track_index: usize,
    ) -> Option<Track> {
        let pl = self.playlists.get_mut(playlist_index)?;
        if track_index < pl.tracks.len() {
            Some(pl.tracks.remove(track_index))
        } else {
            None
        }
    }

    /// Records a downloaded track, inserting new downloads at index 0 (newest at top).
    pub fn add_download(&mut self, track: Track) {
        if let Some(existing) = self.downloads.iter_mut().find(|t| t.id == track.id) {
            *existing = track;
        } else {
            self.downloads.insert(0, track);
        }
    }

    /// Removes a downloaded track record by id. Returns `true` if a record was removed.
    pub fn remove_download(&mut self, track_id: &str) -> bool {
        let before = self.downloads.len();
        self.downloads.retain(|t| t.id != track_id);
        self.downloads.len() != before
    }

    pub fn is_downloaded_record(&self, track_id: &str) -> bool {
        self.downloads.iter().any(|t| t.id == track_id)
    }

    // ---- TasteProfile & Dislikes ----

    pub fn is_disliked(&self, track_id: &str) -> bool {
        self.disliked_ids.contains(track_id)
    }

    pub fn record_play_start(&mut self, track: &Track) {
        self.bump_artist(track, 0.5);
        self.bump_keywords(track, 0.15);
    }

    pub fn record_play_complete(&mut self, track: &Track) {
        self.bump_artist(track, 2.0);
        self.bump_keywords(track, 0.6);
        self.bump_genres(track, 1.2);
        if self.completed_ids.len() >= MAX_COMPLETED_IDS {
            if let Some(drop_key) = self.completed_ids.iter().next().cloned() {
                self.completed_ids.remove(&drop_key);
            }
        }
        self.completed_ids.insert(track.id.clone());
    }

    pub fn record_early_skip(&mut self, track: &Track) {
        self.bump_artist(track, -2.5);
        self.bump_keywords(track, -0.5);
        self.bump_genres(track, -0.8);
    }

    pub fn record_like(&mut self, track: &Track, liked: bool) {
        if liked {
            self.disliked_ids.remove(&track.id);
            self.disliked_tracks.retain(|t| t.id != track.id);
            self.bump_artist(track, 4.0);
            self.bump_keywords(track, 1.0);
            self.bump_genres(track, 2.2);
        } else {
            self.bump_artist(track, -2.0);
            self.bump_keywords(track, -0.5);
            self.bump_genres(track, -1.0);
        }
    }

    pub fn record_dislike(&mut self, track: &Track) {
        self.disliked_ids.insert(track.id.clone());
        self.disliked_tracks.retain(|t| t.id != track.id);
        self.disliked_tracks.insert(0, track.clone());
        self.favorites.retain(|t| t.id != track.id);
        self.bump_artist(track, -10.0);
        self.bump_keywords(track, -1.5);
        self.bump_genres(track, -4.0);
    }

    pub fn unban_track(&mut self, track_id: &str) -> bool {
        let removed_id = self.disliked_ids.remove(track_id);
        let before = self.disliked_tracks.len();
        self.disliked_tracks.retain(|t| t.id != track_id);
        removed_id || self.disliked_tracks.len() != before
    }

    pub fn is_subscribed(&self, profile_id: &str, profile_url: &str) -> bool {
        self.subscribed_profiles.iter().any(|p| {
            (!profile_id.is_empty() && p.id.eq_ignore_ascii_case(profile_id))
                || (!profile_url.is_empty() && p.url.eq_ignore_ascii_case(profile_url))
        })
    }

    /// Toggles subscription to an artist/channel profile. Returns `true` if now subscribed.
    pub fn toggle_subscription(&mut self, profile: ProfileSearchResult) -> bool {
        if let Some(pos) = self.subscribed_profiles.iter().position(|p| {
            (!profile.id.is_empty() && p.id.eq_ignore_ascii_case(&profile.id))
                || (!profile.url.is_empty() && p.url.eq_ignore_ascii_case(&profile.url))
        }) {
            let removed = self.subscribed_profiles.remove(pos);
            if let Some(key) = normalize_artist_key(&removed.name) {
                let entry = self.taste_artist_scores.entry(key).or_insert(0.0);
                *entry = (*entry - 1.5).clamp(-30.0, 40.0);
            }
            false
        } else {
            if let Some(key) = normalize_artist_key(&profile.name) {
                let entry = self.taste_artist_scores.entry(key).or_insert(0.0);
                *entry = (*entry + 3.5).clamp(-30.0, 40.0);
                prune_score_map(&mut self.taste_artist_scores);
            }
            self.subscribed_profiles.insert(0, profile);
            true
        }
    }

    /// Records a non-skip artist transition (`from` -> `to`) into `transition_graph`
    /// (capped at 200 artist keys, 10 outgoing edges per key).
    pub fn record_transition(&mut self, from: &Track, to: &Track) {
        let Some(from_key) = normalize_artist_key(&from.channel) else {
            return;
        };
        let Some(to_key) = normalize_artist_key(&to.channel) else {
            return;
        };
        if from_key == to_key {
            return;
        }
        if !self.transition_graph.contains_key(&from_key)
            && self.transition_graph.len() >= MAX_TRANSITION_KEYS
        {
            if let Some(evict) = self
                .transition_graph
                .iter()
                .min_by_key(|(_, edges)| edges.values().copied().sum::<u16>())
                .map(|(k, _)| k.clone())
            {
                self.transition_graph.remove(&evict);
            }
        }
        let edges = self.transition_graph.entry(from_key).or_default();
        if !edges.contains_key(&to_key) && edges.len() >= MAX_TRANSITION_EDGES {
            if let Some(weak_edge) = edges
                .iter()
                .min_by_key(|(_, &cnt)| cnt)
                .map(|(k, _)| k.clone())
            {
                edges.remove(&weak_edge);
            }
        }
        let cnt = edges.entry(to_key).or_insert(0);
        *cnt = cnt.saturating_add(1);
    }

    /// Softly decays old taste scores once per 24h (0.92x/day) so fresh tastes dominate.
    pub fn apply_taste_decay(&mut self) {
        let now = now_unix_secs();
        if now == 0 {
            return;
        }
        if self.taste_last_decay_ts == 0 {
            self.taste_last_decay_ts = now;
            return;
        }
        let elapsed_secs = now.saturating_sub(self.taste_last_decay_ts);
        if elapsed_secs < 86_400 {
            return;
        }
        let days = (elapsed_secs as f32 / 86_400.0).min(30.0);
        let factor = 0.92_f32.powf(days);
        for v in self.taste_artist_scores.values_mut() {
            *v *= factor;
        }
        self.taste_artist_scores.retain(|_, v| v.abs() >= 0.05);
        for v in self.taste_keyword_scores.values_mut() {
            *v *= factor;
        }
        self.taste_keyword_scores.retain(|_, v| v.abs() >= 0.05);
        for v in self.taste_genre_scores.values_mut() {
            *v *= factor;
        }
        self.taste_genre_scores.retain(|_, v| v.abs() >= 0.05);
        self.taste_last_decay_ts = now;
    }

    pub fn score_candidate(&self, track: &Track, recent_artists: &[String]) -> f32 {
        let fav_ids: HashSet<String> = self.favorites.iter().map(|t| t.id.clone()).collect();
        score_candidate_inner(
            &self.taste_artist_scores,
            &self.taste_keyword_scores,
            &self.taste_genre_scores,
            &HashMap::new(),
            &self.disliked_ids,
            &self.completed_ids,
            &fav_ids,
            &[],
            &[],
            self.discovery_level,
            track,
            recent_artists,
        )
    }

    pub fn taste_snapshot(&self) -> TasteSnapshot {
        TasteSnapshot::from_library(self)
    }

    /// Merges another device's `Library` into `self` without losing local tracks or `downloads`.
    /// Idempotent for taste scores (keeps stronger absolute signal per key).
    pub fn merge_from(&mut self, other: Library) {
        let mut fav_ids: HashSet<String> = self.favorites.iter().map(|t| t.id.clone()).collect();
        for track in other.favorites {
            if !track.id.is_empty() && fav_ids.insert(track.id.clone()) {
                self.favorites.push(track);
            }
        }

        for incoming_pl in other.playlists {
            let trimmed = incoming_pl.name.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(existing) = self
                .playlists
                .iter_mut()
                .find(|p| p.name.trim().eq_ignore_ascii_case(trimmed))
            {
                let mut seen: HashSet<String> =
                    existing.tracks.iter().map(|t| t.id.clone()).collect();
                for track in incoming_pl.tracks {
                    if !track.id.is_empty() && seen.insert(track.id.clone()) {
                        existing.tracks.push(track);
                    }
                }
            } else {
                let mut seen = HashSet::new();
                let deduped_tracks: Vec<Track> = incoming_pl
                    .tracks
                    .into_iter()
                    .filter(|t| !t.id.is_empty() && seen.insert(t.id.clone()))
                    .collect();
                self.playlists.push(Playlist {
                    name: trimmed.to_string(),
                    tracks: deduped_tracks,
                });
            }
        }

        for id in other.disliked_ids {
            if !id.is_empty() {
                self.disliked_ids.insert(id);
            }
        }

        let mut disliked_seen: HashSet<String> =
            self.disliked_tracks.iter().map(|t| t.id.clone()).collect();
        for tr in other.disliked_tracks {
            if !tr.id.is_empty() && disliked_seen.insert(tr.id.clone()) {
                self.disliked_ids.insert(tr.id.clone());
                self.disliked_tracks.push(tr);
            }
        }

        for prof in other.subscribed_profiles {
            if !prof.url.is_empty() && !self.is_subscribed(&prof.id, &prof.url) {
                self.subscribed_profiles.push(prof);
            }
        }

        for id in other.completed_ids {
            if self.completed_ids.len() >= MAX_COMPLETED_IDS {
                break;
            }
            if !id.is_empty() {
                self.completed_ids.insert(id);
            }
        }

        merge_score_map(&mut self.taste_artist_scores, other.taste_artist_scores);
        merge_score_map(&mut self.taste_keyword_scores, other.taste_keyword_scores);
        merge_score_map(&mut self.taste_genre_scores, other.taste_genre_scores);

        for (from_artist, edges) in other.transition_graph {
            if self.transition_graph.len() >= MAX_TRANSITION_KEYS
                && !self.transition_graph.contains_key(&from_artist)
            {
                continue;
            }
            let target_edges = self.transition_graph.entry(from_artist).or_default();
            for (to_artist, count) in edges {
                if target_edges.len() >= MAX_TRANSITION_EDGES
                    && !target_edges.contains_key(&to_artist)
                {
                    continue;
                }
                let slot = target_edges.entry(to_artist).or_insert(0);
                *slot = (*slot).max(count);
            }
        }
    }

    /// Replaces this device's library collections & taste data with `other`,
    /// preserving local offline `downloads` and device-specific settings.
    pub fn replace_from(&mut self, other: Library) {
        self.favorites = other.favorites;
        self.playlists = other.playlists;
        self.disliked_ids = other.disliked_ids;
        self.disliked_tracks = other.disliked_tracks;
        for t in &self.disliked_tracks {
            if !t.id.is_empty() {
                self.disliked_ids.insert(t.id.clone());
            }
        }
        self.subscribed_profiles = other.subscribed_profiles;
        self.completed_ids = other.completed_ids;
        self.taste_artist_scores = other.taste_artist_scores;
        self.taste_keyword_scores = other.taste_keyword_scores;
        self.taste_genre_scores = other.taste_genre_scores;
        self.transition_graph = other.transition_graph;
        self.taste_last_decay_ts = other.taste_last_decay_ts;
    }

    fn bump_artist(&mut self, track: &Track, delta: f32) {
        let Some(key) = normalize_artist_key(&track.channel) else {
            return;
        };
        let entry = self.taste_artist_scores.entry(key).or_insert(0.0);
        *entry = (*entry + delta).clamp(-30.0, 40.0);
        prune_score_map(&mut self.taste_artist_scores);
    }

    fn bump_keywords(&mut self, track: &Track, delta: f32) {
        for kw in extract_taste_keywords(&track.title) {
            let entry = self.taste_keyword_scores.entry(kw).or_insert(0.0);
            *entry = (*entry + delta).clamp(-20.0, 25.0);
        }
        prune_score_map(&mut self.taste_keyword_scores);
    }

    fn bump_genres(&mut self, track: &Track, delta: f32) {
        for g in detect_genre_tags(track) {
            let entry = self.taste_genre_scores.entry(g.to_string()).or_insert(0.0);
            *entry = (*entry + delta).clamp(-25.0, 35.0);
        }
    }
}

fn merge_score_map(dst: &mut HashMap<String, f32>, src: HashMap<String, f32>) {
    for (k, v) in src {
        dst.entry(k)
            .and_modify(|cur| {
                if v.abs() > cur.abs() {
                    *cur = v;
                }
            })
            .or_insert(v);
    }
    prune_score_map(dst);
}

pub fn title_has_long_loop_marker(title: &str) -> bool {
    let lower = title.to_ascii_lowercase();
    lower.contains("10 hours")
        || lower.contains("10 hour")
        || lower.contains("1 hour loop")
        || lower.contains("full album stream")
}

/// Lightweight local genre/tag classifier (zero network calls, zero extra RAM).
pub fn detect_genre_tags(track: &Track) -> Vec<&'static str> {
    let text = format!("{} {}", track.title, track.channel).to_lowercase();
    let mut tags = Vec::new();
    let rules: &[(&str, &[&str])] = &[
        ("ambient", &["ambient", "soundscape", "drone", "calm"]),
        ("breakcore", &["breakcore", "jungle", "amen break"]),
        ("dnb", &["dnb", "drum and bass", "drum & bass", "liquid dnb"]),
        ("ost", &["ost", "soundtrack", "game music", "bgm"]),
        ("lofi", &["lofi", "lo-fi", "chillhop", "beats to"]),
        ("slowed", &["slowed", "reverb", "daycore"]),
        ("phonk", &["phonk", "drift phonk", "memphis"]),
        ("shoegaze", &["shoegaze", "dream pop", "dreampop"]),
        ("synthwave", &["synthwave", "retrowave", "outrun", "cyberpunk"]),
        ("vaporwave", &["vaporwave", "future funk", "mallsoft"]),
        ("dreamcore", &["dreamcore", "weirdcore", "liminal", "yume nikki", "yume 2kki"]),
        ("chiptune", &["chiptune", "8-bit", "8bit", "16-bit", "pixel"]),
        ("vocaloid", &["vocaloid", "miku", "hatsune", "utau", "synthv"]),
        ("hyperpop", &["hyperpop", "glitchcore", "digicore"]),
        ("electronic", &["electronic", "edm", "techno", "trance", "house", "idm"]),
        ("rock", &["rock", "alt rock", "post-rock", "grunge", "punk"]),
        ("metal", &["metal", "blackgaze", "metalcore"]),
        ("indie", &["indie", "bedroom pop", "alt pop"]),
        ("hiphop", &["hip hop", "hip-hop", "rap", "trap"]),
        ("jazz", &["jazz", "bossa nova", "swing"]),
        ("classical", &["classical", "piano", "orchestra", "symphony", "violin"]),
        ("pop", &["j-pop", "jpop", "k-pop", "kpop", "city pop"]),
    ];
    for &(tag, needles) in rules {
        if needles.iter().any(|n| text.contains(n)) {
            tags.push(tag);
        }
    }
    tags
}

pub fn normalize_artist_key(channel: &str) -> Option<String> {
    let trimmed = channel
        .trim()
        .strip_suffix(" - Topic")
        .unwrap_or(channel.trim())
        .trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("unknown")
        || trimmed.eq_ignore_ascii_case("local file")
    {
        return None;
    }
    Some(trimmed.to_lowercase())
}

pub fn extract_taste_keywords(title: &str) -> Vec<String> {
    const NOISE: &[&str] = &[
        "official", "video", "audio", "lyrics", "lyric", "hd", "hq", "4k", "mv", "pv",
        "slowed", "reverb", "nightcore", "sped", "up", "extended", "loop", "ost",
        "theme", "remix", "cover", "version", "ver", "full", "hour", "hours", "mix",
        "music", "track", "feat", "ft", "prod", "visualizer", "remastered",
    ];
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for part in title.split(|c: char| !c.is_alphanumeric()) {
        let lower = part.to_lowercase();
        if lower.chars().count() < 3 || lower.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        if NOISE.contains(&lower.as_str()) {
            continue;
        }
        if seen.insert(lower.clone()) {
            out.push(lower);
            if out.len() >= 6 {
                break;
            }
        }
    }
    out
}

fn prune_score_map(map: &mut HashMap<String, f32>) {
    if map.len() <= MAX_TASTE_ENTRIES {
        return;
    }
    if let Some(weakest) = map
        .iter()
        .min_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
        .map(|(k, _)| k.clone())
    {
        map.remove(&weakest);
    }
}

#[allow(clippy::too_many_arguments)]
fn score_candidate_inner(
    artist_scores: &HashMap<String, f32>,
    keyword_scores: &HashMap<String, f32>,
    genre_scores: &HashMap<String, f32>,
    transition_boost: &HashMap<String, f32>,
    disliked_ids: &HashSet<String>,
    completed_ids: &HashSet<String>,
    favorite_ids: &HashSet<String>,
    session_artists: &[String],
    session_keywords: &[String],
    discovery_level: f32,
    track: &Track,
    recent_artists: &[String],
) -> f32 {
    if disliked_ids.contains(&track.id) {
        return -1.0e9;
    }
    let d = discovery_level.clamp(0.0, 1.0);
    let mut score = 0.0_f32;

    // Familiar vs Discover weights controlled by `discovery_level`.
    let artist_weight = 1.8 - 1.2 * d;
    let repeat_penalty = 2.0 + 3.0 * d;
    let fresh_bonus = 0.4 + 4.0 * d;

    if let Some(artist_key) = normalize_artist_key(&track.channel) {
        if let Some(&a_score) = artist_scores.get(&artist_key) {
            if d > 0.65 && a_score > 2.0 {
                score += a_score * artist_weight * 0.55 - (d - 0.65) * 4.0;
            } else {
                score += a_score * artist_weight;
            }
        } else if d > 0.5 {
            score += (d - 0.5) * 4.0;
        }

        // Co-occurrence transition bonus when this artist frequently follows current.
        if let Some(&t_boost) = transition_boost.get(&artist_key) {
            score += t_boost * 1.6;
        }

        let repeats = recent_artists
            .iter()
            .filter(|r| normalize_artist_key(r).as_deref() == Some(artist_key.as_str()))
            .count();
        if repeats > 0 {
            score -= (repeats as f32) * repeat_penalty;
        } else if session_artists.iter().any(|s| s == &artist_key) {
            score += 1.8 * (1.0 - 0.4 * d);
        }
    }

    // Genre/tag preference score.
    for g in detect_genre_tags(track) {
        if let Some(&g_score) = genre_scores.get(g) {
            score += g_score * 0.9;
        }
    }

    let kws = extract_taste_keywords(&track.title);
    for kw in &kws {
        if let Some(&k_score) = keyword_scores.get(kw) {
            score += k_score * 0.6;
        }
    }

    // Session mood keyword cohesion so Autoplay stays in the current vibe.
    if !session_keywords.is_empty() {
        let mut mood_hits = 0usize;
        for kw in &kws {
            if session_keywords.iter().any(|sk| sk == kw) {
                mood_hits += 1;
                if mood_hits >= 4 {
                    break;
                }
            }
        }
        score += (mood_hits as f32) * 1.25;
    }

    let is_completed = completed_ids.contains(&track.id);
    let is_fav = favorite_ids.contains(&track.id);
    if !is_completed && !is_fav {
        score += fresh_bonus;
    } else if is_completed && d > 0.4 {
        score -= (d - 0.4) * 3.5;
    }
    score
}

#[derive(Debug, Clone)]
pub struct PlayerStatus {
    pub playing: bool,
    pub paused: bool,
    pub buffering: bool,
    pub position: f64,
    pub duration: f64,
    pub buffered_until: f64,
    pub cache_buffering_state: Option<f64>,
    pub volume: u8,
    pub video_enabled: bool,
    pub video_mode: VideoMode,
    pub current_track: Option<Track>,
    pub error: Option<String>,
    /// Set to `true` once when a track reaches natural EOF so UI can auto-advance.
    pub track_ended: bool,
    /// Set to `true` once when user manually closes the popped-out mpv video window (`X`).
    pub video_window_closed: bool,
    /// Active decoded audio codec name reported by mpv (e.g. "opus", "aac", "mp3", "flac").
    pub audio_codec: Option<String>,
    /// Active audio bitrate in kbps reported by mpv (`audio-bitrate` / 1000).
    pub audio_bitrate_kbps: Option<u32>,
    /// Active audio sample rate in Hz reported by mpv (e.g. 48000, 44100).
    pub audio_sample_rate_hz: Option<u32>,
    /// Active audio channel count reported by mpv (e.g. 2 for stereo, 1 for mono).
    pub audio_channels: Option<u32>,
}

impl Default for PlayerStatus {
    fn default() -> Self {
        Self {
            playing: false,
            paused: false,
            buffering: false,
            position: 0.0,
            duration: 0.0,
            buffered_until: 0.0,
            cache_buffering_state: None,
            volume: default_volume(),
            video_enabled: false,
            video_mode: VideoMode::Off,
            current_track: None,
            error: None,
            track_ended: false,
            video_window_closed: false,
            audio_codec: None,
            audio_bitrate_kbps: None,
            audio_sample_rate_hz: None,
            audio_channels: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DownloadProgress {
    pub component: String,
    pub message: String,
    pub fraction: Option<f32>,
    pub done: bool,
    pub error: Option<String>,
}

pub fn format_time(secs: f64) -> String {
    let total = secs.max(0.0).floor() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}
