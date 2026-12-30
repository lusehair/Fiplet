//! Types shared between threads (light version).

use std::sync::mpsc::Sender;

use crate::server;

/// Case-insensitive (artist, title) pair used to identify a track.
pub type TrackKey = (String, String);

/// Currently playing track, resolved via the Radio France open API.
#[derive(Clone, Debug, Default)]
pub struct NowPlaying {
    pub title: String,
    pub artist: String,
    /// Index of the relevant station in [`crate::stations::STATIONS`].
    pub station_index: usize,
    /// Cover art URL provided by the metadata source (Radio France), if any.
    /// When absent, the cover is looked up on iTunes from artist + title.
    pub cover_url: Option<String>,
}

impl NowPlaying {
    /// Case-insensitive deduplication key (artist, title).
    pub fn dedup_key(&self) -> TrackKey {
        (self.artist.to_lowercase(), self.title.to_lowercase())
    }
}

/// Events pushed to the main loop from the worker threads.
#[derive(Debug)]
pub enum AppEvent {
    /// New resolved track.
    NowPlaying(NowPlaying),
    /// No track resolved (spoken program / error).
    MetadataCleared { station_index: usize },
    /// The API rejected the request (invalid key, …) or returned a GraphQL
    /// error. Shown in place of the track title.
    ApiError {
        station_index: usize,
        unauthorized: bool,
    },
    /// Album cover art downloaded from iTunes. `key` identifies the track it
    /// was fetched for, so a late cover is never applied to a newer track.
    Cover {
        station_index: usize,
        key: TrackKey,
        jpeg: Vec<u8>,
    },
    /// Play/Pause media key (keyboard or Control Center): toggles.
    MediaPlayPause,
    /// Explicit Play command (Control Center): resumes if paused, else no-op.
    MediaPlay,
    /// Explicit Pause command (Control Center, headphones unplugged, another
    /// app starting playback): pauses if playing, else no-op.
    MediaPause,
    /// Next media key (next station).
    MediaNext,
    /// Previous media key (previous station).
    MediaPrev,
    /// There is no sound, usually because the live stream could not be
    /// (re)connected (network down): the audio thread is on it. Used to show an
    /// "offline" hint.
    StreamOffline,
    /// The live stream is playing. Sent for every new connection, whether or not
    /// there was an outage: the UI can never be left showing a stale one.
    StreamOnline,
    /// No audio output could be opened: the audio thread is retrying.
    AudioUnavailable,
    /// Result of an attempt at sending a like to the server.
    LikeSent(Result<(), server::Error>),
    /// Result of the [`server::check`] with this `id`.
    ServerChecked {
        id: u32,
        result: Result<(), server::Error>,
    },
}

/// Sending half of the event channel, for the worker threads: queues the
/// event and wakes the main thread so it gets handled right away (no polling).
#[derive(Clone)]
pub struct EventSender {
    tx: Sender<AppEvent>,
    wake: fn(),
}

impl EventSender {
    pub fn new(tx: Sender<AppEvent>, wake: fn()) -> Self {
        Self { tx, wake }
    }

    pub fn send(&self, ev: AppEvent) {
        if self.tx.send(ev).is_ok() {
            (self.wake)();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedup_key_is_case_insensitive() {
        let a = NowPlaying {
            title: "Blue In Green".into(),
            artist: "Miles DAVIS".into(),
            station_index: 0,
            cover_url: None,
        };
        let b = NowPlaying {
            title: "blue in green".into(),
            artist: "miles davis".into(),
            station_index: 3,
            cover_url: None,
        };
        assert_eq!(a.dedup_key(), b.dedup_key());
    }
}
