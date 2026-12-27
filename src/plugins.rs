//! Optional GStreamer codec installation through GstPbutils.
use gstreamer as gst;
use gstreamer_pbutils as pbutils;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallResult {
    Installed,
    NotFound,
    Failed,
}

pub fn supported() -> bool {
    pbutils::missing_plugins::install_plugins_supported()
}

/// Ask GstPbutils to install the missing plugin details and deliver the result
/// back on the GTK main context. The callback may therefore capture GTK state.
pub fn install(details: Vec<String>, callback: impl FnOnce(InstallResult) + 'static) {
    if details.is_empty() {
        callback(InstallResult::Failed);
        return;
    }

    let (sender, receiver) = async_channel::bounded(1);
    let detail_refs: Vec<_> = details.iter().map(String::as_str).collect();
    let started =
        pbutils::missing_plugins::install_plugins_async(&detail_refs, None, move |result| {
            let _ = sender.send_blocking(result);
        });
    if !matches!(started, pbutils::InstallPluginsReturn::StartedOk) {
        callback(classify(started));
        return;
    }

    let context = glib::MainContext::ref_thread_default();
    context.spawn_local(async move {
        if let Ok(result) = receiver.recv().await {
            let result = classify(result);
            if result == InstallResult::Installed {
                let _ = gst::Registry::update();
            }
            callback(result);
        }
    });
}

fn classify(result: pbutils::InstallPluginsReturn) -> InstallResult {
    match result {
        pbutils::InstallPluginsReturn::Success => InstallResult::Installed,
        pbutils::InstallPluginsReturn::NotFound => InstallResult::NotFound,
        _ => InstallResult::Failed,
    }
}
