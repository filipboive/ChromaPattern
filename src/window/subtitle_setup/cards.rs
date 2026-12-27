//! A scrolling list with a card for every index. Hides which cards exist and
//! how the page stays in place while they come and go.

use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    ops::Range,
    rc::Rc,
    time::{Duration, Instant},
};

use adw::prelude::*;

// Cards built before the dialog has a size. They fill it at its full height.
const INITIAL_CARDS: usize = 5;
// Cards built ahead of scrolling, and how far away a card is taken down again.
const CARDS_AHEAD: usize = 4;
const CARDS_KEPT: usize = 8;
const CARDS_REMOVED_AT_ONCE: usize = 8;
// GTK moves the page to a new focus in steps and stops if anything else sets
// the scroll value. Changes that need to set it wait for this long a pause.
const SCROLL_PAUSE: Duration = Duration::from_millis(150);
/// How often to scroll to a distant focus that stays out of view.
const FOCUS_SCROLLS: u8 = 20;
// Only until the first card has been measured.
const CARD_HEIGHT_GUESS: i32 = 112;

/// Builds the card for an index, or nothing once its owner is gone.
type BuildCard<C> = Box<dyn Fn(usize) -> Option<(gtk::Widget, C)>>;

pub(super) struct Cards<C> {
    // A card costs about a millisecond to build, so a long series only has
    // those near the visible part. Every index keeps a holder of the same
    // height, which lets the cards scroll with the rest of the page. A list
    // view would bind about 200 cards however few fit.
    holders: Vec<adw::Bin>,
    cards: RefCell<BTreeMap<usize, Rc<C>>>,
    plain_card: Cell<(i32, i32)>,
    cards_pending: Cell<bool>,
    keeping_place: Cell<bool>,
    scrolled_at: Cell<Instant>,
    focus_scrolls_left: Cell<u8>,
    scroller: gtk::ScrolledWindow,
    body: gtk::Box,
    build: BuildCard<C>,
    alive: Cell<bool>,
}

/// Which cards are needed around the visible part of the page.
struct NeededCards {
    count: usize,
    visible: Range<usize>,
    focused: Option<usize>,
}

impl NeededCards {
    /// Tab has to find the next card in either direction, including from a
    /// focused card that was scrolled away and from the controls around the list.
    fn within(&self, margin: usize) -> impl Iterator<Item = usize> {
        let near = |from: usize, to: usize, margin: usize| {
            from.saturating_sub(margin)..(to + margin).min(self.count)
        };
        near(self.visible.start, self.visible.end, margin)
            .chain(self.focused.map_or(0..0, |index| near(index, index + 1, 1)))
            .chain([0, self.count - 1])
    }
}

impl<C: 'static> Cards<C> {
    /// Fill `list`, which is inside `body`, the page of `scroller`. There has
    /// to be at least one card. None is built before `start`.
    pub(super) fn new(
        scroller: gtk::ScrolledWindow,
        body: gtk::Box,
        list: &gtk::Box,
        count: usize,
        build: impl Fn(usize) -> Option<(gtk::Widget, C)> + 'static,
    ) -> Rc<Self> {
        let holders = (0..count)
            .map(|_| {
                let holder = adw::Bin::new();
                holder.set_size_request(-1, CARD_HEIGHT_GUESS);
                list.append(&holder);
                holder
            })
            .collect();
        Rc::new(Self {
            holders,
            cards: RefCell::default(),
            plain_card: Cell::default(),
            cards_pending: Cell::new(false),
            keeping_place: Cell::new(false),
            scrolled_at: Cell::new(Instant::now()),
            focus_scrolls_left: Cell::new(0),
            scroller,
            body,
            build: Box::new(build),
            alive: Cell::new(true),
        })
    }

    pub(super) fn start(self: &Rc<Self>) {
        let adjustment = self.scroller.vadjustment();
        let weak = Rc::downgrade(self);
        adjustment.connect_value_changed(move |_| {
            if let Some(list) = weak.upgrade() {
                list.show(None);
            }
        });
        // This one is emitted during layout, too late to change the page.
        let weak = Rc::downgrade(self);
        adjustment.connect_changed(move |_| {
            if let Some(list) = weak.upgrade() {
                list.tend_later();
            }
        });
        self.show(None);
    }

    /// The cards that exist now. They can be gone after the next scroll.
    pub(super) fn built(&self) -> BTreeMap<usize, Rc<C>> {
        self.cards.borrow().clone()
    }

    /// Leave the page as it is from now on.
    pub(super) fn stop(&self) {
        self.alive.set(false);
    }

    /// Build what this frame will show and the neighbours of a card that is
    /// getting focus. Leave the cards around them for later.
    fn show(self: &Rc<Self>, focused: Option<usize>) {
        if !self.alive.get() || self.keeping_place.get() {
            return;
        }
        self.scrolled_at.set(Instant::now());
        let mut needed = self.needed_cards();
        if let Some(index) = focused {
            needed.focused = focused;
            if !needed.visible.contains(&index) {
                self.focus_scrolls_left.set(FOCUS_SCROLLS);
            }
        }
        for index in needed.within(0) {
            if !self.cards.borrow().contains_key(&index) {
                self.add_card(index);
            }
        }
        self.tend_later();
    }

    fn tend_later(self: &Rc<Self>) {
        if self.cards_pending.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        // One card at a time leaves room for video frames and input.
        glib::timeout_add_local(Duration::from_millis(10), move || {
            let Some(list) = weak.upgrade().filter(|list| list.alive.get()) else {
                return glib::ControlFlow::Break;
            };
            let more = list.tend();
            list.cards_pending.set(more);
            if more {
                glib::ControlFlow::Continue
            } else {
                glib::ControlFlow::Break
            }
        });
    }

    fn tend(self: &Rc<Self>) -> bool {
        let paused = self.scrolled_at.get().elapsed() >= SCROLL_PAUSE;
        let needed = self.needed_cards();
        if paused {
            self.update_holder_heights(&needed);
            // Adding a card above would set the scroll value and stop this.
            if self.reveal_focus(&needed) {
                return true;
            }
        }
        // Fast scrolling builds a few cards per frame, so removal has to keep up.
        let unneeded: Vec<_> = self
            .cards
            .borrow()
            .keys()
            .copied()
            .filter(|&index| !needed.within(CARDS_KEPT).any(|kept| kept == index))
            .take(CARDS_REMOVED_AT_ONCE)
            .collect();
        for &index in &unneeded {
            self.remove_card(index);
        }
        let above = |index| index < needed.visible.start;
        let missing = needed
            .within(CARDS_AHEAD)
            .find(|&index| (paused || !above(index)) && !self.cards.borrow().contains_key(&index));
        if let Some(index) = missing {
            let holder = &self.holders[index];
            let before = holder.height();
            self.add_card(index);
            if above(index) {
                let (height, ..) = holder.measure(gtk::Orientation::Vertical, holder.width());
                self.shift_page(height - before);
            }
            return true;
        }
        !unneeded.is_empty() || !paused
    }

    fn needed_cards(&self) -> NeededCards {
        let focus = self.body.root().and_then(|root| root.focus());
        NeededCards {
            count: self.holders.len(),
            visible: self.visible_holders(),
            focused: focus.and_then(|focus| {
                self.cards
                    .borrow()
                    .keys()
                    .copied()
                    .find(|&index| focus.is_ancestor(&self.holders[index]))
            }),
        }
    }

    fn visible_holders(&self) -> Range<usize> {
        if self.holders[0].width() == 0 {
            return 0..INITIAL_CARDS.min(self.holders.len());
        }
        // The page moves to a new scroll value later in the frame, so compare
        // positions within it.
        let adjustment = self.scroller.vadjustment();
        let top = adjustment.value() - f64::from(self.body.margin_top());
        let bottom = top + adjustment.page_size();
        let y = |holder: &adw::Bin| {
            holder
                .compute_bounds(&self.body)
                .map_or(0.0, |bounds| f64::from(bounds.y()))
        };
        let start = self
            .holders
            .partition_point(|holder| y(holder) + f64::from(holder.height()) <= top);
        let end = self.holders.partition_point(|holder| y(holder) < bottom);
        start..end.max(start)
    }

    /// Keep what is on screen in place when cards above it change height.
    fn shift_page(&self, by: i32) {
        if by != 0 {
            let adjustment = self.scroller.vadjustment();
            self.keeping_place.set(true);
            adjustment.set_upper(adjustment.upper() + f64::from(by));
            adjustment.set_value(adjustment.value() + f64::from(by));
            self.keeping_place.set(false);
        }
    }

    fn add_card(self: &Rc<Self>, index: usize) {
        let Some((widget, card)) = (self.build)(index) else {
            return;
        };
        let focus = gtk::EventControllerFocus::new();
        let weak = Rc::downgrade(self);
        focus.connect_enter(move |_| {
            if let Some(list) = weak.upgrade() {
                list.show(Some(index));
            }
        });
        widget.add_controller(focus);
        self.cards.borrow_mut().insert(index, Rc::new(card));
        self.holders[index].set_child(Some(&widget));
        self.holders[index].set_size_request(-1, -1);
    }

    fn remove_card(&self, index: usize) {
        let holder = &self.holders[index];
        holder.set_size_request(-1, holder.height());
        holder.set_child(gtk::Widget::NONE);
        self.cards.borrow_mut().remove(&index);
    }

    /// A new width or mode can wrap the text of every card, so keep the empty
    /// holders at the height of a plain card.
    fn update_holder_heights(&self, needed: &NeededCards) {
        let cards = self.cards.borrow();
        let width = self.holders[0].width();
        let Some(height) = cards
            .keys()
            .map(|&index| self.holders[index].height())
            .min()
        else {
            return;
        };
        if self.plain_card.replace((width, height)) == (width, height) {
            return;
        }
        let mut above = 0;
        for (index, holder) in self.holders.iter().enumerate() {
            if !cards.contains_key(&index) && holder.height() != height {
                holder.set_size_request(-1, height);
                if index < needed.visible.start {
                    above += height - holder.height();
                }
            }
        }
        drop(cards);
        self.shift_page(above);
    }

    /// Cards built on the way to a distant focus are often taller than their
    /// holders, so the page can stop short of it. A slow frame also looks like
    /// a pause. Go on until the focus is in view, and tell whether that took
    /// another scroll.
    fn reveal_focus(&self, needed: &NeededCards) -> bool {
        let Some(left) = self.focus_scrolls_left.get().checked_sub(1) else {
            return false;
        };
        let focus = self.body.root().and_then(|root| root.focus());
        let viewport = self.scroller.child().and_downcast::<gtk::Viewport>();
        if needed.focused.is_some()
            && let Some((focus, viewport)) = focus.zip(viewport)
            && !self.in_view(&focus)
        {
            // The scroll starts with the next frame. Until then this is no pause.
            self.scrolled_at.set(Instant::now());
            self.focus_scrolls_left.set(left);
            viewport.scroll_to(&focus, None);
            return true;
        }
        self.focus_scrolls_left.set(0);
        false
    }

    /// As much of the widget as the page can show.
    fn in_view(&self, widget: &gtk::Widget) -> bool {
        let page = self.scroller.height() as f32;
        widget.compute_bounds(&self.scroller).is_some_and(|bounds| {
            let shown = (bounds.y() + bounds.height()).min(page) - bounds.y().max(0.0);
            shown >= bounds.height().min(page) - 1.0
        })
    }
}
