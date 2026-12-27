// SPDX-License-Identifier: GPL-3.0-or-later
//! How video reaches the screen: straight through GTK's sink, or through
//! OpenGL first where the desktop cannot import the decoder's buffers.

#[cfg(target_os = "linux")]
use super::gstreamer_ready;
#[cfg(not(target_os = "macos"))]
use gst::prelude::*;
use gstreamer as gst;
use gtk::gdk;
#[cfg(target_os = "linux")]
use gtk::prelude::*;

/// Overlap the first paintable's display setup with the registry scan. With
/// a cached registry, the VA plugin can load while GTK prepares the display.
#[cfg(target_os = "linux")]
pub fn prepare_first_window(file: Option<&gio::File>) {
    let Some(display) = wayland_display() else {
        return;
    };
    if gstreamer_ready() {
        if !file.is_some_and(likely_va_video) {
            return;
        }
        // The cached factory tells us whether VA is preferred here. Loading
        // the plugin creates no decoder and leaves selection to GstPlay.
        let Some(factory) = gst::ElementFactory::find("vah264dec")
            .filter(|factory| factory.rank() >= gst::Rank::PRIMARY)
        else {
            return;
        };
        drop(gio::spawn_blocking(move || {
            let _ = factory.load();
        }));
    }
    // Query on GTK's thread. The sink will reuse GDK's cached formats.
    let _ = display.dmabuf_formats();
}

// A hint for speculative loading only. Restrict it to common H.264/HEVC
// containers so e.g. software VP8 playback doesn't pay for a VA driver.
#[cfg(target_os = "linux")]
fn likely_va_video(file: &gio::File) -> bool {
    file.basename()
        .as_deref()
        .and_then(std::path::Path::extension)
        .is_some_and(|ext| {
            ["mp4", "m4v", "mkv"]
                .iter()
                .any(|suffix| ext.eq_ignore_ascii_case(suffix))
        })
}

/// What GstPlay should render into so that `sink` shows the video: `sink`
/// itself or a GL wrapper around it. `paintable` is the one of `sink`.
pub(super) fn render_sink(sink: &gst::Element, paintable: &gdk::Paintable) -> gst::Element {
    #[cfg(not(target_os = "macos"))]
    {
        let has_gl_context = paintable
            .property::<Option<glib::Object>>("gl-context")
            .is_some();
        // Keep the GL wrapper available when the GTK renderer is explicitly forced to GL.
        let force_gl_sinkbin = std::env::var("GSK_RENDERER").is_ok_and(|renderer| {
            ["gl", "opengl", "ngl"]
                .iter()
                .any(|value| renderer.eq_ignore_ascii_case(value))
        });
        if has_gl_context
            && (force_gl_sinkbin || !supports_wayland_dmabuf(sink))
            && let Ok(glsinkbin) = gst::ElementFactory::make("glsinkbin").build()
        {
            glsinkbin.set_property("sink", sink);
            glsinkbin
        } else {
            sink.clone()
        }
    }
    #[cfg(target_os = "macos")]
    {
        let _ = paintable;
        sink.clone()
    }
}

#[cfg(target_os = "linux")]
fn wayland_display() -> Option<gdk::Display> {
    gdk::Display::default().filter(|display| display.type_().name() == "GdkWaylandDisplay")
}

#[cfg(not(target_os = "macos"))]
fn supports_wayland_dmabuf(sink: &gst::Element) -> bool {
    #[cfg(target_os = "linux")]
    {
        if wayland_display().is_none() {
            return false;
        }

        let Some(sink_pad) = sink.static_pad("sink") else {
            return false;
        };
        has_dmabuf_import_formats(&sink_pad.query_caps(None))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = sink;
        false
    }
}

#[cfg(target_os = "linux")]
fn has_dmabuf_import_formats(caps: &gst::CapsRef) -> bool {
    caps.iter_with_features().any(|(structure, features)| {
        features.contains("memory:DMABuf")
            && structure.name() == "video/x-raw"
            && structure.get::<&str>("format").is_ok_and(|format| format == "DMA_DRM")
            // The sink builds this list from GDK's supported fourcc/modifier
            // pairs when its paintable is created.
            && structure.get::<gst::List>("drm-format")
                .is_ok_and(|formats| !formats.as_slice().is_empty())
    })
}
