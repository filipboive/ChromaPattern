//! The seek scale in GTK units, video time and logical pixels.
use gtk::prelude::*;

pub(super) const STEPS: f64 = 500.0;

pub(super) fn value(position: u64, duration: u64) -> f64 {
    position as f64 / duration as f64 * STEPS
}

/// A slider command truncates to nanoseconds. A pointer sample rounds.
pub(super) fn target(value: f64, duration: u64) -> u64 {
    (value / STEPS * duration as f64).max(0.0) as u64
}

/// One allocation, including the visible thumb. The thumb's centre travels
/// less than the full width of the range, and the bar is as long as that way.
/// The thumb reaches past its ends. Everything is in the coordinates of the
/// scale, which start inside its padding.
pub(super) struct Track {
    left: f64,
    right: f64,
    center_y: f64,
    hit_radius: f64,
    thumb_start: f64,
    thumb_end: f64,
    first_center: f64,
    travel: f64,
    reversed: bool,
}

/// Between the segments of neighbouring chapters.
const GAP: f64 = 4.0;
/// A chapter with less room than this joins the one before it.
const SHORTEST: f64 = 3.0;

/// The part of the bar for a chapter, without the gaps around it.
#[derive(Debug, PartialEq)]
pub(super) struct Segment {
    pub(super) start_ns: u64,
    pub(super) from: f64,
    pub(super) to: f64,
}

/// The style may draw the thumb larger, but GTK places it by its own width.
pub(super) fn thumb(scale: &gtk::Scale) -> Option<gtk::Widget> {
    let mut child = scale.first_child()?.first_child();
    while let Some(widget) = child {
        if widget.css_name() == "slider" {
            return Some(widget);
        }
        child = widget.next_sibling();
    }
    None
}

impl Track {
    pub(super) fn read(scale: &gtk::Scale) -> Self {
        let rect = scale.range_rect();
        let (start, end) = scale.slider_range();
        Self::new(
            [rect.x(), rect.y(), rect.width(), rect.height()],
            (start, end),
            thumb(scale).map_or(end - start, |thumb| thumb.width()),
            scale.is_flippable() && scale.direction() == gtk::TextDirection::Rtl,
            scale.is_inverted(),
        )
    }

    fn new(
        [x, y, width, height]: [i32; 4],
        (start, end): (i32, i32),
        thumb_width: i32,
        flipped: bool,
        inverted: bool,
    ) -> Self {
        let thumb_width = thumb_width.max(0) as f64;
        Self {
            left: x as f64,
            right: (x + width) as f64,
            center_y: y as f64 + height as f64 * 0.5,
            hit_radius: height as f64 * 0.5 + 14.0,
            thumb_start: start as f64,
            thumb_end: end as f64,
            first_center: x as f64 + thumb_width * 0.5,
            travel: width as f64 - thumb_width,
            reversed: flipped ^ inverted,
        }
    }

    fn orient(&self, fraction: f64) -> f64 {
        if self.reversed {
            1.0 - fraction
        } else {
            fraction
        }
    }

    pub(super) fn hover(&self, x: f64, y: f64, value: f64, duration: u64) -> Option<u64> {
        if duration == 0
            || self.left >= self.right
            || x < self.left
            || x > self.right
            || (y - self.center_y).abs() > self.hit_radius
        {
            return None;
        }
        let fraction = if (self.thumb_start..=self.thumb_end).contains(&x) {
            // The slider value is already in time order, even under RTL.
            value / STEPS
        } else {
            self.orient(((x - self.first_center) / self.travel.max(1.0)).clamp(0.0, 1.0))
        };
        Some((fraction * duration as f64).round() as u64)
    }

    pub(super) fn center_y(&self) -> f64 {
        self.center_y
    }

    /// Where the centre of the thumb is at a place in the video, from 0 to 1.
    pub(super) fn center(&self, fraction: f64) -> f64 {
        self.first_center + self.orient(fraction) * self.travel
    }

    /// The left and the right end of the bar.
    pub(super) fn ends(&self) -> (f64, f64) {
        (self.first_center, self.first_center + self.travel)
    }

    /// From the start of the bar to the centre of the thumb.
    pub(super) fn played(&self, fraction: f64) -> (f64, f64) {
        let thumb = self.center(fraction);
        if self.reversed {
            (thumb, self.first_center + self.travel)
        } else {
            (self.first_center, thumb)
        }
    }

    /// The whole bar in the order of time, divided where chapters start. A
    /// boundary is where the thumb is at that time.
    pub(super) fn segments(
        &self,
        starts: impl IntoIterator<Item = u64>,
        duration: u64,
    ) -> Vec<Segment> {
        let length = self.travel;
        if length <= 0.0 {
            return Vec::new();
        }
        let mut edges = vec![(0, 0.0)];
        for start in starts {
            if start == 0 || start >= duration {
                continue;
            }
            let edge = start as f64 / duration as f64 * length;
            if edge - edges[edges.len() - 1].1 >= SHORTEST && length - edge >= SHORTEST {
                edges.push((start, edge));
            }
        }
        let ends = edges.iter().skip(1).map(|edge| edge.1).chain([length]);
        edges
            .iter()
            .zip(ends)
            .map(|(&(start_ns, begin), end)| {
                // A narrow segment keeps half of its room.
                let inset = ((end - begin) / 4.0).min(GAP / 2.0);
                let begin = if begin > 0.0 { begin + inset } else { begin };
                let end = if end < length { end - inset } else { end };
                let (from, to) = if self.reversed {
                    (
                        self.first_center + length - end,
                        self.first_center + length - begin,
                    )
                } else {
                    (self.first_center + begin, self.first_center + end)
                };
                Segment { start_ns, from, to }
            })
            .collect()
    }
}
