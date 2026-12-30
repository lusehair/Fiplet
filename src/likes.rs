//! "Like" system (light version): stores liked tracks in a JSON file.
//! Unlike the full version, there are no downloads: the list is used only for
//! display (the "Favorites" submenu).

use serde::{Deserialize, Serialize};

use crate::config;
use crate::model::{NowPlaying, TrackKey};
use crate::stations::STATIONS;

/// A liked entry, as serialized in `likes.json`.
#[derive(Serialize, Deserialize, Clone)]
pub struct Like {
    pub title: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub station: String,
    /// Like date (Unix timestamp, in seconds).
    #[serde(default)]
    pub liked_at_unix: i64,
}

impl Like {
    /// Case-insensitive deduplication key (artist, title).
    pub fn key(&self) -> TrackKey {
        (self.artist.to_lowercase(), self.title.to_lowercase())
    }
}

/// Loads all likes (empty list if missing or unreadable).
pub fn all() -> Vec<Like> {
    load().unwrap_or_else(|e| {
        log!("likes: failed to read: {e}");
        Vec::new()
    })
}

/// Loads the likes in order to modify them. On error they may still exist:
/// saving anything would lose them.
fn load() -> std::io::Result<Vec<Like>> {
    Ok(config::read_json(&config::likes_json_path())?.unwrap_or_default())
}

/// True if this track is already liked (deduplication on (artist, title)).
pub fn contains(np: &NowPlaying) -> bool {
    let key = np.dedup_key();
    all().iter().any(|l| l.key() == key)
}

/// Adds the current track to the likes. Returns the `Like` created if it was
/// added, `None` if it was already present or if the title is empty.
pub fn add(np: &NowPlaying) -> std::io::Result<Option<Like>> {
    if np.title.is_empty() {
        return Ok(None);
    }
    let mut likes = load()?;
    let key = np.dedup_key();
    if likes.iter().any(|l| l.key() == key) {
        return Ok(None);
    }

    let like = Like {
        title: np.title.clone(),
        artist: np.artist.clone(),
        station: STATIONS
            .get(np.station_index)
            .map(|s| s.name.to_string())
            .unwrap_or_default(),
        liked_at_unix: config::now_secs(),
    };
    likes.push(like.clone());
    save(&likes)?;
    Ok(Some(like))
}

/// Removes the liked track matching `key` (case-insensitive artist/title).
/// Returns true if something was removed.
pub fn remove_by_key(key: &TrackKey) -> bool {
    let removed = load().and_then(|mut likes| {
        let before = likes.len();
        likes.retain(|l| &l.key() != key);
        let found = likes.len() != before;
        if found {
            save(&likes)?;
        }
        Ok(found)
    });
    removed.unwrap_or_else(|e| {
        log!("likes: failed to remove: {e}");
        false
    })
}

fn save(likes: &[Like]) -> std::io::Result<()> {
    let json = serde_json::to_vec_pretty(likes)?;
    config::write_atomic(&config::likes_json_path(), &json)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn like_key_matches_now_playing_key_case_insensitively() {
        let like = Like {
            title: "So What".into(),
            artist: "MILES Davis".into(),
            station: "FIP".into(),
            liked_at_unix: 0,
        };
        let np = NowPlaying {
            title: "so what".into(),
            artist: "miles davis".into(),
            station_index: 0,
            cover_url: None,
        };
        assert_eq!(like.key(), np.dedup_key());
    }

    #[test]
    fn likes_json_round_trip() {
        let likes = vec![Like {
            title: "T".into(),
            artist: "A".into(),
            station: "FIP".into(),
            liked_at_unix: 42,
        }];
        let json = serde_json::to_vec(&likes).unwrap();
        let back: Vec<Like> = serde_json::from_slice(&json).unwrap();
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].liked_at_unix, 42);
    }
}
