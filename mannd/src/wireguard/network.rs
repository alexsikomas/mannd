//! Order in which `WireGuard` is enabled:
//! Create wg virt interface -> assign vpn ip ->
//! link iface to conf file -> bring iface up ->
//! route the allowed ips through it

use crate::{
    error::ManndError, netlink::NlRouterWrapper, utils::get_index, wireguard::wg_ini::WgConfig,
};
use std::{fmt::Debug, path::Path, process::Command};
use tempfile::NamedTempFile;
use tracing::instrument;

pub const INTERFACE: &str = "wg-mannd";

// Routing table of the tunnel, which doubles as the fwmark of its packets.
// Outside of the kernel's own tables (252-255) and wg-quick's 51820.
const TABLE: u8 = 200;

pub(crate) struct Wireguard {
    handle: NlRouterWrapper,
    index: u32,
}

impl Wireguard {
    pub async fn new() -> Result<Self, ManndError> {
        Ok(Self {
            handle: NlRouterWrapper::connect().await?,
            index: 0,
        })
    }

    pub const fn is_active(&self) -> bool {
        self.index != 0
    }

    async fn recreate(&mut self) -> Result<(), ManndError> {
        // Delete by name so a stale interface from an earlier run is cleared too.
        let _ = self.handle.delete_interface(INTERFACE, 0).await;
        self.handle.start_wireguard_interface(INTERFACE).await?;
        self.index = get_index(INTERFACE)?;
        self.handle.set_interface_state(self.index, false).await?;
        Ok(())
    }

    #[instrument(err, skip(self))]
    pub async fn connect_conf(&mut self, path: &Path) -> Result<(), ManndError> {
        let conf = WgConfig::parse(path)?;
        let addrs = conf.addresses()?;
        let allowed_ips = conf.allowed_ips()?;
        let mtu = conf.mtu()?;

        // Validate and stage the pruned config before touching kernel state.
        let mut pruned = NamedTempFile::new()?;
        conf.write_setconf(&mut pruned, TABLE)?;

        self.recreate().await?;

        self.handle.set_interface_addr(self.index, &addrs).await?;
        if let Some(mtu) = mtu {
            self.handle.set_interface_mtu(self.index, mtu).await?;
        }

        let output = Command::new("wg")
            .args(["setconf", INTERFACE])
            .arg(pruned.path())
            .output()?;
        if !output.status.success() {
            return Err(ManndError::OperationFailed(format!(
                "wg setconf: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }

        self.handle.set_interface_state(self.index, true).await?;
        self.handle
            .route_through_tunnel(self.index, TABLE, &allowed_ips)
            .await?;
        Ok(())
    }

    pub async fn disconnect(&mut self) -> Result<(), ManndError> {
        // Clear rules before the interface so failure cannot leave blackhole rules.
        self.handle.clear_tunnel_rules(TABLE).await?;
        self.handle.delete_interface(INTERFACE, self.index).await?;
        self.index = 0;
        Ok(())
    }
}

impl Debug for Wireguard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Wireguard")
            .field("index", &self.index)
            .finish_non_exhaustive()
    }
}
