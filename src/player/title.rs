// SPDX-License-Identifier: GPL-3.0-or-later
//! The title stored in a file, and which of its titles counts.
//!
//! GstPlay reports it once the first picture is decoded. The demuxer knows it
//! much earlier, about when the window can appear. Only GstPlay's report uses
//! a sort name or the title of an audio-only file.

use gst::prelude::*;
use gstreamer as gst;
use gstreamer_play as gst_play;

use crate::chapters::limit_title;

const MESSAGE: &str = "showtime-title";

/// Post the title as soon as the demuxer has read it.
pub(super) fn announce(pipeline: &gst::Element) {
    let Some(bin) = pipeline.downcast_ref::<gst::Bin>() else {
        return;
    };
    bin.connect_deep_element_added(|_, _, element| {
        let demuxer = element
            .factory()
            .is_some_and(|factory| factory.has_type(gst::ElementFactoryType::DEMUXER));
        if !demuxer {
            return;
        }
        element.connect_pad_added(|_, pad| {
            // A subtitle file can have a title of its own.
            if !pad.name().starts_with("video") {
                return;
            }
            pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, |pad, info| {
                if let Some(gst::EventView::Tag(event)) = info.event().map(|e| e.view())
                    && let Some(title) = container_title(event.tag())
                    && let Some(demuxer) = pad.parent_element()
                {
                    let news = gst::Structure::builder(MESSAGE)
                        .field("title", title)
                        .build();
                    let _ = demuxer.post_message(gst::message::Application::new(news));
                }
                gst::PadProbeReturn::Ok
            });
        });
    });
}

pub(super) fn announced(message: &gst::Message) -> Option<String> {
    let gst::MessageView::Application(news) = message.view() else {
        return None;
    };
    let news = news.structure().filter(|news| news.name() == MESSAGE)?;
    news.get("title").ok()
}

/// Tags of one track name that track, not the video.
fn container_title(tags: &gst::TagListRef) -> Option<String> {
    if tags.scope() != gst::TagScope::Global {
        return None;
    }
    usable(tags.get::<gst::tags::Title>()?.get())
}

/// GstPlay's title() falls back to the first named video or audio stream.
/// For a video, only the container can override the filename. Audio-only
/// files can still use a song title stored on the audio stream.
pub(super) fn from_media_info(info: &gst_play::PlayMediaInfo) -> Option<String> {
    if info.number_of_video_streams() == 0 {
        // Checked before the limit, unlike in `usable`.
        return info
            .title()
            .filter(|s| !s.trim().is_empty())
            .map(|title| limit_title(&title).to_owned());
    }
    let tags = info.tags()?;
    // A blank title still hides the sort name.
    if let Some(title) = tags.get::<gst::tags::Title>() {
        return usable(title.get());
    }
    usable(tags.get::<gst::tags::TitleSortname>()?.get())
}

/// Return the length-limited title if it contains non-whitespace text.
fn usable(title: &str) -> Option<String> {
    let title = limit_title(title);
    (!title.trim().is_empty()).then(|| title.to_owned())
}
