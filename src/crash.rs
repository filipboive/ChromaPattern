//! The last fatal playback failure. Ordinary shutdown leaves no new report.
mod record;

use crate::player::PlayerEvent;
use std::{cell::RefCell, path::Path};

thread_local! {
    static LATEST: RefCell<Option<String>> = const { RefCell::new(None) };
}

pub(crate) fn latest() -> Option<String> {
    LATEST.with_borrow(Clone::clone)
}

pub(crate) fn dismiss() {
    LATEST.set(None);
}

pub(crate) fn start() {
    let task = gio::spawn_blocking(|| record::start(&crate::state_file::app_data_dir()?));
    glib::spawn_future_local(async move {
        if let Ok(Ok(Some(report))) = task.await {
            LATEST.set(Some(report));
            crate::window::refresh_crash_details();
        }
    });
}

// Keep the preview and copied plain text alike. Metadata must not be
// able to add lines or hide what a path contains with bidi controls.
fn plain(text: &str, limit: usize) -> String {
    text.chars()
        .take(limit)
        .map(|ch| match ch {
            '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{2028}' | '\u{2029}' => '�',
            ch if ch.is_control() => '�',
            ch => ch,
        })
        .collect()
}

/// One window's latest events. Don't query GstPlay during a callback or a
/// crash. With several windows the most recent one to report playback wins.
#[derive(Default)]
pub(crate) struct Playback {
    path: String,
    state: String,
    position: Option<gstreamer::ClockTime>,
    rate: f64,
    tracks: String,
}

impl Playback {
    pub(crate) fn open(&mut self, path: Option<&Path>) {
        *self = Self {
            path: path.map_or_else(
                || "(no local path)".into(),
                |p| plain(&p.to_string_lossy(), 2048),
            ),
            state: "Opening".into(),
            rate: 1.0,
            ..Self::default()
        };
        self.publish();
    }

    pub(crate) fn observe(&mut self, event: &PlayerEvent) {
        match event {
            PlayerEvent::State(state) => self.state = format!("{state:?}"),
            PlayerEvent::RateChanged(rate) => self.rate = *rate,
            PlayerEvent::Position(Some(at))
            | PlayerEvent::SeekDone(Some(at))
            | PlayerEvent::FrameStepped(at) => self.position = Some(*at),
            PlayerEvent::MediaInfo {
                audio_tracks,
                selected_audio_track,
                subtitle_tracks,
                selected_subtitle_track,
                video_size,
                ..
            } => {
                let audio = selected_audio_track.and_then(|i| {
                    let track = audio_tracks.get(i as usize)?;
                    Some(format!("#{} {}", i + 1, plain(&track.label, 160)))
                });
                let subtitles = selected_subtitle_track.and_then(|i| {
                    let track = subtitle_tracks.get(i as usize)?;
                    Some(format!(
                        "#{} {}",
                        i + 1,
                        plain(
                            track
                                .title
                                .as_deref()
                                .or(track.language.as_deref())
                                .unwrap_or(""),
                            160
                        )
                    ))
                });
                self.tracks = format!(
                    "Last reported streams\nVideo {}\nAudio {}\nSubtitles {}\n",
                    video_size.map_or_else(|| "unknown".to_owned(), |(w, h)| format!("{w}×{h}")),
                    audio.as_deref().unwrap_or("off or unknown"),
                    subtitles.as_deref().unwrap_or("off or unknown")
                );
            }
            _ => return,
        }
        self.publish();
    }

    fn publish(&self) {
        if !self.path.is_empty() {
            let at = self
                .position
                .map_or_else(|| "unknown".to_owned(), |at| format!("{at:.3}"));
            record::playback(format!(
                "Last observed playback\nFile {}\n{} at {at}, {}×\n{}",
                self.path, self.state, self.rate, self.tracks
            ));
        }
    }
}
