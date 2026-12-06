use neli::consts::nl::{NlType, NlTypeWrapper, NlmF};
use neli::consts::rtnl::{
    Arphrd, FrAct, Frattr, Frf, Ifa, Ifla, IflaInfo, RtAddrFamily, RtTable, Rta, Rtm,
};
use neli::nl::{NlPayload, NlmsghdrBuilder};
use neli::router::asynchronous::NlRouter;
use neli::rtnl::{
    FibmsgBuilder, IfaddrmsgBuilder, Ifinfomsg, IfinfomsgBuilder, RtattrBuilder, RtmsgBuilder,
};
use neli::socket::asynchronous::NlSocketHandle;
use neli::types::{Buffer, RtBuffer};
use neli::utils::Groups;
use neli::{FromBytesWithInput, Size, ToBytes};
use std::{fmt::Debug, net::IpAddr};

use crate::error::ManndError;

const RULE_PRIORITY: u32 = 32000;

fn octets(ip: IpAddr) -> Vec<u8> {
    match ip {
        IpAddr::V4(v4) => v4.octets().to_vec(),
        IpAddr::V6(v6) => v6.octets().to_vec(),
    }
}

pub struct NlRouterWrapper {
    router: NlRouter,
}

pub trait NetlinkHandle {
    fn start_wireguard_interface(&self, name: &str)
    -> impl Future<Output = Result<(), ManndError>>;
    fn check_interface_state(&self, name: &str) -> impl Future<Output = Result<bool, ManndError>>;
    fn delete_interface(
        &self,
        name: &str,
        index: u32,
    ) -> impl Future<Output = Result<(), ManndError>>;
    fn set_interface_addr(
        &self,
        index: u32,
        ips: &[(IpAddr, u8)],
    ) -> impl Future<Output = Result<(), ManndError>>;
    fn set_interface_mtu(
        &self,
        index: u32,
        mtu: u32,
    ) -> impl Future<Output = Result<(), ManndError>>;
    fn set_interface_state(
        &self,
        index: u32,
        go_up: bool,
    ) -> impl Future<Output = Result<(), ManndError>>;
    fn route_through_tunnel(
        &self,
        index: u32,
        table: u8,
        routes: &[(IpAddr, u8)],
    ) -> impl Future<Output = Result<(), ManndError>>;
    fn clear_tunnel_rules(&self, table: u8) -> impl Future<Output = Result<(), ManndError>>;
}

impl NlRouterWrapper {
    pub const fn new(router: NlRouter) -> Self {
        Self { router }
    }

    /// Netlink only reports the outcome of a request to the receiver that
    /// [`NlRouter::send`] hands back, so dropping it makes failures look like
    /// successes.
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

    /// Identifies a `not fwmark <table>` rule by the same fields it was
    /// created with, as the kernel matches the delete against them
    fn tunnel_rule_attrs(table: u8) -> Result<RtBuffer<Frattr, Buffer>, ManndError> {
        let mut attrs = RtBuffer::new();
        attrs.push(
            RtattrBuilder::default()
                .rta_type(Frattr::Priority)
                .rta_payload(RULE_PRIORITY)
                .build()?,
        );
        attrs.push(
            RtattrBuilder::default()
                .rta_type(Frattr::Fwmark)
                .rta_payload(u32::from(table))
                .build()?,
        );
        attrs.push(
            RtattrBuilder::default()
                .rta_type(Frattr::Fwmask)
                .rta_payload(u32::MAX)
                .build()?,
        );
        Ok(attrs)
    }

    /// Everything not marked with `table` is looked up in it, which is what
    /// pulls traffic into the tunnel.
    async fn set_tunnel_rule(&self, family: RtAddrFamily, table: u8) -> Result<(), ManndError> {
        // a rule is matched by its priority, and the kernel appends a second
        // one rather than replacing it, so start from a known state
        let _ = self.delete_tunnel_rule(family, table).await;

        let rule = FibmsgBuilder::default()
            .fib_family(family)
            .fib_dst_len(0)
            .fib_src_len(0)
            .fib_tos(0)
            .fib_table(RtTable::from(table))
            .fib_action(FrAct::FrActToTbl)
            .fib_flags(Frf::INVERT)
            .rtattrs(Self::tunnel_rule_attrs(table)?)
            .build()?;

        self.request(Rtm::Newrule, NlmF::CREATE, NlPayload::Payload(rule))
            .await
    }

    async fn delete_tunnel_rule(&self, family: RtAddrFamily, table: u8) -> Result<(), ManndError> {
        let rule = FibmsgBuilder::default()
            .fib_family(family)
            .fib_dst_len(0)
            .fib_src_len(0)
            .fib_tos(0)
            .fib_table(RtTable::from(table))
            .fib_action(FrAct::FrActToTbl)
            .rtattrs(Self::tunnel_rule_attrs(table)?)
            .build()?;

        self.request(Rtm::Delrule, NlmF::empty(), NlPayload::Payload(rule))
            .await
    }
}

impl NetlinkHandle for NlRouterWrapper {
    async fn start_wireguard_interface(&self, name: &str) -> Result<(), ManndError> {
        let mut linked_attrs = RtBuffer::new();
        linked_attrs.push(
            RtattrBuilder::default()
                .rta_type(IflaInfo::Kind)
                .rta_payload("wireguard")
                .build()?,
        );

        let mut attrs = RtBuffer::new();
        attrs.push(
            RtattrBuilder::default()
                .rta_type(Ifla::Ifname)
                .rta_payload(name)
                .build()?,
        );

        attrs.push(
            RtattrBuilder::default()
                .rta_type(Ifla::Linkinfo)
                .rta_payload(linked_attrs)
                .build()?,
        );

        let ifinfomsg = IfinfomsgBuilder::default()
            .ifi_family(RtAddrFamily::Unspecified)
            .ifi_type(Arphrd::Netrom)
            .ifi_index(0)
            .rtattrs(attrs)
            .build()?;

        self.request(
            Rtm::Newlink,
            NlmF::CREATE | NlmF::EXCL,
            NlPayload::Payload(ifinfomsg),
        )
        .await
    }

    async fn check_interface_state(&self, name: &str) -> Result<bool, ManndError> {
        // TODO: Can you do this without socket?
        let socket =
            NlSocketHandle::connect(neli::consts::socket::NlFamily::Route, None, Groups::empty())?;

        let mut buf = RtBuffer::new();
        buf.push(
            RtattrBuilder::default()
                .rta_type(Ifla::Ifname)
                .rta_payload(name)
                .build()?,
        );

        let ifimsg = IfinfomsgBuilder::default()
            .ifi_family(RtAddrFamily::Unspecified)
            .ifi_type(Arphrd::None)
            .ifi_index(0)
            .ifi_flags(0.into())
            .ifi_change(0.into())
            .rtattrs(buf)
            .build()?;

        let msg = NlmsghdrBuilder::default()
            .nl_type(Rtm::Getlink)
            .nl_flags(NlmF::REQUEST)
            .nl_payload(NlPayload::Payload(ifimsg))
            .build()?;

        socket.send(&msg).await?;

        if let Ok(msg) = socket.recv::<NlTypeWrapper, Ifinfomsg>().await {
            for msg in msg.0 {
                if msg?.get_payload().is_some() {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    async fn delete_interface(&self, name: &str, index: u32) -> Result<(), ManndError> {
        let mut attrs = RtBuffer::new();
        attrs.push(
            RtattrBuilder::default()
                .rta_type(Ifla::Ifname)
                .rta_payload(name)
                .build()?,
        );

        let ifinfomsg = IfinfomsgBuilder::default()
            .ifi_family(RtAddrFamily::Unspecified)
            .ifi_type(Arphrd::Netrom)
            .ifi_index(index.cast_signed())
            .rtattrs(attrs)
            .build()?;

        self.request(Rtm::Dellink, NlmF::empty(), NlPayload::Payload(ifinfomsg))
            .await
    }

    async fn set_interface_state(&self, index: u32, go_up: bool) -> Result<(), ManndError> {
        let mut ifi = IfinfomsgBuilder::default()
            .ifi_family(RtAddrFamily::Unspecified)
            .ifi_type(Arphrd::Netrom)
            .ifi_index(index.cast_signed());
        ifi = if go_up { ifi.up() } else { ifi.down() };

        self.request(
            Rtm::Newlink,
            NlmF::empty(),
            NlPayload::Payload(ifi.build()?),
        )
        .await
    }

    async fn set_interface_addr(&self, index: u32, ips: &[(IpAddr, u8)]) -> Result<(), ManndError> {
        for &(ip, prefix) in ips {
            let octets = octets(ip);
            let mut attrs = RtBuffer::new();
            attrs.push(
                RtattrBuilder::default()
                    .rta_type(Ifa::Address)
                    .rta_payload(octets.clone())
                    .build()?,
            );
            // IPv4 keeps the peer address separate from the local one
            if ip.is_ipv4() {
                attrs.push(
                    RtattrBuilder::default()
                        .rta_type(Ifa::Local)
                        .rta_payload(octets)
                        .build()?,
                );
            }

            let ifaddr = IfaddrmsgBuilder::default()
                .ifa_family(if ip.is_ipv4() {
                    RtAddrFamily::Inet
                } else {
                    RtAddrFamily::Inet6
                })
                .ifa_index(index)
                .ifa_prefixlen(prefix)
                .ifa_scope(neli::consts::rtnl::RtScope::Universe)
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

    async fn set_interface_mtu(&self, index: u32, mtu: u32) -> Result<(), ManndError> {
        let mut attrs = RtBuffer::new();

        attrs.push(
            RtattrBuilder::default()
                .rta_type(Ifla::Mtu)
                .rta_payload(mtu)
                .build()?,
        );
        let ifi = IfinfomsgBuilder::default()
            .ifi_family(RtAddrFamily::Unspecified)
            .ifi_type(Arphrd::Netrom)
            .ifi_index(index.cast_signed())
            .rtattrs(attrs)
            .build()?;

        self.request(Rtm::Newlink, NlmF::empty(), NlPayload::Payload(ifi))
            .await
    }

    async fn route_through_tunnel(
        &self,
        index: u32,
        table: u8,
        routes: &[(IpAddr, u8)],
    ) -> Result<(), ManndError> {
        // both families get a rule even without a route: the lookup then falls
        // through to the main table, which keeps the rest of the traffic (and
        // the other family) working
        self.set_tunnel_rule(RtAddrFamily::Inet, table).await?;
        self.set_tunnel_rule(RtAddrFamily::Inet6, table).await?;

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
                .rtm_family(if dst.is_ipv4() {
                    RtAddrFamily::Inet
                } else {
                    RtAddrFamily::Inet6
                })
                .rtm_dst_len(prefix)
                .rtm_src_len(0)
                .rtm_tos(0)
                .rtm_table(RtTable::from(table))
                .rtm_protocol(neli::consts::rtnl::Rtprot::Boot)
                .rtm_scope(neli::consts::rtnl::RtScope::Link)
                .rtm_type(neli::consts::rtnl::Rtn::Unicast)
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

    async fn clear_tunnel_rules(&self, table: u8) -> Result<(), ManndError> {
        for family in [RtAddrFamily::Inet, RtAddrFamily::Inet6] {
            // a rule that is already gone is not a failure here
            let _ = self.delete_tunnel_rule(family, table).await;
        }
        Ok(())
    }
}
