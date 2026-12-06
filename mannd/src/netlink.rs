use neli::consts::nl::{NlType, NlmF};
use neli::consts::rtnl::{
    Arphrd, FrAct, Frattr, Frf, Ifa, Ifla, IflaInfo, RtAddrFamily, RtScope, RtTable, Rta, Rtm, Rtn,
    Rtprot,
};
use neli::consts::socket::NlFamily;
use neli::nl::NlPayload;
use neli::router::asynchronous::NlRouter;
use neli::rtnl::{FibmsgBuilder, IfaddrmsgBuilder, IfinfomsgBuilder, RtattrBuilder, RtmsgBuilder};
use neli::types::RtBuffer;
use neli::utils::Groups;
use neli::{FromBytesWithInput, Size, ToBytes};
use std::{fmt::Debug, net::IpAddr};

use crate::error::ManndError;

const RULE_PRIORITY: u32 = 32000;

macro_rules! rtattrs {
    ($($ty:expr => $val:expr),* $(,)?) => {{
        let mut attrs = RtBuffer::new();
        $(
            attrs.push(
                RtattrBuilder::default()
                    .rta_type($ty)
                    .rta_payload($val)
                    .build()?,
            );
        )*
        attrs
    }};
}

fn octets(ip: IpAddr) -> Vec<u8> {
    match ip {
        IpAddr::V4(v4) => v4.octets().to_vec(),
        IpAddr::V6(v6) => v6.octets().to_vec(),
    }
}

fn family_of(ip: IpAddr) -> RtAddrFamily {
    if ip.is_ipv4() {
        RtAddrFamily::Inet
    } else {
        RtAddrFamily::Inet6
    }
}

fn ifinfo(index: i32) -> IfinfomsgBuilder {
    IfinfomsgBuilder::default()
        .ifi_family(RtAddrFamily::Unspecified)
        .ifi_type(Arphrd::Netrom)
        .ifi_index(index)
}

pub(crate) struct NlRouterWrapper {
    router: NlRouter,
}

impl NlRouterWrapper {
    pub(crate) async fn connect() -> Result<Self, ManndError> {
        let (router, _receiver) = NlRouter::connect(NlFamily::Route, None, Groups::empty()).await?;
        Ok(Self { router })
    }

    // Netlink only reports request errors on the returned receiver, so drain it.
    async fn request<ST, SP>(
        &self,
        nl_type: ST,
        nl_flags: NlmF,
        payload: NlPayload<ST, SP>,
    ) -> Result<(), ManndError>
    where
        ST: NlType + Debug + Send + Sync + 'static,
        SP: Size + ToBytes + FromBytesWithInput<Input = usize> + Debug + Send + Sync + 'static,
    {
        let mut handle = self
            .router
            .send::<ST, SP, ST, SP>(nl_type, nl_flags | NlmF::ACK, payload)
            .await?;
        while let Some(msg) = handle.next::<ST, SP>().await {
            msg?;
        }
        Ok(())
    }

    // Matches the `not fwmark <table>` rule by the same priority/mark fields for both add and delete.
    async fn send_rule(
        &self,
        family: RtAddrFamily,
        table: u8,
        create: bool,
    ) -> Result<(), ManndError> {
        let attrs = rtattrs!(
            Frattr::Priority => RULE_PRIORITY,
            Frattr::Fwmark => u32::from(table),
            Frattr::Fwmask => u32::MAX,
        );
        let mut rule = FibmsgBuilder::default()
            .fib_family(family)
            .fib_dst_len(0)
            .fib_src_len(0)
            .fib_tos(0)
            .fib_table(RtTable::from(table))
            .fib_action(FrAct::FrActToTbl)
            .rtattrs(attrs);
        let (nl_type, nl_flags) = if create {
            rule = rule.fib_flags(Frf::INVERT);
            (Rtm::Newrule, NlmF::CREATE)
        } else {
            (Rtm::Delrule, NlmF::empty())
        };
        self.request(nl_type, nl_flags, NlPayload::Payload(rule.build()?))
            .await
    }

    pub(crate) async fn start_wireguard_interface(&self, name: &str) -> Result<(), ManndError> {
        let linkinfo = rtattrs!(IflaInfo::Kind => "wireguard");
        let attrs = rtattrs!(Ifla::Ifname => name, Ifla::Linkinfo => linkinfo);
        let msg = ifinfo(0).rtattrs(attrs).build()?;
        self.request(
            Rtm::Newlink,
            NlmF::CREATE | NlmF::EXCL,
            NlPayload::Payload(msg),
        )
        .await
    }

    pub(crate) async fn delete_interface(&self, name: &str, index: u32) -> Result<(), ManndError> {
        let attrs = rtattrs!(Ifla::Ifname => name);
        let msg = ifinfo(index.cast_signed()).rtattrs(attrs).build()?;
        self.request(Rtm::Dellink, NlmF::empty(), NlPayload::Payload(msg))
            .await
    }

    pub(crate) async fn set_interface_state(
        &self,
        index: u32,
        go_up: bool,
    ) -> Result<(), ManndError> {
        let mut ifi = ifinfo(index.cast_signed());
        ifi = if go_up { ifi.up() } else { ifi.down() };
        self.request(
            Rtm::Newlink,
            NlmF::empty(),
            NlPayload::Payload(ifi.build()?),
        )
        .await
    }

    pub(crate) async fn set_interface_addr(
        &self,
        index: u32,
        ips: &[(IpAddr, u8)],
    ) -> Result<(), ManndError> {
        for &(ip, prefix) in ips {
            let bytes = octets(ip);
            let mut attrs = rtattrs!(Ifa::Address => bytes.clone());
            // IPv4 keeps peer and local addresses separate.
            if ip.is_ipv4() {
                attrs.push(
                    RtattrBuilder::default()
                        .rta_type(Ifa::Local)
                        .rta_payload(bytes)
                        .build()?,
                );
            }

            let ifaddr = IfaddrmsgBuilder::default()
                .ifa_family(family_of(ip))
                .ifa_index(index)
                .ifa_prefixlen(prefix)
                .ifa_scope(RtScope::Universe)
                .rtattrs(attrs)
                .build()?;

            self.request(
                Rtm::Newaddr,
                NlmF::CREATE | NlmF::EXCL,
                NlPayload::Payload(ifaddr),
            )
            .await?;
        }
        Ok(())
    }

    pub(crate) async fn set_interface_mtu(&self, index: u32, mtu: u32) -> Result<(), ManndError> {
        let attrs = rtattrs!(Ifla::Mtu => mtu);
        let msg = ifinfo(index.cast_signed()).rtattrs(attrs).build()?;
        self.request(Rtm::Newlink, NlmF::empty(), NlPayload::Payload(msg))
            .await
    }

    pub(crate) async fn route_through_tunnel(
        &self,
        index: u32,
        table: u8,
        routes: &[(IpAddr, u8)],
    ) -> Result<(), ManndError> {
        // Both families get a rule; an empty table falls through to main.
        for family in [RtAddrFamily::Inet, RtAddrFamily::Inet6] {
            // The kernel appends duplicate rules instead of replacing, so clear first.
            let _ = self.send_rule(family, table, false).await;
            self.send_rule(family, table, true).await?;
        }

        for &(dst, prefix) in routes {
            let mut attrs = RtBuffer::new();
            if prefix > 0 {
                attrs.push(
                    RtattrBuilder::default()
                        .rta_type(Rta::Dst)
                        .rta_payload(octets(dst))
                        .build()?,
                );
            }
            attrs.push(
                RtattrBuilder::default()
                    .rta_type(Rta::Oif)
                    .rta_payload(index)
                    .build()?,
            );

            let rtmsg = RtmsgBuilder::default()
                .rtm_family(family_of(dst))
                .rtm_dst_len(prefix)
                .rtm_src_len(0)
                .rtm_tos(0)
                .rtm_table(RtTable::from(table))
                .rtm_protocol(Rtprot::Boot)
                .rtm_scope(RtScope::Link)
                .rtm_type(Rtn::Unicast)
                .rtattrs(attrs)
                .build()?;

            self.request(
                Rtm::Newroute,
                NlmF::CREATE | NlmF::REPLACE,
                NlPayload::Payload(rtmsg),
            )
            .await?;
        }

        Ok(())
    }

    pub(crate) async fn clear_tunnel_rules(&self, table: u8) -> Result<(), ManndError> {
        for family in [RtAddrFamily::Inet, RtAddrFamily::Inet6] {
            let _ = self.send_rule(family, table, false).await;
        }
        Ok(())
    }
}
