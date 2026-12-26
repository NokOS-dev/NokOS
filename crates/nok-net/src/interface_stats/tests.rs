use rtnetlink::packet_core::{DefaultNla, DoneMessage, NetlinkHeader};

use super::*;

fn message(payload: NetlinkPayload<RouteNetlinkMessage>, flags: u16) -> Vec<u8> {
    let mut header = NetlinkHeader::default();
    header.sequence_number = SEQUENCE;
    header.flags = flags;
    let mut message = NetlinkMessage::new(header, payload);
    message.finalize();
    let mut data = vec![0; message.buffer_len()];
    message.serialize(&mut data);
    data
}

fn link(index: u32, name: &str, attributes: impl IntoIterator<Item = LinkAttribute>) -> Vec<u8> {
    let mut link = LinkMessage::default();
    link.header.index = index;
    link.attributes.push(LinkAttribute::IfName(name.into()));
    link.attributes.extend(attributes);
    message(
        NetlinkPayload::InnerMessage(RouteNetlinkMessage::NewLink(link)),
        0,
    )
}

#[test]
fn preserves_64_bit_counters_and_distinguishes_zero_from_missing() {
    let mut counters = Stats64::default();
    counters.rx_bytes = u64::from(u32::MAX) + 900;
    counters.rx_packets = 2;
    counters.rx_errors = 3;
    counters.rx_dropped = 4;
    counters.tx_bytes = 5;
    counters.tx_packets = 6;
    counters.tx_errors = 7;
    counters.tx_dropped = 8;

    let data = [
        link(8, "absent", []),
        link(2, "zero", [LinkAttribute::Stats64(Stats64::default())]),
        link(3, "wide", [LinkAttribute::Stats64(counters)]),
        message(NetlinkPayload::Done(DoneMessage::default()), 0),
    ]
    .concat();
    let mut dump = LinkDump::default();
    assert!(dump.ingest(&data).unwrap());
    let samples: Vec<_> = dump.links.into_values().collect();
    assert_eq!(
        samples
            .iter()
            .map(|sample| (sample.ifindex, sample.name.as_str()))
            .collect::<Vec<_>>(),
        [(2, "zero"), (3, "wide"), (8, "absent")]
    );
    assert_eq!(samples[0].counters, Some(Stats64::default().into()));
    assert_eq!(
        samples[1].counters,
        Some(Counters {
            rx_bytes: u64::from(u32::MAX) + 900,
            rx_packets: 2,
            rx_errors: 3,
            rx_dropped: 4,
            tx_bytes: 5,
            tx_packets: 6,
            tx_errors: 7,
            tx_dropped: 8,
        })
    );
    assert_eq!(samples[2].counters, None);
}

#[test]
fn rejects_short_and_conflicting_links() {
    let short = LinkAttribute::Other(DefaultNla::new(
        IFLA_STATS64,
        vec![0; REQUIRED_STATS64_BYTES - 8],
    ));
    assert!(
        LinkDump::default()
            .ingest(&link(2, "eth0", [short]))
            .is_err()
    );

    for (index, name) in [(2, "eth1"), (3, "eth0")] {
        let mut dump = LinkDump::default();
        assert!(!dump.ingest(&link(2, "eth0", [])).unwrap());
        assert!(dump.ingest(&link(index, name, [])).is_err());
    }
}

#[test]
fn enforces_completion_and_interface_budget() {
    let mut dump = LinkDump::default();
    for index in 1..=MAX_LINKS as u32 {
        assert!(
            !dump
                .ingest(&link(index, &format!("eth{index}"), []))
                .unwrap()
        );
    }
    assert!(
        dump.ingest(&link(MAX_LINKS as u32 + 1, "overflow", []))
            .is_err()
    );

    let interrupted = message(
        NetlinkPayload::Done(DoneMessage::default()),
        NLM_F_DUMP_INTR,
    );
    assert_eq!(
        LinkDump::default().ingest(&interrupted).unwrap_err().kind(),
        ErrorKind::Interrupted
    );

    let truncated = link(1, "eth0", []);
    assert!(
        LinkDump::default()
            .ingest(&truncated[..truncated.len() - 1])
            .is_err()
    );
}

#[test]
fn kernel_dump_supplies_loopback_identity_and_counters() {
    let samples = read().unwrap();
    let loopback = samples.iter().find(|sample| sample.name == "lo").unwrap();
    assert_ne!(loopback.ifindex, 0);
    assert!(loopback.counters.is_some());
}
