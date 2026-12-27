//! The D-Bus object and its lifetime. Both interfaces are exported together.
//! Dropping a partially registered service also unregisters its first interface.

use std::{collections::HashMap, rc::Rc};

use gio::prelude::*;

use super::{Desktop, PlayerView, Refresh};
use crate::{
    app_info::{APP_ID, APP_NAME},
    window::{Window, WindowEvent, WindowWatch},
};

const OBJECT_PATH: &str = "/org/mpris/MediaPlayer2";
const ROOT_IFACE: &str = "org.mpris.MediaPlayer2";
const PLAYER_IFACE: &str = "org.mpris.MediaPlayer2.Player";
const UNSUPPORTED: &str = "This player does not support desktop track navigation or opening URIs";

const XML: &str = r#"
<node>
  <interface name="org.mpris.MediaPlayer2">
    <method name="Raise"/>
    <method name="Quit"/>
    <property name="CanQuit" type="b" access="read"/>
    <property name="CanSetFullscreen" type="b" access="read"/>
    <property name="Fullscreen" type="b" access="readwrite"/>
    <property name="CanRaise" type="b" access="read"/>
    <property name="HasTrackList" type="b" access="read"/>
    <property name="Identity" type="s" access="read"/>
    <property name="DesktopEntry" type="s" access="read"/>
    <property name="SupportedUriSchemes" type="as" access="read"/>
    <property name="SupportedMimeTypes" type="as" access="read"/>
  </interface>
  <interface name="org.mpris.MediaPlayer2.Player">
    <method name="Next"/>
    <method name="Previous"/>
    <method name="Pause"/>
    <method name="PlayPause"/>
    <method name="Stop"/>
    <method name="Play"/>
    <method name="Seek"><arg name="Offset" type="x" direction="in"/></method>
    <method name="SetPosition"><arg name="TrackId" type="o" direction="in"/><arg name="Position" type="x" direction="in"/></method>
    <method name="OpenUri"><arg name="Uri" type="s" direction="in"/></method>
    <signal name="Seeked"><arg name="Position" type="x"/></signal>
    <property name="PlaybackStatus" type="s" access="read"/>
    <property name="LoopStatus" type="s" access="readwrite"/>
    <property name="Rate" type="d" access="readwrite"/>
    <property name="Shuffle" type="b" access="readwrite"/>
    <property name="Metadata" type="a{sv}" access="read"/>
    <property name="Position" type="x" access="read"/>
    <property name="Volume" type="d" access="readwrite"/>
    <property name="MinimumRate" type="d" access="read"/>
    <property name="MaximumRate" type="d" access="read"/>
    <property name="CanGoNext" type="b" access="read"/>
    <property name="CanGoPrevious" type="b" access="read"/>
    <property name="CanPlay" type="b" access="read"/>
    <property name="CanPause" type="b" access="read"/>
    <property name="CanSeek" type="b" access="read"/>
    <property name="CanControl" type="b" access="read"/>
  </interface>
</node>
"#;

/// Own the registrations separately from the controller their callbacks use.
pub(crate) struct Mpris {
    desktop: Rc<Desktop>,
    _windows: Rc<WindowWatch>,
    owner: Option<gio::OwnerId>,
    registrations: Vec<gio::RegistrationId>,
}

impl Mpris {
    pub(crate) fn new(app: &adw::Application) -> Result<Self, glib::Error> {
        let connection = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE)?;
        let desktop = Desktop::new(app, connection);
        let windows = WindowWatch::new(app, {
            let desktop = desktop.clone();
            move |event| desktop.window_event(event)
        });
        // Name loss on bus disconnect supplies a null connection. Only
        // bus_own_name accepts that in this version of the GIO bindings.
        let owner = gio::bus_own_name(
            gio::BusType::Session,
            &format!("{ROOT_IFACE}.{APP_ID}"),
            gio::BusNameOwnerFlags::NONE,
            |_, _| {},
            |_, _| {},
            |_, _| {},
        );
        let mut service = Self {
            desktop,
            _windows: windows,
            owner: Some(owner),
            registrations: Vec::new(),
        };
        service.register_interfaces()?;
        service.desktop.window_event(WindowEvent::WindowsChanged);
        Ok(service)
    }

    fn register_interfaces(&mut self) -> Result<(), glib::Error> {
        let node = gio::DBusNodeInfo::for_xml(XML)?;
        for interface in [ROOT_IFACE, PLAYER_IFACE] {
            let info = node
                .lookup_interface(interface)
                .expect("MPRIS interface missing");
            let call = Rc::downgrade(&self.desktop);
            let get = call.clone();
            let set = call.clone();
            let registration = self
                .desktop
                .connection
                .register_object(OBJECT_PATH, &info)
                .method_call(move |_, _, _, iface, method, parameters, invocation| {
                    if iface == Some(interface)
                        && let Some(desktop) = call.upgrade()
                    {
                        if interface == ROOT_IFACE {
                            desktop.root_method(method);
                        } else if matches!(method, "Next" | "Previous" | "OpenUri") {
                            invocation.return_dbus_error(
                                "org.freedesktop.DBus.Error.NotSupported",
                                UNSUPPORTED,
                            );
                            return;
                        } else {
                            desktop.handle_player_method(method, &parameters);
                        }
                    }
                    invocation.return_value(None);
                })
                .property(move |_, _, _, _, name| {
                    let Some(desktop) = get.upgrade() else {
                        return false.to_variant();
                    };
                    if interface == ROOT_IFACE {
                        root_property(name, desktop.fullscreen.get())
                    } else {
                        desktop.player_property(name)
                    }
                })
                .set_property(move |_, _, _, _, name, value| {
                    if interface == ROOT_IFACE {
                        name == "Fullscreen"
                    } else {
                        set.upgrade()
                            .is_some_and(|desktop| desktop.set_player_property(name, &value))
                    }
                })
                .build()?;
            self.registrations.push(registration);
        }
        Ok(())
    }

    /// The last close can end the main loop before our idle runs. Drain
    /// pending properties with NoTrack before releasing the name.
    pub(crate) fn finish(self) {
        self.desktop.updates.borrow_mut().request(Refresh::Window);
        self.desktop.publish(PlayerView::capture(None));
    }
}

impl Drop for Mpris {
    fn drop(&mut self) {
        for registration in self.registrations.drain(..) {
            let _ = self.desktop.connection.unregister_object(registration);
        }
        if let Some(owner) = self.owner.take() {
            gio::bus_unown_name(owner);
        }
    }
}

impl Desktop {
    fn root_method(&self, method: &str) {
        match method {
            "Raise" => {
                if let Some(window) = Window::active(&self.app) {
                    window.present_window();
                }
            }
            "Quit" => self.app.activate_action("quit", None),
            _ => {}
        }
    }

    pub(super) fn announce_fullscreen(&self, fullscreen: bool) {
        self.properties_changed(
            ROOT_IFACE,
            HashMap::from([("Fullscreen".into(), fullscreen.to_variant())]),
        );
    }

    pub(super) fn announce_player(&self, changed: HashMap<String, glib::Variant>) {
        self.properties_changed(PLAYER_IFACE, changed);
    }

    fn properties_changed(&self, interface: &str, changed: HashMap<String, glib::Variant>) {
        let body = property_signal(interface, changed);
        let _ = self.connection.emit_signal(
            None,
            OBJECT_PATH,
            "org.freedesktop.DBus.Properties",
            "PropertiesChanged",
            Some(&body),
        );
    }

    pub(super) fn announce_seeked(&self, position_us: i64) {
        let _ = self.connection.emit_signal(
            None,
            OBJECT_PATH,
            PLAYER_IFACE,
            "Seeked",
            Some(&(position_us,).to_variant()),
        );
    }
}

fn root_property(name: &str, fullscreen: bool) -> glib::Variant {
    match name {
        "CanQuit" | "CanRaise" => true.to_variant(),
        "Fullscreen" => fullscreen.to_variant(),
        "CanSetFullscreen" | "HasTrackList" => false.to_variant(),
        "Identity" => APP_NAME.to_variant(),
        "DesktopEntry" => APP_ID.to_variant(),
        "SupportedUriSchemes" => Vec::<String>::new().to_variant(),
        "SupportedMimeTypes" => Vec::<String>::new().to_variant(),
        _ => false.to_variant(),
    }
}

fn property_signal(interface: &str, changed: HashMap<String, glib::Variant>) -> glib::Variant {
    (interface, changed, Vec::<String>::new()).to_variant()
}
