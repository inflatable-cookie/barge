//! D-Bus subscriptions used by the Linux presence event loop.

use std::collections::HashMap;

use futures_lite::future::block_on;
use zbus::wire::OwnedVariant;
use zbus::{Connection, MatchRule, Message, MessageStream};

use crate::{Error, Result};

const DBUS: &str = "org.freedesktop.DBus";
pub(super) const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

pub(super) fn signal<'a>(
    sender: &'a str,
    interface: &'a str,
    member: &'a str,
) -> zbus::Result<MatchRule<'a>> {
    MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(sender)
        .interface(interface)
        .member(member)
        .build()
}

pub(super) fn owner(name: &str) -> zbus::Result<MatchRule<'_>> {
    MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(DBUS)
        .interface(DBUS)
        .member("NameOwnerChanged")
        .add_arg(name)
        .build()
}

pub(super) fn subscribe(
    conn: &Connection,
    rules: impl IntoIterator<Item = zbus::Result<MatchRule<'static>>>,
) -> Result<MessageStream> {
    // Start receiving before registration and the initial state queries, so
    // changes during startup also reach the monitor.
    let stream = MessageStream::from(conn);
    block_on(async {
        let proxy = zbus::fdo::DBusProxy::new(conn).await?;
        for rule in rules {
            proxy.add_match_rule(rule?).await?;
        }
        Ok::<(), zbus::Error>(())
    })
    .map_err(|e| Error::new(format!("cannot subscribe to presence D-Bus signals: {e}")))?;
    Ok(stream)
}

pub(super) fn name_owner(
    conn: &Connection,
    name: &'static str,
) -> Option<zbus::names::OwnedUniqueName> {
    block_on(async {
        let proxy = zbus::fdo::DBusProxy::new(conn).await.ok()?;
        proxy.get_name_owner(name.try_into().ok()?).await.ok()
    })
}

pub(super) fn signal_name<'a>(header: &'a zbus::message::Header<'_>) -> Option<(&'a str, &'a str)> {
    (header.message_type() == zbus::message::Type::Signal)
        .then_some((header.interface()?.as_str(), header.member()?.as_str()))
}

pub(super) fn owner_changed(message: &Message) -> Option<(String, String)> {
    let header = message.header();
    if signal_name(&header)? != (DBUS, "NameOwnerChanged") || header.sender()?.as_str() != DBUS {
        return None;
    }
    let (name, _, new): (String, String, String) = message.body().deserialize().ok()?;
    Some((name, new))
}

pub(super) struct PropertyChange {
    pub interface: String,
    changed: HashMap<String, OwnedVariant>,
    invalidated: Vec<String>,
}

impl PropertyChange {
    pub(super) fn from_message(message: &Message) -> Option<Self> {
        let (interface, changed, invalidated) = message.body().deserialize().ok()?;
        Some(Self {
            interface,
            changed,
            invalidated,
        })
    }

    pub(super) fn includes(&self, name: &str) -> bool {
        self.changed.contains_key(name) || self.invalidated.iter().any(|key| key == name)
    }
}
