//! Order in which wireguard is enabled:
//! Create wg virt interface -> assign vpn ip ->
//! link iface to conf file -> bring iface up ->
//! route the allowed ips through it

use crate::{
    error::ManndError, netlink::NlRouterWrapper, utils::get_index, wireguard::wg_ini::WgConfig,
};
use neli::{consts::socket::NlFamily, router::asynchronous::NlRouter, utils::Groups};
use std::{collections::HashMap, fmt::Debug, path::Path, process::Command};
use tempfile::NamedTempFile;
use tracing::instrument;

pub const INTERFACE: &str = "wg-mannd";

/// Routing table of the tunnel, which doubles as the fwmark of its packets.
/// Outside of the kernel's own tables (252-255) and wg-quick's 51820.
const TABLE: u8 = 200;

pub(crate) struct Wireguard {
    handle: NlRouterWrapper,
    index: u32,
}

impl Wireguard {
    pub async fn new() -> Result<Self, ManndError> {
        let (router, _receiver) = NlRouter::connect(NlFamily::Route, None, Groups::empty()).await?;
        let mut wg = Self {
            handle: NlRouterWrapper::new(router),
            index: 0,
        };
        wg.recreate().await?;
        Ok(wg)
    }

    async fn recreate(&mut self) -> Result<(), ManndError> {
        // by name, as an interface left behind by a previous run has no index
        // we know of, and there is nothing to delete if it doesn't exist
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

        self.recreate().await?;

        self.handle.set_interface_addr(self.index, &addrs).await?;
        if let Some(mtu) = mtu {
            self.handle.set_interface_mtu(self.index, mtu).await?;
        }

        // holds the private key, removed again once it goes out of scope
        let pruned = Self::prune_conf(&conf)?;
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

    pub async fn disconnect(&self) -> Result<(), ManndError> {
        // before the interface, so that a failure can't leave a rule without
        // a tunnel to send the traffic to
        self.handle.clear_tunnel_rules(TABLE).await?;
        self.handle.delete_interface(INTERFACE, self.index).await?;
        Ok(())
    }

    /// `wg` util can't understand full .conf file so needs pruning. The mark
    /// has to be set for the routing rule to let the encrypted packets out
    /// instead of feeding them back into the tunnel.
    fn prune_conf(conf: &WgConfig) -> Result<NamedTempFile, ManndError> {
        let mut filter: HashMap<String, Vec<String>> = HashMap::new();
        filter.insert(
            "Interface".into(),
            vec!["PrivateKey".into(), "ListenPort".into()],
        );
        filter.insert(
            "Peer".into(),
            vec!["PublicKey".into(), "Endpoint".into(), "AllowedIPs".into()],
        );

        // everything else is optional, other than this
        conf.get("Interface", "PrivateKey")?;
        let mut pruned = conf.get_partial(&filter)?;
        pruned
            .sections
            .entry("Interface".into())
            .or_default()
            .insert("FwMark".into(), TABLE.to_string());

        let mut pruned_file = NamedTempFile::new()?;
        pruned.write_to(&mut pruned_file)?;
        Ok(pruned_file)
    }
}

impl Debug for Wireguard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Wireguard")
            .field("index", &self.index)
            .finish_non_exhaustive()
    }
}
