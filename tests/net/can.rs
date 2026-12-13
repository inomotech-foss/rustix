use rustix::io::Errno;
use rustix::net::can::{self, CanId, SocketAddrCan};
use rustix::net::{
    bind, getsockname, socket_with, AddressFamily, SocketAddrAny, SocketFlags, SocketType,
};

#[track_caller]
fn round_trip(addr: SocketAddrCan) -> SocketAddrCan {
    let encoded = SocketAddrAny::from(addr);
    assert_eq!(encoded.address_family(), AddressFamily::CAN);
    SocketAddrCan::try_from(encoded).unwrap()
}

#[test]
fn encode_decode_raw() {
    // Raw addresses pass zero ISO-TP IDs for kernels before 5.4.
    assert_eq!(
        round_trip(SocketAddrCan::Raw { interface_index: 7 }),
        SocketAddrCan::IsoTp {
            interface_index: 7,
            rx_id: CanId::standard(0).unwrap(),
            tx_id: CanId::standard(0).unwrap(),
        }
    );
}

#[test]
fn encode_decode_isotp() {
    let orig = SocketAddrCan::IsoTp {
        interface_index: 7,
        rx_id: CanId::standard(0x7e8).unwrap(),
        tx_id: CanId::extended(0x7df0).unwrap(),
    };
    assert_eq!(round_trip(orig), orig);
}

#[test]
fn encode_decode_j1939() {
    let orig = SocketAddrCan::J1939 {
        interface_index: 7,
        name: 0x1234_5678_9abc_def0,
        pgn: 0x1_f004,
        addr: 0x80,
    };
    assert_eq!(round_trip(orig), orig);
}

#[test]
fn can_id() {
    let standard = CanId::standard(0x7ff).unwrap();
    assert!(!standard.is_extended());
    assert_eq!(standard.id(), 0x7ff);
    assert_eq!(standard.as_raw(), 0x7ff);
    assert_eq!(CanId::standard(0x800), None);

    let extended = CanId::extended(0x1fff_ffff).unwrap();
    assert!(extended.is_extended());
    assert_eq!(extended.id(), 0x1fff_ffff);
    assert_eq!(extended.as_raw(), 0x1fff_ffff | can::EFF_FLAG);
    assert_eq!(CanId::extended(0x2000_0000), None);

    assert_eq!(CanId::from_raw(0x7ff), Some(standard));
    assert_eq!(CanId::from_raw(extended.as_raw()), Some(extended));
    assert_eq!(CanId::from_raw(0x800), None);
    assert_eq!(CanId::from_raw(0x123 | can::RTR_FLAG), None);
    assert_eq!(CanId::from_raw(0x123 | can::ERR_FLAG), None);
    assert_eq!(CanId::from_raw(0x123 | can::EFF_FLAG | can::RTR_FLAG), None);
    assert_eq!(CanId::from_raw(0x123 | can::EFF_FLAG | can::ERR_FLAG), None);
    assert_eq!(CanId::from_raw(0x1_0123), None);

    assert_eq!(format!("{standard:?}"), "Standard(0x7ff)");
    assert_eq!(format!("{extended:?}"), "Extended(0x1fffffff)");
}

#[test]
fn interface_index() {
    let mut addr = SocketAddrCan::J1939 {
        interface_index: 7,
        name: 1,
        pgn: 2,
        addr: 3,
    };
    addr.set_interface_index(9);
    assert_eq!(addr.interface_index(), 9);
}

#[test]
fn decode_short() {
    let full = SocketAddrAny::from(SocketAddrCan::IsoTp {
        interface_index: 7,
        rx_id: CanId::standard(1).unwrap(),
        tx_id: CanId::standard(2).unwrap(),
    });
    // Since Linux 5.4, raw sockets only fill in the family and interface index.
    let short = unsafe { SocketAddrAny::read(full.as_ptr(), 8) };
    assert_eq!(
        SocketAddrCan::try_from(short).unwrap(),
        SocketAddrCan::Raw { interface_index: 7 }
    );
    let too_short = unsafe { SocketAddrAny::read(full.as_ptr(), 4) };
    assert_eq!(
        SocketAddrCan::try_from(too_short).unwrap_err(),
        Errno::INVAL
    );
}

#[test]
fn decode_unchecked_rx_id() {
    let mut addr = SocketAddrAny::from(SocketAddrCan::IsoTp {
        interface_index: 7,
        rx_id: CanId::standard(1).unwrap(),
        tx_id: CanId::standard(2).unwrap(),
    });
    // In the broadcast modes, the kernel reports `rx_id` unchecked.
    let rx_id_offset = addr.addr_len() as usize - 8;
    unsafe {
        addr.as_mut_ptr()
            .cast::<u8>()
            .add(rx_id_offset)
            .cast::<u32>()
            .write_unaligned(0x1_0123 | can::RTR_FLAG);
    }
    assert_eq!(
        SocketAddrCan::try_from(addr).unwrap(),
        SocketAddrCan::IsoTp {
            interface_index: 7,
            rx_id: CanId::standard(0x123).unwrap(),
            tx_id: CanId::standard(2).unwrap(),
        }
    );
}

#[test]
fn decode_other_family() {
    let addr = SocketAddrAny::from(rustix::net::netlink::SocketAddrNetlink::new(0, 0));
    assert_eq!(
        SocketAddrCan::try_from(addr).unwrap_err(),
        Errno::AFNOSUPPORT
    );
}

#[test]
fn bind_raw() {
    let socket = match socket_with(
        AddressFamily::CAN,
        SocketType::RAW,
        SocketFlags::CLOEXEC,
        Some(can::RAW),
    ) {
        Ok(socket) => socket,
        // The kernel may not have CAN support.
        Err(Errno::AFNOSUPPORT | Errno::PROTONOSUPPORT) => return,
        Err(err) => panic!("{err}"),
    };

    bind(&socket, &SocketAddrCan::Raw { interface_index: 0 }).unwrap();
    let addr = SocketAddrCan::try_from(getsockname(&socket).unwrap()).unwrap();
    assert_eq!(addr.interface_index(), 0);
    assert!(!matches!(addr, SocketAddrCan::J1939 { .. }));
}
