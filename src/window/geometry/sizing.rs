//! Which operation may choose the next floating size. All inputs are samples,
//! including the size at the end of a compositor grab. GTK owns the actual
//! allocation. A requested size is never evidence that the window reached it.

use super::{
    BASE_MINIMUM, ResizeEdge, ResizeStart, Size, VideoSize, adjust_size_for_drag, clamp_to_bounds,
    fullscreen_restore_size, size_matches_aspect, startup_video_size, window_minimum_for_aspect,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Allocation {
    Constrained,
    Unallocated,
    Floating(Size),
}

/// Sample both before the floating window can move onto a different output.
#[derive(Clone, Copy)]
pub(super) struct Restore {
    pub previous: Size,
    pub monitor: Size,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Work {
    WaitForRelease,
    Snap { from: Size, to: Size },
}

/// Even two snaps between the same sizes have different callbacks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Job {
    serial: u64,
    pub work: Work,
}

enum Resize {
    Idle,
    Restoring { exit: Restore, ready: bool },
    Dragging(ResizeStart),
    Scheduled(Job),
}

pub(super) struct Sizing {
    aspect: Option<f64>,
    minimum: Size,
    bounds: Option<Size>,
    observed: Option<Size>,
    fitted: Option<Size>,
    resize: Resize,
    serial: u64,
}

impl Default for Sizing {
    fn default() -> Self {
        Self {
            aspect: None,
            minimum: BASE_MINIMUM,
            bounds: None,
            observed: None,
            fitted: None,
            resize: Resize::Idle,
            serial: 0,
        }
    }
}

impl Sizing {
    pub(super) fn aspect(&self) -> Option<f64> {
        self.aspect
    }

    pub(super) fn minimum(&self) -> Size {
        self.minimum
    }

    pub(super) fn set_bounds(&mut self, bounds: Size) {
        if bounds.0 > 0 && bounds.1 > 0 {
            self.bounds = Some(bounds);
        }
    }

    pub(super) fn job(&self) -> Option<Job> {
        match self.resize {
            Resize::Scheduled(job) => Some(job),
            _ => None,
        }
    }

    fn schedule(&mut self, work: Work) {
        self.serial = self.serial.wrapping_add(1);
        self.resize = Resize::Scheduled(Job {
            serial: self.serial,
            work,
        });
    }

    fn cancel_job(&mut self) {
        if matches!(self.resize, Resize::Scheduled(_)) {
            self.resize = Resize::Idle;
        }
    }

    pub(super) fn mode_changed(&mut self, restore: Option<Restore>) {
        self.observed = None;
        self.resize = match restore {
            Some(exit) => Resize::Restoring { exit, ready: false },
            None => Resize::Idle,
        };
    }

    /// An idle queued while expanded must not claim the restore. Only a
    /// layout signal after the mode change can admit a floating allocation.
    pub(super) fn surface_layout(&mut self) {
        if let Resize::Restoring { ready, .. } = &mut self.resize {
            *ready = true;
        }
    }

    pub(super) fn allocated(&mut self, allocation: Allocation) -> Option<Size> {
        let Allocation::Floating(size) = allocation else {
            return None;
        };
        if let Resize::Restoring { exit, ready } = self.resize {
            if !ready {
                return None;
            }
            self.resize = Resize::Idle;
            let Restore { previous, monitor } = exit;
            let previous = (previous.0 > 0 && previous.1 > 0).then_some(previous);
            if let Some(aspect) = self.aspect {
                self.minimum = window_minimum_for_aspect(aspect, monitor);
            }
            let target = fullscreen_restore_size(self.aspect, previous, monitor);
            if size != target {
                return Some(target);
            }
        }

        let previous = self.observed.replace(size);
        let aspect = self.aspect?;
        if previous == Some(size) {
            return None;
        }
        if self.waiting().is_some() {
            self.resize = Resize::Idle;
        }
        if size_matches_aspect(size, aspect) {
            self.fitted = Some(size);
        } else if self.idle() {
            if previous.is_none() {
                // The desktop's restore after untile or unmaximize is not a drag.
                self.snap(allocation);
            } else {
                self.schedule(Work::WaitForRelease);
            }
        }
        None
    }

    pub(super) fn reset_video(&mut self) {
        self.aspect = None;
        self.cancel_job();
    }

    /// A new shape invalidates a correction for the old one. A player
    /// restore or a live handle keeps ownership and uses the new shape.
    fn prepare_fit(&mut self, aspect: f64, monitor: Size) -> bool {
        if self.aspect.replace(aspect) != Some(aspect) {
            self.cancel_job();
            self.fitted = None;
        }
        self.minimum = window_minimum_for_aspect(aspect, monitor);
        !matches!(self.resize, Resize::Restoring { .. } | Resize::Dragging(_))
    }

    pub(super) fn rotated(&mut self, aspect: f64, monitor: Size, allocation: Allocation) {
        if self.prepare_fit(aspect, monitor) {
            self.snap(allocation);
        }
    }

    /// A hint has no effect after the initial allocation. A confirmed video
    /// takes its shape immediately, unless a restore or drag owns the size.
    pub(super) fn video(
        &mut self,
        video: VideoSize,
        allocation: Allocation,
        monitor: Size,
    ) -> Option<Size> {
        let (aspect, height) = match video {
            VideoSize::Hint { aspect, height } => {
                return (allocation == Allocation::Unallocated)
                    .then(|| startup_video_size(aspect, height, monitor));
            }
            VideoSize::Decoded { aspect, height } => (aspect, height),
        };
        if !self.prepare_fit(aspect, monitor) || self.waiting().is_some() {
            return None;
        }
        match allocation {
            Allocation::Constrained => None,
            Allocation::Unallocated => Some(startup_video_size(aspect, height, monitor)),
            Allocation::Floating(size) => {
                self.cancel_job();
                self.correction(size, aspect)
            }
        }
    }

    pub(super) fn begin_drag(
        &mut self,
        allocation: Allocation,
        x: f64,
        y: f64,
    ) -> Option<ResizeEdge> {
        let Allocation::Floating((width, height)) = allocation else {
            return None;
        };
        self.aspect?;
        let near_right = x >= f64::from(width - 10) && y >= 10.0 && y <= f64::from(height - 10);
        let near_bottom = y >= f64::from(height - 10) && x >= 10.0 && x <= f64::from(width - 10);
        let corner = x >= f64::from(width - 12) && y >= f64::from(height - 12);
        let edge = if corner {
            ResizeEdge::Corner
        } else if near_right {
            ResizeEdge::Right
        } else if near_bottom {
            ResizeEdge::Bottom
        } else {
            return None;
        };
        self.resize = Resize::Dragging(ResizeStart {
            width,
            height,
            edge,
        });
        Some(edge)
    }

    pub(super) fn drag(&self, dx: f64, dy: f64) -> Option<Size> {
        let Resize::Dragging(start) = self.resize else {
            return None;
        };
        let aspect = self.aspect?;
        let target = start.target(dx, dy, aspect, self.minimum);
        Some(clamp_to_bounds(aspect, target, self.bounds))
    }

    pub(super) fn end_drag(&mut self) {
        if matches!(self.resize, Resize::Dragging(_)) {
            self.resize = Resize::Idle;
        }
    }

    pub(super) fn waiting(&self) -> Option<Job> {
        self.job().filter(|job| job.work == Work::WaitForRelease)
    }

    /// Pointer return and the keyboard/touch fallback finish the same wait.
    /// Re-read the allocation here. A newer configure may already have landed.
    pub(super) fn finish(&mut self, job: Job, allocation: Allocation) {
        if self.job() == Some(job) {
            self.resize = Resize::Idle;
            if job.work == Work::WaitForRelease {
                self.snap(allocation);
            }
        }
    }

    pub(super) fn frame(&self, job: Job, progress: f64) -> Option<Size> {
        let Work::Snap { from, to } = job.work else {
            return None;
        };
        if self.job() != Some(job) {
            return None;
        }
        let lerp = |a: i32, b: i32| (a as f64 + (b - a) as f64 * progress).round() as i32;
        Some((lerp(from.0, to.0), lerp(from.1, to.1)))
    }

    fn snap(&mut self, allocation: Allocation) {
        if let Allocation::Floating(from) = allocation
            && let Some(aspect) = self.aspect
            && let Some(to) = self.correction(from, aspect)
            && to != from
        {
            self.schedule(Work::Snap { from, to });
        }
    }

    fn correction(&mut self, size: Size, aspect: f64) -> Option<Size> {
        if size_matches_aspect(size, aspect) {
            self.fitted = Some(size);
            return None;
        }
        let target = adjust_size_for_drag(aspect, self.fitted, size, self.minimum);
        Some(clamp_to_bounds(aspect, target, self.bounds))
    }

    pub(super) fn idle(&self) -> bool {
        matches!(self.resize, Resize::Idle)
    }
}
