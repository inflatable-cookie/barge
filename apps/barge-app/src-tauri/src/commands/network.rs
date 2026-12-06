//! Network commands: gateway status, install state, routes and service forwards.

use std::path::Path;

use crate::network::{read_snapshot, NetworkSnapshot};

#[tauri::command]
pub async fn network_status() -> Result<NetworkSnapshot, String> {
    let paths = barge_gateway::Paths::production().map_err(|error| error.to_string())?;
    Ok(read_snapshot(&paths, Path::new("/")).await)
}
