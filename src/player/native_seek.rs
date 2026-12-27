// SPDX-License-Identifier: GPL-3.0-or-later
//! Seeks that GstPlay does not offer: drag previews and the seeks of a step.
//!
//! A seek runs in its caller up to the demuxer, where it waits for the read in
//! progress. A disk that stalls would freeze GTK. GstPlay's thread sends these
//! seeks instead, like its own. A later exact seek, Stop or release cannot
//! overtake one. The reverse does not hold: GstPlay delays exact seeks, so
//! callers wait until none is pending before they send one of these.

use gstreamer::{self as gst, prelude::*};
use std::{
    sync::{Arc, OnceLock, mpsc},
    time::Duration,
};

/// Healthy files answer within a few milliseconds, and callers then go on at
/// once, as if they had sent the seek themselves.
const PATIENCE: Duration = Duration::from_millis(100);

/// Known from the first message that GstPlay has handled on its thread.
#[derive(Clone, Default)]
pub(super) struct NativeSeeks(Arc<OnceLock<glib::MainContext>>);

impl NativeSeeks {
    /// Call this on GstPlay's thread.
    pub(super) fn learn_thread(&self) {
        if self.0.get().is_none()
            && let Some(context) = glib::MainContext::thread_default()
        {
            let _ = self.0.set(context);
        }
    }

    /// Whether the pipeline took the seek. None if that is not known yet.
    /// `late` then gets the answer.
    pub(super) fn send(
        &self,
        pipeline: &gst::Element,
        event: gst::Event,
        late: impl FnOnce(bool) + 'static,
    ) -> Option<bool> {
        let Some(context) = self.0.get() else {
            return Some(pipeline.send_event(event));
        };
        let (answer, answered) = mpsc::channel();
        let (answer_late, answered_late) = async_channel::bounded(1);
        // GstPlay's thread must not end up with the last reference.
        let pipeline = pipeline.downgrade();
        context.invoke_with_priority(glib::Priority::DEFAULT, move || {
            let taken = pipeline.upgrade().is_some_and(|p| p.send_event(event));
            let _ = answer.send(taken);
            let _ = answer_late.try_send(taken);
        });
        if let Ok(taken) = answered.recv_timeout(PATIENCE) {
            return Some(taken);
        }
        glib::MainContext::default().spawn_local(async move {
            if let Ok(taken) = answered_late.recv().await {
                late(taken);
            }
        });
        None
    }
}
