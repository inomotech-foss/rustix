use core::mem::MaybeUninit;
use core::time::Duration;
use rustix::buffer::spare_capacity;
use rustix::fd::OwnedFd;
use rustix::io::Errno;
use rustix::io::IoSliceMut;
use rustix::net::can::{
    self, CanErrorClass, CanFdFlags, CanFilter, CanId, CanIsoTpFcOptions, CanIsoTpFlags,
    CanIsoTpLlOptions, CanIsoTpOptions, CanRawVcidFlags, CanRawVcidOptions, SocketAddrCan,
};
use rustix::net::{
    bind, getsockname, recvmsg, send, socket_with, AddressFamily, RecvAncillaryBuffer, RecvFlags,
    ReturnFlags, SendFlags, SocketAddrAny, SocketFlags, SocketType,
};
use rustix::net::{netdevice, sockopt};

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

/// Open a raw CAN socket, or return `None` if the kernel lacks CAN support.
fn raw_socket() -> Option<OwnedFd> {
    match socket_with(
        AddressFamily::CAN,
        SocketType::RAW,
        SocketFlags::CLOEXEC,
        Some(can::RAW),
    ) {
        Ok(socket) => Some(socket),
        Err(Errno::AFNOSUPPORT | Errno::PROTONOSUPPORT) => None,
        Err(err) => panic!("{err}"),
    }
}

/// Return the interface index of `vcan0`, or `None` if it doesn't exist.
fn vcan0_index(socket: &OwnedFd) -> Option<u32> {
    match netdevice::name_to_index(socket, "vcan0") {
        Ok(interface_index) => Some(interface_index),
        Err(Errno::NODEV) => None,
        Err(err) => panic!("{err}"),
    }
}

#[test]
fn bind_raw() {
    let Some(socket) = raw_socket() else {
        return;
    };

    bind(&socket, &SocketAddrCan::Raw { interface_index: 0 }).unwrap();
    let addr = SocketAddrCan::try_from(getsockname(&socket).unwrap()).unwrap();
    assert_eq!(addr.interface_index(), 0);
    assert!(!matches!(addr, SocketAddrCan::J1939 { .. }));
}

#[test]
fn can_filter() {
    let standard = CanId::standard(0x123).unwrap();
    let filter = CanFilter::new(standard, 0xffff_ffff);
    assert_eq!(filter.raw_id(), 0x123);
    assert_eq!(filter.raw_mask(), can::SFF_MASK | can::EFF_FLAG);
    assert!(!filter.is_inverted());

    let extended = CanId::extended(0x1234_5678).unwrap();
    let filter = CanFilter::exact(extended);
    assert_eq!(filter.raw_id(), 0x1234_5678 | can::EFF_FLAG);
    assert_eq!(filter.raw_mask(), can::EFF_MASK | can::EFF_FLAG);

    let filter = CanFilter::exact(standard).inverted();
    assert!(filter.is_inverted());
    assert_eq!(filter.raw_id(), 0x123 | can::INV_FILTER);
    assert!(!filter.inverted().is_inverted());

    let data = CanFilter::exact(standard).only_data();
    assert_eq!(data.raw_id(), 0x123);
    assert_eq!(data.raw_mask() & can::RTR_FLAG, can::RTR_FLAG);
    let remote = data.only_remote();
    assert_eq!(remote.raw_id(), 0x123 | can::RTR_FLAG);
    assert_eq!(remote.only_data(), data);

    assert_eq!(CanFilter::from_raw(1, 2).raw_id(), 1);
    assert_eq!(CanFilter::from_raw(1, 2).raw_mask(), 2);
    assert_eq!(
        format!("{:?}", CanFilter::exact(standard)),
        "CanFilter { id: 0x123, mask: 0x800007ff }"
    );
}

#[test]
fn raw_filter() {
    let Some(socket) = raw_socket() else {
        return;
    };

    let mut buf = [MaybeUninit::<CanFilter>::uninit(); 4];
    let (init, _) = sockopt::can_raw_filter(&socket, &mut buf).unwrap();
    assert_eq!(init, [CanFilter::ALL]);

    let filters = [
        CanFilter::exact(CanId::standard(0x123).unwrap()),
        CanFilter::new(CanId::extended(0x1234_5600).unwrap(), 0x1fff_ff00).inverted(),
    ];
    sockopt::set_can_raw_filter(&socket, &filters).unwrap();
    let (init, _) = sockopt::can_raw_filter(&socket, &mut buf).unwrap();
    assert_eq!(init, filters);

    let mut small = [CanFilter::ALL; 1];
    match sockopt::can_raw_filter(&socket, &mut small) {
        // Older kernels return the first filters that fit.
        Ok(len) => assert_eq!(small[..len], filters[..1]),
        Err(err) => assert_eq!(err, Errno::RANGE),
    }

    let mut all = Vec::with_capacity(can::RAW_FILTER_MAX);
    let len = sockopt::can_raw_filter(&socket, spare_capacity(&mut all)).unwrap();
    assert_eq!(len, 2);
    assert_eq!(all, filters);

    sockopt::set_can_raw_filter(&socket, &[]).unwrap();
    assert_eq!(sockopt::can_raw_filter(&socket, &mut small).unwrap(), 0);
}

#[test]
fn raw_err_filter() {
    let Some(socket) = raw_socket() else {
        return;
    };

    assert_eq!(
        sockopt::can_raw_err_filter(&socket).unwrap(),
        CanErrorClass::empty()
    );
    let classes = CanErrorClass::BUSOFF | CanErrorClass::CRTL;
    sockopt::set_can_raw_err_filter(&socket, classes).unwrap();
    assert_eq!(sockopt::can_raw_err_filter(&socket).unwrap(), classes);
}

#[test]
fn raw_bools() {
    let Some(socket) = raw_socket() else {
        return;
    };

    assert!(sockopt::can_raw_loopback(&socket).unwrap());
    sockopt::set_can_raw_loopback(&socket, false).unwrap();
    assert!(!sockopt::can_raw_loopback(&socket).unwrap());

    assert!(!sockopt::can_raw_recv_own_msgs(&socket).unwrap());
    sockopt::set_can_raw_recv_own_msgs(&socket, true).unwrap();
    assert!(sockopt::can_raw_recv_own_msgs(&socket).unwrap());

    // CAN FD needs Linux 3.6.
    match sockopt::can_raw_fd_frames(&socket) {
        Ok(enabled) => assert!(!enabled),
        Err(Errno::NOPROTOOPT) => return,
        Err(err) => panic!("{err}"),
    }
    sockopt::set_can_raw_fd_frames(&socket, true).unwrap();
    assert!(sockopt::can_raw_fd_frames(&socket).unwrap());

    // Joined filters need Linux 4.1.
    match sockopt::can_raw_join_filters(&socket) {
        Ok(enabled) => assert!(!enabled),
        Err(Errno::NOPROTOOPT) => return,
        Err(err) => panic!("{err}"),
    }
    sockopt::set_can_raw_join_filters(&socket, true).unwrap();
    assert!(sockopt::can_raw_join_filters(&socket).unwrap());
}

#[test]
fn raw_xl() {
    let Some(socket) = raw_socket() else {
        return;
    };

    // CAN XL needs Linux 6.2.
    match sockopt::set_can_raw_xl_frames(&socket, true) {
        Ok(()) => {}
        Err(Errno::NOPROTOOPT) => return,
        Err(err) => panic!("{err}"),
    }
    assert!(sockopt::can_raw_xl_frames(&socket).unwrap());
    // Enabling CAN XL frames also enables CAN FD frames.
    assert!(sockopt::can_raw_fd_frames(&socket).unwrap());
    assert_eq!(
        sockopt::set_can_raw_fd_frames(&socket, false).unwrap_err(),
        Errno::INVAL
    );

    let options = CanRawVcidOptions {
        flags: CanRawVcidFlags::TX_SET | CanRawVcidFlags::RX_FILTER,
        tx_vcid: 1,
        rx_vcid: 2,
        rx_vcid_mask: 0xff,
    };
    match sockopt::set_can_raw_xl_vcid_opts(&socket, options) {
        Ok(()) => {}
        // VCID options need Linux 6.9.
        Err(Errno::NOPROTOOPT) => return,
        Err(err) => panic!("{err}"),
    }
    assert_eq!(sockopt::can_raw_xl_vcid_opts(&socket).unwrap(), options);
}

/// Open an ISO-TP socket, or return `None` if the kernel lacks ISO-TP support.
fn isotp_socket() -> Option<OwnedFd> {
    match socket_with(
        AddressFamily::CAN,
        SocketType::DGRAM,
        SocketFlags::CLOEXEC,
        Some(can::ISOTP),
    ) {
        Ok(socket) => Some(socket),
        Err(Errno::AFNOSUPPORT | Errno::PROTONOSUPPORT) => None,
        Err(err) => panic!("{err}"),
    }
}

#[test]
fn isotp_opts() {
    let Some(socket) = isotp_socket() else {
        return;
    };

    let mut options = CanIsoTpOptions {
        flags: CanIsoTpFlags::empty(),
        frame_txtime: Some(Duration::from_micros(50)),
        ext_address: 0,
        txpad_content: 0xcc,
        rxpad_content: 0xcc,
        rx_ext_address: 0,
    };
    let defaults = sockopt::can_isotp_opts(&socket).unwrap();
    // Older kernels have no default frame transmission time.
    if defaults.frame_txtime.is_none() {
        options.frame_txtime = None;
    }
    assert_eq!(defaults, options);

    options.flags = CanIsoTpFlags::EXTEND_ADDR | CanIsoTpFlags::RX_EXT_ADDR;
    options.frame_txtime = Some(Duration::ZERO);
    options.ext_address = 0x12;
    options.txpad_content = 0x55;
    options.rxpad_content = 0xaa;
    options.rx_ext_address = 0x34;
    sockopt::set_can_isotp_opts(&socket, options).unwrap();
    assert_eq!(sockopt::can_isotp_opts(&socket).unwrap(), options);

    // Without `RX_EXT_ADDR`, the kernel copies `ext_address`.
    options.flags = CanIsoTpFlags::EXTEND_ADDR;
    options.frame_txtime = None;
    sockopt::set_can_isotp_opts(&socket, options).unwrap();
    options.rx_ext_address = options.ext_address;
    assert_eq!(sockopt::can_isotp_opts(&socket).unwrap(), options);

    options.frame_txtime = Some(Duration::from_nanos(u64::from(u32::MAX) - 1));
    sockopt::set_can_isotp_opts(&socket, options).unwrap();
    assert_eq!(sockopt::can_isotp_opts(&socket).unwrap(), options);
    options.frame_txtime = Some(Duration::from_nanos(u32::MAX.into()));
    assert_eq!(
        sockopt::set_can_isotp_opts(&socket, options).unwrap_err(),
        Errno::INVAL
    );

    // The kernel keeps `SF_BROADCAST` when both broadcast flags are set. Older
    // kernels without `CF_BROADCAST` accept both.
    options.flags = CanIsoTpFlags::SF_BROADCAST | CanIsoTpFlags::CF_BROADCAST;
    options.frame_txtime = None;
    match sockopt::set_can_isotp_opts(&socket, options) {
        Ok(()) => {}
        Err(Errno::INVAL) => assert_eq!(
            sockopt::can_isotp_opts(&socket).unwrap().flags,
            CanIsoTpFlags::SF_BROADCAST
        ),
        Err(err) => panic!("{err}"),
    }
}

#[test]
fn isotp_recv_fc() {
    let Some(socket) = isotp_socket() else {
        return;
    };

    let mut options = CanIsoTpFcOptions {
        bs: 0,
        stmin: 0,
        wftmax: 0,
    };
    assert_eq!(sockopt::can_isotp_recv_fc(&socket).unwrap(), options);

    options.bs = 8;
    options.stmin = 0xf3;
    options.wftmax = 2;
    sockopt::set_can_isotp_recv_fc(&socket, options).unwrap();
    assert_eq!(sockopt::can_isotp_recv_fc(&socket).unwrap(), options);
}

#[test]
fn isotp_stmin() {
    let Some(socket) = isotp_socket() else {
        return;
    };

    assert_eq!(
        sockopt::can_isotp_tx_stmin(&socket).unwrap(),
        Duration::ZERO
    );
    assert_eq!(
        sockopt::can_isotp_rx_stmin(&socket).unwrap(),
        Duration::ZERO
    );

    let time = Duration::from_micros(300);
    sockopt::set_can_isotp_tx_stmin(&socket, time).unwrap();
    assert_eq!(sockopt::can_isotp_tx_stmin(&socket).unwrap(), time);
    sockopt::set_can_isotp_rx_stmin(&socket, 2 * time).unwrap();
    assert_eq!(sockopt::can_isotp_rx_stmin(&socket).unwrap(), 2 * time);

    let max = Duration::from_nanos(u32::MAX.into());
    sockopt::set_can_isotp_tx_stmin(&socket, max).unwrap();
    assert_eq!(sockopt::can_isotp_tx_stmin(&socket).unwrap(), max);
    let too_long = max + Duration::from_nanos(1);
    assert_eq!(
        sockopt::set_can_isotp_tx_stmin(&socket, too_long).unwrap_err(),
        Errno::INVAL
    );
    assert_eq!(
        sockopt::set_can_isotp_rx_stmin(&socket, too_long).unwrap_err(),
        Errno::INVAL
    );
}

#[test]
fn isotp_ll_opts() {
    let Some(socket) = isotp_socket() else {
        return;
    };

    let mut options = CanIsoTpLlOptions {
        mtu: can::MTU,
        tx_dl: 8,
        tx_flags: CanFdFlags::empty(),
    };
    assert_eq!(sockopt::can_isotp_ll_opts(&socket).unwrap(), options);

    options.tx_dl = 12;
    assert_eq!(
        sockopt::set_can_isotp_ll_opts(&socket, options).unwrap_err(),
        Errno::INVAL
    );

    options.mtu = can::FD_MTU;
    options.tx_dl = 64;
    options.tx_flags = CanFdFlags::BRS;
    sockopt::set_can_isotp_ll_opts(&socket, options).unwrap();
    assert_eq!(sockopt::can_isotp_ll_opts(&socket).unwrap(), options);
}

#[test]
fn isotp_bound() {
    let Some(socket) = isotp_socket() else {
        return;
    };
    let Some(interface_index) = vcan0_index(&socket) else {
        return;
    };

    let addr = SocketAddrCan::IsoTp {
        interface_index,
        rx_id: CanId::standard(0x7e8).unwrap(),
        tx_id: CanId::standard(0x7e0).unwrap(),
    };
    bind(&socket, &addr).unwrap();
    assert_eq!(
        SocketAddrCan::try_from(getsockname(&socket).unwrap()).unwrap(),
        addr
    );

    let options = sockopt::can_isotp_opts(&socket).unwrap();
    assert_eq!(
        sockopt::set_can_isotp_opts(&socket, options).unwrap_err(),
        Errno::ISCONN
    );
}

#[test]
fn raw_return_flags() {
    let (Some(sender), Some(receiver)) = (raw_socket(), raw_socket()) else {
        return;
    };
    let Some(interface_index) = vcan0_index(&sender) else {
        return;
    };
    let addr = SocketAddrCan::Raw { interface_index };
    bind(&sender, &addr).unwrap();
    bind(&receiver, &addr).unwrap();
    sockopt::set_can_raw_recv_own_msgs(&sender, true).unwrap();

    // A `struct can_frame` with ID 0x123 and 2 data bytes.
    let mut frame = [0_u8; 16];
    frame[..4].copy_from_slice(&0x123_u32.to_ne_bytes());
    frame[4] = 2;
    frame[8..10].copy_from_slice(&[0xab, 0xcd]);
    assert_eq!(send(&sender, &frame, SendFlags::empty()).unwrap(), 16);

    for (socket, flags) in [
        (&sender, ReturnFlags::CONFIRM | ReturnFlags::DONTROUTE),
        (&receiver, ReturnFlags::DONTROUTE),
    ] {
        let mut buf = [0_u8; 16];
        let msg = recvmsg(
            socket,
            &mut [IoSliceMut::new(&mut buf)],
            &mut RecvAncillaryBuffer::default(),
            RecvFlags::empty(),
        )
        .unwrap();
        assert_eq!(msg.bytes, 16);
        assert_eq!(buf, frame);
        assert_eq!(msg.flags, flags);
    }
}
