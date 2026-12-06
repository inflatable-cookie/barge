//! Work commands: active remote runs, service runs, and container leases.

use std::collections::HashMap;

use crate::work::{
    read_local, read_services, release_container, renew_service, stop_service, WorkSnapshot,
};

#[tauri::command]
pub async fn work_status() -> Result<WorkSnapshot, String> {
    let urls = match barge_gateway::Paths::production() {
        Ok(paths) => crate::network::service_urls(&paths.control).await,
        Err(_) => HashMap::new(),
    };
    super::blocking(move || {
        let account = barge::Barge::open_read_only().map_err(|error| error.to_string())?;
        let (runs, holds, containers) = read_local(&account).map_err(|error| error.to_string())?;
        let (services, service_errors) = match barge_machine::Registry::discover() {
            Ok(registry) => read_services(&registry, &urls)?,
            Err(_) => (Vec::new(), Vec::new()),
        };
        Ok(WorkSnapshot {
            runs,
            holds,
            services,
            service_errors,
            containers,
        })
    })
    .await
}

#[tauri::command]
pub async fn work_service_stop(machine: String, id: String) -> Result<(), String> {
    super::blocking(move || {
        let registry = barge_machine::Registry::discover().map_err(|error| error.to_string())?;
        stop_service(&registry, &machine, &id)
    })
    .await
}

#[tauri::command]
pub async fn work_service_renew(machine: String, id: String) -> Result<(), String> {
    super::blocking(move || {
        let registry = barge_machine::Registry::discover().map_err(|error| error.to_string())?;
        renew_service(&registry, &machine, &id)
    })
    .await
}

#[tauri::command]
pub async fn work_container_release(id: String) -> Result<(), String> {
    super::blocking(move || {
        let account = barge::Barge::open().map_err(|error| error.to_string())?;
        release_container(&account, &id)
    })
    .await
}
