//! A menu target, its GIO parameter and the callback all use the same T.
//! An accepted track choice is reflected immediately. Other requests take
//! their state, if any, only from later player feedback.

use super::{Binding, Handler, SUBTITLES_OFF};
use gio::prelude::*;

#[derive(Clone)]
enum Activation<T> {
    Choose(fn(&dyn Handler, T) -> bool),
    Request(fn(&dyn Handler, T)),
}

#[derive(Clone)]
pub(crate) struct Target<T> {
    detailed: &'static str,
    action: gio::SimpleAction,
    activation: Activation<T>,
}

impl Binding {
    pub(super) fn choice<T: FromVariant + ToVariant>(
        self,
        initial: T,
        accept: fn(&dyn Handler, T) -> bool,
    ) -> Target<T> {
        Target::new(self, Some(initial), Activation::Choose(accept))
    }

    pub(super) fn request<T: FromVariant + ToVariant>(
        self,
        initial: Option<T>,
        request: fn(&dyn Handler, T),
    ) -> Target<T> {
        Target::new(self, initial, Activation::Request(request))
    }
}

impl<T: FromVariant + ToVariant> Target<T> {
    fn new(binding: Binding, initial: Option<T>, activation: Activation<T>) -> Self {
        let parameter = T::static_variant_type();
        let state = initial.map(|value| value.to_variant());
        Self {
            detailed: binding.detailed,
            action: binding.action(Some(&parameter), state),
            activation,
        }
    }

    pub(crate) fn item(&self, label: &str, value: &T) -> gio::MenuItem {
        let item = gio::MenuItem::new(Some(label), None);
        item.set_action_and_target_value(Some(self.detailed), Some(&value.to_variant()));
        item
    }

    pub(super) fn install<H: Handler>(
        &self,
        map: &impl IsA<gio::ActionMap>,
        owner: impl Fn() -> Option<H> + 'static,
    ) where
        T: Clone + 'static,
    {
        let activation = self.activation.clone();
        self.action.connect_activate(move |action, parameter| {
            let (Some(owner), Some(parameter)) = (owner(), parameter) else {
                return;
            };
            let Some(value) = parameter.get::<T>() else {
                return;
            };
            match activation {
                Activation::Choose(choose) => {
                    if choose(&owner, value) {
                        action.set_state(parameter);
                    }
                }
                Activation::Request(send) => send(&owner, value),
            }
        });
        map.add_action(&self.action);
    }

    pub(super) fn set(&self, value: &T) {
        self.action.set_state(&value.to_variant());
    }
}

impl Target<u16> {
    /// Keep the label even for a track the public action cannot address.
    /// Truncation could select a different track or turn subtitles off.
    pub(crate) fn subtitle_item(&self, label: &str, index: usize) -> gio::MenuItem {
        match u16::try_from(index) {
            Ok(index) if index != SUBTITLES_OFF => self.item(label, &index),
            _ => gio::MenuItem::new(Some(label), None),
        }
    }
}
