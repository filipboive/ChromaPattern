//! Bounded, borrowed traversal of an embedded table of contents.
use super::{MAX_TOC_DEPTH, MAX_TOC_ENTRIES};
use gstreamer as gst;

// The safe list getters collect *all* siblings before we can enforce the
// budget. Keep the native list borrowed from the TOC throughout this walk.
#[derive(Clone, Copy)]
struct Siblings<'a>(Option<&'a gst::glib::ffi::GList>);

impl<'a> Siblings<'a> {
    fn roots(toc: &'a gst::TocRef) -> Self {
        // SAFETY: GStreamer lends the list and its entries for the life of toc.
        let first = unsafe { gst::ffi::gst_toc_get_entries(toc.as_ptr()).as_ref() };
        Self(first)
    }

    fn children(entry: &'a gst::TocEntryRef) -> Self {
        // SAFETY: The child list belongs to the borrowed entry.
        let first = unsafe { gst::ffi::gst_toc_entry_get_sub_entries(entry.as_ptr()).as_ref() };
        Self(first)
    }

    fn pop(&mut self, remaining: &mut usize) -> Option<&'a gst::TocEntryRef> {
        while *remaining > 0 {
            let node = self.0?;
            *remaining -= 1;
            // SAFETY: Every successor belongs to the same borrowed list.
            self.0 = unsafe { node.next.as_ref() };
            if !node.data.is_null() {
                // SAFETY: Both list getters return GstTocEntry pointers.
                // The owning TOC stays borrowed for the full walk.
                return Some(unsafe { gst::TocEntryRef::from_ptr(node.data.cast()) });
            }
        }
        None
    }

    // Editions are alternatives. GStreamer doesn't expose EditionFlagDefault.
    // Choose the first nonempty one, counting its own level against the depth
    // limit. Even empty editions exclude any loose, top-level chapters.
    fn selected(mut self) -> (Self, usize) {
        let mut selected = (self, 1);
        let mut remaining = MAX_TOC_ENTRIES;
        while let Some(entry) = self.pop(&mut remaining) {
            if entry.entry_type() == gst::TocEntryType::Edition {
                let children = Self::children(entry);
                selected = (children, 2);
                if children.0.is_some() {
                    break;
                }
            }
        }
        selected
    }
}

/// Depth-first TOC order. All levels share one budget, including entries
/// that have no start time or aren't chapters.
pub(super) fn entries(toc: &gst::TocRef) -> impl Iterator<Item = (&gst::TocEntryRef, usize)> {
    let (mut siblings, first_depth) = Siblings::roots(toc).selected();
    let mut parents = Vec::new();
    let mut remaining = MAX_TOC_ENTRIES;
    std::iter::from_fn(move || {
        while remaining > 0 {
            let Some(entry) = siblings.pop(&mut remaining) else {
                siblings = parents.pop()?;
                continue;
            };
            let depth = first_depth + parents.len();
            if depth < MAX_TOC_DEPTH && remaining > 0 {
                let children = Siblings::children(entry);
                if children.0.is_some() {
                    parents.push(siblings);
                    siblings = children;
                }
            }
            return Some((entry, depth));
        }
        None
    })
}
