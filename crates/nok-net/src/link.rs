//! Interfaces, addresses and routes, over netlink.

use std::net::{IpAddr, Ipv4Addr};

use netlink_packet_route::AddressFamily;
use netlink_packet_route::address::{AddressAttribute, AddressMessage, AddressProtocol, CacheInfo};
use netlink_packet_route::link::{LinkAttribute, LinkFlags, LinkInfo, LinkLayerType, LinkMessage};
use netlink_packet_route::route::{RouteAddress, RouteAttribute, RouteMessage, RouteProtocol};
use rtnetlink::{Handle, LinkUnspec, RouteMessageBuilder};
use tokio_stream::StreamExt;

use crate::config::Ipv4Config;
use crate::packet::Mac;

/// Marks addresses and routes as ours, so that nothing else is ever removed.
const OWNER: u8 = 0x4e;
/// Leaves room for better routes.
const METRIC: u32 = 100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Interface {
    pub index: u32,
    pub name: String,
    pub mac: Mac,
}

/// A netlink connection; closed when dropped.
#[derive(Debug)]
pub struct Netlink {
    handle: Handle,
    connection: tokio::task::JoinHandle<()>,
}

impl Drop for Netlink {
    fn drop(&mut self) {
        self.connection.abort();
    }
}

impl Netlink {
    pub fn open() -> std::io::Result<Self> {
        let (connection, handle, _) = rtnetlink::new_connection()?;
        Ok(Self {
            handle,
            connection: tokio::spawn(connection),
        })
    }

    pub async fn loopback_up(&self) -> Result<(), rtnetlink::Error> {
        for link in self.links().await? {
            if link.header.flags.contains(LinkFlags::Loopback) {
                self.up(link.header.index).await?;
            }
        }
        Ok(())
    }

    pub async fn up(&self, index: u32) -> Result<(), rtnetlink::Error> {
        let message = LinkUnspec::new_with_index(index).up().build();
        self.handle.link().set(message).execute().await
    }

    /// The interface called `name`, or else the first network card.
    pub async fn find(&self, name: Option<&str>) -> Result<Option<Interface>, rtnetlink::Error> {
        let mut cards: Vec<_> = self.links().await?.iter().filter_map(card).collect();
        cards.sort_by_key(|card| card.index);
        Ok(cards
            .into_iter()
            .find(|card| name.is_none_or(|name| card.name == name)))
    }

    async fn links(&self) -> Result<Vec<LinkMessage>, rtnetlink::Error> {
        collect(self.handle.link().get().execute()).await
    }

    /// An address that nokd set before, for example before it was restarted.
    pub async fn our_address(&self, index: u32) -> Result<Option<Ipv4Addr>, rtnetlink::Error> {
        let addresses = self.our_addresses(index).await?;
        Ok(addresses.iter().find_map(local_address))
    }

    async fn our_addresses(&self, index: u32) -> Result<Vec<AddressMessage>, rtnetlink::Error> {
        let mut all = collect(self.handle.address().get().execute()).await?;
        all.retain(|a| a.header.index == index && is_ours(a));
        Ok(all)
    }

    /// Sets the address and the default route, and removes older ones of ours.
    /// The kernel removes the address after `seconds` (`u32::MAX`: never), even
    /// if nokd is gone.
    pub async fn configure(
        &self,
        index: u32,
        config: &Ipv4Config,
        seconds: u32,
    ) -> Result<(), rtnetlink::Error> {
        let cidr = config.cidr();
        for old in self.our_addresses(index).await? {
            let same = local_address(&old) == Some(cidr.address())
                && old.header.prefix_len == cidr.prefix();
            if !same {
                self.handle.address().del(old).execute().await?;
            }
        }
        let mut add = self
            .handle
            .address()
            .add(index, IpAddr::V4(cidr.address()), cidr.prefix())
            .replace();
        let mut lifetime = CacheInfo::default();
        lifetime.ifa_valid = seconds;
        lifetime.ifa_preferred = seconds;
        add.message_mut().attributes.extend([
            AddressAttribute::CacheInfo(lifetime),
            AddressAttribute::Protocol(AddressProtocol::Other(OWNER)),
        ]);
        add.execute().await?;

        for old in self.our_routes(index).await? {
            if gateway(&old) != config.gateway() {
                self.handle.route().del(old).execute().await?;
            }
        }
        if let Some(gateway) = config.gateway() {
            // With this source address the kernel removes the route together
            // with the address.
            let route = RouteMessageBuilder::<Ipv4Addr>::new()
                .gateway(gateway)
                .output_interface(index)
                .pref_source(cidr.address())
                .priority(METRIC)
                .protocol(RouteProtocol::Other(OWNER))
                .build();
            self.handle.route().add(route).replace().execute().await?;
        }
        Ok(())
    }

    pub async fn deconfigure(&self, index: u32) -> Result<(), rtnetlink::Error> {
        for address in self.our_addresses(index).await? {
            self.handle.address().del(address).execute().await?;
        }
        // Routes went away with the address.
        Ok(())
    }

    async fn our_routes(&self, index: u32) -> Result<Vec<RouteMessage>, rtnetlink::Error> {
        let query = RouteMessageBuilder::<Ipv4Addr>::new().build();
        let mut all = collect(self.handle.route().get(query).execute()).await?;
        all.retain(|route| {
            route.header.protocol == RouteProtocol::Other(OWNER)
                && route.header.destination_prefix_length == 0
                && route.attributes.contains(&RouteAttribute::Oif(index))
        });
        Ok(all)
    }
}

async fn collect<T>(
    stream: impl tokio_stream::Stream<Item = Result<T, rtnetlink::Error>>,
) -> Result<Vec<T>, rtnetlink::Error> {
    stream.collect().await
}

/// A network card: Ethernet, and not made by software such as a bridge or veth.
fn card(link: &LinkMessage) -> Option<Interface> {
    if link.header.link_layer_type != LinkLayerType::Ether {
        return None;
    }
    let (mut name, mut mac) = (None, None);
    for attribute in &link.attributes {
        match attribute {
            LinkAttribute::IfName(value) => name = Some(value.clone()),
            LinkAttribute::Address(value) => mac = Mac::try_from(value.as_slice()).ok(),
            LinkAttribute::LinkInfo(infos)
                if infos.iter().any(|i| matches!(i, LinkInfo::Kind(_))) =>
            {
                return None;
            }
            _ => {}
        }
    }
    Some(Interface {
        index: link.header.index,
        name: name?,
        mac: mac?,
    })
}

fn is_ours(address: &AddressMessage) -> bool {
    let owner = AddressAttribute::Protocol(AddressProtocol::Other(OWNER));
    address.header.family == AddressFamily::Inet && address.attributes.contains(&owner)
}

fn local_address(address: &AddressMessage) -> Option<Ipv4Addr> {
    address.attributes.iter().find_map(|a| match a {
        AddressAttribute::Local(IpAddr::V4(local)) => Some(*local),
        _ => None,
    })
}

fn gateway(route: &RouteMessage) -> Option<Ipv4Addr> {
    route.attributes.iter().find_map(|a| match a {
        RouteAttribute::Gateway(RouteAddress::Inet(gateway)) => Some(*gateway),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use netlink_packet_route::link::InfoKind;

    fn link(kind: LinkLayerType, attributes: &[LinkAttribute]) -> LinkMessage {
        let mut link = LinkMessage::default();
        link.header.index = 2;
        link.header.link_layer_type = kind;
        link.attributes = attributes.to_vec();
        link
    }

    #[test]
    fn only_network_cards_are_used() {
        let name = LinkAttribute::IfName("eth0".into());
        let mac = LinkAttribute::Address(vec![1, 2, 3, 4, 5, 6]);
        let software = LinkAttribute::LinkInfo(vec![LinkInfo::Kind(InfoKind::Bridge)]);
        let both = [name.clone(), mac.clone()];

        let found = card(&link(LinkLayerType::Ether, &both)).unwrap();
        assert_eq!((found.index, found.name.as_str()), (2, "eth0"));
        assert_eq!(found.mac, [1, 2, 3, 4, 5, 6]);
        assert!(card(&link(LinkLayerType::Loopback, &both)).is_none());
        assert!(card(&link(LinkLayerType::Ether, std::slice::from_ref(&name))).is_none());
        assert!(card(&link(LinkLayerType::Ether, &[name, mac, software])).is_none());
    }
}
