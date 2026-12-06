//! Fields this build does not know, in the operator and state files it shares.
//!
//! A consumer pinned to an older Barge reads the same `volumes.json`,
//! `layout.json`, area records, `bindings.json` and lease files that a newer
//! Barge writes. A field the older reader does not know must not break it, and a
//! write by that older reader must not drop what a newer writer stored. Every
//! shared record therefore reads leniently and keeps the fields it did not
//! understand, so the next write carries them again.
//!
//! Strict parsing is kept only where strictness is a safety property: the
//! reviewed move and bind plans, which are applied exactly as reviewed, and the
//! owner-only credential files. `docs/knowledge/contracts/consumption.md` owns
//! the list and the reason for each.

use std::collections::BTreeMap;

/// Unknown fields of a stored record, kept verbatim so a write puts them back.
///
/// A record carries this as
/// `#[serde(default, flatten, skip_serializing_if = "crate::extra::is_empty")]`,
/// so an empty map adds nothing to the document and a future field survives a
/// read and a write by this build.
pub type Extra = BTreeMap<String, serde_json::Value>;

/// Whether a record kept no unknown field, so nothing needs writing.
pub(crate) fn is_empty(extra: &Extra) -> bool {
    extra.is_empty()
}

/// Read one field of a kept unknown record as a string, for a rule that has to
/// look at a field a later writer added without understanding the rest of it.
pub(crate) fn string_field<'a>(value: &'a serde_json::Value, name: &str) -> Option<&'a str> {
    value.get(name).and_then(serde_json::Value::as_str)
}
