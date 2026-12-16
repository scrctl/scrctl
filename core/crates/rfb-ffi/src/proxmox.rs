use super::{SessionFailure, SpiceViewerFile, spice};
use spice_engine::proxmox;
use std::sync::Arc;

#[derive(uniffi::Object)]
pub struct ProxmoxClient(pub(crate) proxmox::Client);

#[derive(uniffi::Record)]
pub struct ProxmoxMachine {
    pub vm_id: u32,
    pub name: String,
    pub running: bool,
    pub node: String,
}

#[uniffi::export(async_runtime = "tokio")]
pub async fn proxmox_certificate(host: String, port: u16) -> Result<String, SessionFailure> {
    proxmox::certificate(&host, port)
        .await
        .map_err(spice::failure)
}

#[uniffi::export(async_runtime = "tokio")]
pub async fn proxmox_login(
    host: String,
    port: u16,
    username: String,
    password: String,
    fingerprint: Option<String>,
) -> Result<Arc<ProxmoxClient>, SessionFailure> {
    let client = proxmox::Client::login(&host, port, &username, password, fingerprint)
        .await
        .map_err(spice::failure)?;
    Ok(Arc::new(ProxmoxClient(client)))
}

#[uniffi::export(async_runtime = "tokio")]
impl ProxmoxClient {
    pub async fn machines(&self) -> Result<Vec<ProxmoxMachine>, SessionFailure> {
        Ok(self
            .0
            .machines()
            .await
            .map_err(spice::failure)?
            .into_iter()
            .map(|m| ProxmoxMachine {
                vm_id: m.vm_id,
                name: m.name,
                running: m.running,
                node: m.node,
            })
            .collect())
    }
    pub async fn open_console(&self, vm_id: u32) -> Result<Arc<SpiceViewerFile>, SessionFailure> {
        Ok(Arc::new(SpiceViewerFile(
            self.0.open_console(vm_id).await.map_err(spice::failure)?,
        )))
    }
}
