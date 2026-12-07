//! The CLI's one output channel: the JSON document envelope and the error
//! document, both shaped exactly as `docs/knowledge/contracts/consumption.md`
//! says.

use std::io::Write;

use barge::{
    BindingRecord, Error, ErrorKind, Layout, MaintainRun, Result, ScratchDefaults, VolumeSpec,
    VolumeStatus, DEFAULT_SCRATCH_TTL,
};
use serde_json::{json, Value};

/// A stored record in its documented shape: the fields this build understands.
///
/// The file keeps the fields it does not ([`barge::Extra`]), so a consumer's own
/// data never leaks into a documented output document. A layout's unknown class
/// entries do stay: the documented shape allows any class name.
pub(crate) fn documented_volume(mut spec: VolumeSpec) -> Value {
    spec.extra.clear();
    if let Some(ram) = &mut spec.ram {
        ram.extra.clear();
    }
    json!(spec)
}

/// A volume, its state and its areas in the documented shape.
pub(crate) fn documented_status(mut status: VolumeStatus) -> Value {
    status.spec.extra.clear();
    if let Some(ram) = &mut status.spec.ram {
        ram.extra.clear();
    }
    json!(status)
}

/// A layout in the documented shape.
pub(crate) fn documented_layout(mut layout: Layout) -> Value {
    layout.extra.clear();
    for placement in layout.classes.values_mut() {
        placement.extra.clear();
    }
    json!(layout)
}

/// A binding record in the documented shape.
pub(crate) fn documented_binding(mut record: BindingRecord) -> Value {
    record.extra.clear();
    record.applied.extra.clear();
    json!(record)
}

/// Account scratch defaults in their documented output shape (unknown fields omitted).
pub(crate) fn documented_scratch_defaults(defaults: Option<ScratchDefaults>) -> Value {
    match defaults {
        Some(mut defaults) => {
            defaults.extra.clear();
            let mut map = serde_json::Map::new();
            map.insert("configured".to_string(), json!(true));
            if let Some(volume) = defaults.volume {
                map.insert("volume".to_string(), json!(volume));
            }
            if let Some(fallback) = defaults.fallback {
                map.insert("fallback".to_string(), json!(fallback));
            }
            map.insert(
                "ttl_s".to_string(),
                json!(defaults.ttl_s.unwrap_or(DEFAULT_SCRATCH_TTL.as_secs())),
            );
            Value::Object(map)
        }
        None => json!({
            "configured": false,
            "ttl_s": DEFAULT_SCRATCH_TTL.as_secs(),
        }),
    }
}

/// A recorded maintenance run in the documented shape.
pub(crate) fn documented_maintain_run(mut run: MaintainRun) -> Value {
    run.extra.clear();
    json!(run)
}

/// Print one success document: `{"schema": ..., "data": {...}}` on stdout.
pub(crate) fn document(schema: &str, fields: Vec<(&str, Value)>) -> Result<()> {
    write_document(std::io::stdout().lock(), schema, fields)
}

pub(crate) fn write_document(
    mut writer: impl Write,
    schema: &str,
    fields: Vec<(&str, Value)>,
) -> Result<()> {
    let mut data = serde_json::Map::new();
    for (name, value) in fields {
        data.insert(name.to_string(), value);
    }
    let document = json!({ "schema": schema, "data": Value::Object(data) });
    writeln!(writer, "{document}")
        .map_err(|source| Error::new(ErrorKind::Io, format!("cannot write to stdout: {source}")))?;
    Ok(())
}

/// Print one error document on stderr, in JSON or in the human summary.
pub(crate) fn report_error(error: &Error, json: bool) {
    let mut stderr = std::io::stderr().lock();
    if json {
        let document = json!({
            "schema": "barge.error/1",
            "error": { "kind": error.kind().as_str(), "message": error.message() },
        });
        let _ = writeln!(stderr, "{document}");
    } else {
        let _ = writeln!(stderr, "barge: {}", error.message());
    }
}
