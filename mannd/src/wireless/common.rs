use std::collections::{HashMap, hash_map::Entry};

use bitflags::bitflags;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use zbus::{
    Connection, ObjectPath, OwnedObjectPath, OwnedVariant, Proxy, Type,
    proxy::{Builder, CacheProperties},
};

use crate::{
    error::ManndError,
    store::{NetworkId, NetworkSummary},
};

pub async fn proxy<'a, P>(
    conn: &Connection,
    service: &'static str,
    path: P,
    iface: &'static str,
) -> Result<Proxy<'a>, ManndError>
where
    P: TryInto<ObjectPath<'a>>,
    P::Error: Into<zbus::Error>,
{
    Ok(Builder::<Proxy<'a>>::new(conn)
        .destination(service)
        .path(path)
        .interface(iface)
        // Ephemeral proxies must not install PropertiesChanged match rules on the bus.
        .cache_properties(CacheProperties::No)
        .build()
        .await?)
}

pub async fn get_all_props(
    conn: &Connection,
    service: &'static str,
    path: &OwnedObjectPath,
    iface: &'static str,
) -> Result<HashMap<String, OwnedVariant>, ManndError> {
    let props = proxy(
        conn,
        service,
        path.as_ref(),
        "org.freedesktop.DBus.Properties",
    )
    .await?;
    Ok(props.call("GetAll", &iface).await?)
}

pub async fn get_prop_from_proxy<T>(proxy: &Proxy<'_>, prop: &str) -> Result<T, ManndError>
where
    T: DeserializeOwned + Type,
{
    proxy.get_property::<T>(prop).await.map_err(|e| {
        ManndError::OperationFailed(format!(
            "Could not read property '{prop}' at {}: {e}",
            proxy.path()
        ))
    })
}

pub(crate) fn merge_summary(by_id: &mut HashMap<NetworkId, NetworkSummary>, info: NetworkSummary) {
    match by_id.entry(info.id.clone()) {
        Entry::Occupied(mut occupied) => {
            let current = occupied.get_mut();
            let flags = current.flags | info.flags;
            let replace = (
                info.flags.contains(NetworkFlags::CONNECTED),
                info.signal_dbm,
                info.freq_mhz,
            ) > (
                current.flags.contains(NetworkFlags::CONNECTED),
                current.signal_dbm,
                current.freq_mhz,
            );
            if replace {
                *current = NetworkSummary { flags, ..info };
            } else {
                current.flags = flags;
            }
        }
        Entry::Vacant(vacant) => {
            vacant.insert(info);
        }
    }
}

bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(transparent)]
    pub struct NetworkFlags: u8 {
        const KNOWN     = 0b0000_0001;
        const CONNECTED = 0b0000_0010;
        const NEARBY    = 0b0000_0100;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::SecurityKind;

    fn summary(
        ssid: &str,
        security: SecurityKind,
        flags: NetworkFlags,
        signal_dbm: Option<i16>,
        freq_mhz: Option<u16>,
    ) -> NetworkSummary {
        NetworkSummary {
            id: NetworkId::new(ssid, security),
            flags,
            signal_dbm,
            seen_bssid: None,
            freq_mhz,
        }
    }

    #[test]
    fn merge_prefers_connected_then_signal_then_frequency() {
        let mut by_id = HashMap::new();
        merge_summary(
            &mut by_id,
            summary(
                "home",
                SecurityKind::Wpa2,
                NetworkFlags::NEARBY,
                Some(-70),
                Some(5180),
            ),
        );
        merge_summary(
            &mut by_id,
            summary(
                "home",
                SecurityKind::Wpa2,
                NetworkFlags::NEARBY,
                Some(-40),
                Some(2412),
            ),
        );
        merge_summary(
            &mut by_id,
            summary(
                "home",
                SecurityKind::Open,
                NetworkFlags::NEARBY,
                Some(-90),
                None,
            ),
        );
        assert_eq!(by_id.len(), 2);

        let id = NetworkId::new("home", SecurityKind::Wpa2);
        assert_eq!(by_id[&id].signal_dbm, Some(-40));
        assert_eq!(by_id[&id].freq_mhz, Some(2412));

        // Equal signal tie-breaks on higher frequency.
        merge_summary(
            &mut by_id,
            summary(
                "home",
                SecurityKind::Wpa2,
                NetworkFlags::NEARBY,
                Some(-40),
                Some(5240),
            ),
        );
        assert_eq!(by_id[&id].freq_mhz, Some(5240));

        // Known out-of-range row merges flags without overwriting signal.
        merge_summary(
            &mut by_id,
            summary("home", SecurityKind::Wpa2, NetworkFlags::KNOWN, None, None),
        );
        assert!(
            by_id[&id]
                .flags
                .contains(NetworkFlags::KNOWN | NetworkFlags::NEARBY)
        );
        assert_eq!(by_id[&id].signal_dbm, Some(-40));

        // Connected beats stronger non-connected AP.
        merge_summary(
            &mut by_id,
            summary(
                "home",
                SecurityKind::Wpa2,
                NetworkFlags::CONNECTED | NetworkFlags::NEARBY,
                Some(-65),
                Some(5180),
            ),
        );
        assert!(by_id[&id].flags.contains(NetworkFlags::CONNECTED));
        assert_eq!(by_id[&id].signal_dbm, Some(-65));
    }
}
