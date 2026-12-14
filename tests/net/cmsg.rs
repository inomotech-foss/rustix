#[cfg(feature = "pipe")]
#[test]
fn test_empty_buffers() {
    use rustix::fd::AsFd as _;
    use rustix::net::{RecvAncillaryBuffer, SendAncillaryBuffer, SendAncillaryMessage};
    use rustix::pipe::pipe;

    let (_read_end, write_end) = pipe().unwrap();
    let we = [write_end.as_fd()];

    let mut cmsg_buffer = SendAncillaryBuffer::new(&mut []);
    let msg = SendAncillaryMessage::ScmRights(&we);
    assert!(!cmsg_buffer.push(msg));

    let mut cmsg_buffer = SendAncillaryBuffer::default();
    let msg = SendAncillaryMessage::ScmRights(&we);
    assert!(!cmsg_buffer.push(msg));

    let mut cmsg_buffer = RecvAncillaryBuffer::new(&mut []);
    assert!(cmsg_buffer.drain().next().is_none());

    let mut cmsg_buffer = RecvAncillaryBuffer::default();
    assert!(cmsg_buffer.drain().next().is_none());
}

#[test]
fn test_buffer_sizes() {
    use rustix::cmsg_space;

    assert!(cmsg_space!(ScmRights(0)) > 0);
    assert!(cmsg_space!(ScmRights(1)) >= cmsg_space!(ScmRights(0)));
    assert!(cmsg_space!(ScmRights(2)) < cmsg_space!(ScmRights(1), ScmRights(1)));
    assert!(cmsg_space!(ScmRights(1)) * 2 >= cmsg_space!(ScmRights(1), ScmRights(1)));
    assert!(cmsg_space!(ScmRights(1), ScmRights(0)) >= cmsg_space!(ScmRights(1)));
}

/// Test that receiving more `SCM_RIGHTS` file descriptors than fit in the
/// ancillary buffer doesn't panic and doesn't produce descriptors from
/// outside the buffer.
///
/// Linux truncates the control data and adjusts `cmsg_len` to match, but
/// macOS truncates the data and leaves `cmsg_len` holding the untruncated
/// length, so the parsing code has to be prepared for a `cmsg_len` that runs
/// past the end of the buffer.
///
/// Platforms report the truncation with `CTRUNC`, but not all of the
/// environments rustix's CI runs in do, so this doesn't check for it.
#[test]
fn test_truncated_scm_rights() {
    use rustix::fd::{AsFd, OwnedFd};
    use rustix::io::{IoSlice, IoSliceMut};
    use rustix::net::{
        recvmsg, sendmsg, socket, socketpair, AddressFamily, RecvAncillaryBuffer,
        RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer, SendAncillaryMessage, SendFlags,
        SocketFlags, SocketType,
    };
    use std::mem::MaybeUninit;

    /// The number of file descriptors to send.
    const NUM_FDS: usize = 16;
    /// The number of file descriptors the receive buffer has room for.
    const NUM_SLOTS: usize = 5;

    crate::init();

    let (send_sock, recv_sock) = socketpair(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::empty(),
        None,
    )
    .unwrap();

    // Make some file descriptors to send.
    let fds: Vec<OwnedFd> = (0..NUM_FDS)
        .map(|_| socket(AddressFamily::UNIX, SocketType::STREAM, None).unwrap())
        .collect();
    let borrowed: Vec<_> = fds.iter().map(AsFd::as_fd).collect();

    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(NUM_FDS))];
    let mut cmsg_buffer = SendAncillaryBuffer::new(space.as_mut_slice());
    assert!(cmsg_buffer.push(SendAncillaryMessage::ScmRights(&borrowed)));

    sendmsg(
        &send_sock,
        &[IoSlice::new(b"hello")],
        &mut cmsg_buffer,
        SendFlags::empty(),
    )
    .unwrap();

    // Receive into a buffer with room for only `NUM_SLOTS` file descriptors.
    let mut cmsg_space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(NUM_SLOTS))];
    let mut cmsg_buffer = RecvAncillaryBuffer::new(cmsg_space.as_mut_slice());

    let mut buffer = [0_u8; 5];
    let result = recvmsg(
        &recv_sock,
        &mut [IoSliceMut::new(&mut buffer)],
        &mut cmsg_buffer,
        RecvFlags::empty(),
    )
    .unwrap();

    assert_eq!(result.bytes, 5);
    assert_eq!(&buffer, b"hello");

    // Draining the buffer shouldn't panic.
    let mut received = Vec::new();
    for msg in cmsg_buffer.drain() {
        match msg {
            RecvAncillaryMessage::ScmRights(rights) => received.extend(rights),
            _ => panic!("unexpected ancillary message"),
        }
    }

    // Platforms deliver differing amounts of a truncated control message —
    // Linux fills the buffer, FreeBSD delivers none of it — so don't assume
    // how many descriptors come back. Do require that the message was
    // truncated, and that every descriptor that did come back is one of the
    // sockets that was sent, rather than something read from past the end of
    // the buffer.
    assert!(received.len() < NUM_FDS);
    for fd in &received {
        assert_eq!(
            rustix::net::sockopt::socket_type(fd).unwrap(),
            SocketType::STREAM
        );
    }

    // Dropping the buffer drains it again; that shouldn't panic either.
    drop(cmsg_buffer);
}

/// Test that `recvmsg` reports dropped packets with `SO_RXQ_OVFL`.
#[cfg(linux_kernel)]
#[test]
fn test_rxq_ovfl() {
    use rustix::io::{Errno, IoSliceMut};
    use rustix::net::sockopt::Timeout;
    use rustix::net::{
        bind, getsockname, recv, recvmsg, sendto, socket, sockopt, AddressFamily,
        RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendFlags, SocketType,
    };
    use std::mem::MaybeUninit;
    use std::net::{Ipv4Addr, SocketAddrV4};
    use std::time::Duration;

    /// The number of packets to send, far more than the receive buffer holds.
    const NUM_PACKETS: u32 = 64;

    crate::init();

    let recv_sock = socket(AddressFamily::INET, SocketType::DGRAM, None).unwrap();
    bind(&recv_sock, &SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
    let addr = getsockname(&recv_sock).unwrap();
    sockopt::set_socket_recv_buffer_size(&recv_sock, 0).unwrap();
    match sockopt::set_socket_rxq_ovfl(&recv_sock, true) {
        Ok(()) => {}
        // qemu-user doesn't support this option.
        Err(Errno::NOPROTOOPT) => return,
        Err(err) => panic!("{err}"),
    }

    let send_sock = socket(AddressFamily::INET, SocketType::DGRAM, None).unwrap();
    let packet = [0_u8; 1024];
    for _ in 0..NUM_PACKETS {
        sendto(&send_sock, &packet, SendFlags::empty(), &addr).unwrap();
    }

    // The packets queued before the first drop have no drop count.
    let mut buffer = [0_u8; 1024];
    loop {
        match recv(&recv_sock, &mut buffer, RecvFlags::DONTWAIT) {
            Ok(_) => {}
            Err(Errno::AGAIN) => break,
            Err(err) => panic!("{err}"),
        }
    }

    // Later packets carry the drop count. Delivery can lag behind `sendto`,
    // so older packets may arrive first.
    sendto(&send_sock, &packet, SendFlags::empty(), &addr).unwrap();
    sockopt::set_socket_timeout(&recv_sock, Timeout::Recv, Some(Duration::from_secs(5))).unwrap();
    let mut cmsg_space = [MaybeUninit::uninit(); rustix::cmsg_space!(RxqOvfl(1))];
    let drops = loop {
        let mut cmsg_buffer = RecvAncillaryBuffer::new(cmsg_space.as_mut_slice());
        recvmsg(
            &recv_sock,
            &mut [IoSliceMut::new(&mut buffer)],
            &mut cmsg_buffer,
            RecvFlags::empty(),
        )
        .expect("no SO_RXQ_OVFL message");
        let drops = cmsg_buffer.drain().find_map(|msg| match msg {
            RecvAncillaryMessage::RxqOvfl(drops) => Some(drops),
            _ => None,
        });
        if let Some(drops) = drops {
            break drops;
        }
    };
    assert!((1..NUM_PACKETS).contains(&drops), "{drops}");
}

/// Test that `recvmsg` reports receive times with `SO_TIMESTAMP` and
/// `SO_TIMESTAMPNS`.
#[cfg(linux_raw_dep)]
#[test]
fn test_timestamp() {
    use rustix::io::{Errno, IoSliceMut};
    use rustix::net::{
        bind, getsockname, recvmsg, sendto, socket, sockopt, AddressFamily, RecvAncillaryBuffer,
        RecvAncillaryMessage, RecvFlags, SendFlags, SocketType,
    };
    use std::mem::MaybeUninit;
    use std::net::{Ipv4Addr, SocketAddrV4};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    crate::init();

    let recv_sock = socket(AddressFamily::INET, SocketType::DGRAM, None).unwrap();
    bind(&recv_sock, &SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
    let addr = getsockname(&recv_sock).unwrap();
    let send_sock = socket(AddressFamily::INET, SocketType::DGRAM, None).unwrap();

    let receive = |nanos: bool| {
        let before = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        sendto(&send_sock, b"x", SendFlags::empty(), &addr).unwrap();
        let mut buffer = [0_u8; 1];
        let mut cmsg_space =
            [MaybeUninit::uninit(); rustix::cmsg_space!(ScmTimestamp(1), ScmTimestampns(1))];
        let mut cmsg_buffer = RecvAncillaryBuffer::new(cmsg_space.as_mut_slice());
        recvmsg(
            &recv_sock,
            &mut [IoSliceMut::new(&mut buffer)],
            &mut cmsg_buffer,
            RecvFlags::empty(),
        )
        .unwrap();
        let after = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let time = cmsg_buffer
            .drain()
            .find_map(|msg| match msg {
                RecvAncillaryMessage::ScmTimestamp(time) if !nanos => Some(time),
                RecvAncillaryMessage::ScmTimestampns(time) if nanos => Some(time),
                _ => None,
            })
            .expect("no timestamp message");
        let time = Duration::new(time.tv_sec as u64, time.tv_nsec as u32);
        // `SO_TIMESTAMP` rounds down to microseconds.
        assert!(
            before - Duration::from_micros(1) <= time,
            "{before:?} {time:?}"
        );
        assert!(time <= after, "{time:?} {after:?}");
    };

    sockopt::set_socket_timestamp(&recv_sock, true).unwrap();
    receive(false);

    match sockopt::set_socket_timestampns(&recv_sock, true) {
        Ok(()) => {}
        // qemu-user doesn't support this option.
        Err(Errno::NOPROTOOPT) => return,
        Err(err) => panic!("{err}"),
    }
    receive(true);
}

/// Test that `recvmsg` reports software receive timestamps with
/// `SO_TIMESTAMPING`.
#[cfg(linux_raw_dep)]
#[test]
fn test_timestamping_rx() {
    use rustix::io::{Errno, IoSliceMut};
    use rustix::net::{
        bind, getsockname, recvmsg, sendto, socket, sockopt, AddressFamily, RecvAncillaryBuffer,
        RecvAncillaryMessage, RecvFlags, SendFlags, SocketType, TimestampingFlags,
    };
    use std::mem::MaybeUninit;
    use std::net::{Ipv4Addr, SocketAddrV4};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    crate::init();

    let recv_sock = socket(AddressFamily::INET, SocketType::DGRAM, None).unwrap();
    bind(&recv_sock, &SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
    let addr = getsockname(&recv_sock).unwrap();
    let flags = TimestampingFlags::SOFTWARE | TimestampingFlags::RX_SOFTWARE;
    match sockopt::set_socket_timestamping(&recv_sock, flags, 0) {
        Ok(()) => {}
        // qemu-user doesn't support this option.
        Err(Errno::NOPROTOOPT) => return,
        Err(err) => panic!("{err}"),
    }

    // Linux enables receive timestamps in the background, so the first
    // packets may not have one.
    let send_sock = socket(AddressFamily::INET, SocketType::DGRAM, None).unwrap();
    let (before, timestamps, after) = (0..500)
        .find_map(|_| {
            let before = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
            sendto(&send_sock, b"x", SendFlags::empty(), &addr).unwrap();
            let mut buffer = [0_u8; 1];
            let mut cmsg_space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmTimestamping(1))];
            let mut cmsg_buffer = RecvAncillaryBuffer::new(cmsg_space.as_mut_slice());
            recvmsg(
                &recv_sock,
                &mut [IoSliceMut::new(&mut buffer)],
                &mut cmsg_buffer,
                RecvFlags::empty(),
            )
            .unwrap();
            let after = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
            let timestamps = cmsg_buffer.drain().find_map(|msg| match msg {
                RecvAncillaryMessage::ScmTimestamping(timestamps) => Some(timestamps),
                _ => None,
            });
            if timestamps.is_none() {
                std::thread::sleep(Duration::from_millis(10));
            }
            Some((before, timestamps?, after))
        })
        .expect("no SCM_TIMESTAMPING message");
    assert_eq!(timestamps.hardware, None);
    let time = timestamps.software.unwrap();
    let time = Duration::new(time.tv_sec as u64, time.tv_nsec as u32);
    assert!(before <= time, "{before:?} {time:?}");
    assert!(time <= after, "{time:?} {after:?}");
}

/// Test that sent packets report software transmit timestamps on the error
/// queue, requested with a `SO_TIMESTAMPING` control message.
#[cfg(linux_raw_dep)]
#[test]
fn test_timestamping_tx() {
    use rustix::io::{Errno, IoSlice};
    use rustix::net::{
        bind, getsockname, recvmsg, sendmsg_addr, socket, sockopt, AddressFamily,
        ExtendedErrorOrigin, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags,
        SendAncillaryBuffer, SendAncillaryMessage, SendFlags, SocketType, TimestampingFlags,
        TimestampingStage, TxTimeError, TxTimestamp,
    };
    use std::mem::MaybeUninit;
    use std::net::{Ipv4Addr, SocketAddrV4};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    crate::init();

    let recv_sock = socket(AddressFamily::INET, SocketType::DGRAM, None).unwrap();
    bind(&recv_sock, &SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
    let addr = getsockname(&recv_sock).unwrap();

    let send_sock = socket(AddressFamily::INET, SocketType::DGRAM, None).unwrap();
    let flags =
        TimestampingFlags::SOFTWARE | TimestampingFlags::OPT_TSONLY | TimestampingFlags::OPT_ID;
    match sockopt::set_socket_timestamping(&send_sock, flags, 0) {
        Ok(()) => {}
        // qemu-user doesn't support this option.
        Err(Errno::NOPROTOOPT) => return,
        Err(err) => panic!("{err}"),
    }

    let before = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    for _ in 0..2 {
        let mut send_space = [MaybeUninit::uninit(); rustix::cmsg_space!(Timestamping(1))];
        let mut send_buffer = SendAncillaryBuffer::new(send_space.as_mut_slice());
        assert!(send_buffer.push(SendAncillaryMessage::Timestamping(
            TimestampingFlags::TX_SOFTWARE
        )));
        sendmsg_addr(
            &send_sock,
            &addr,
            &[IoSlice::new(b"x")],
            &mut send_buffer,
            SendFlags::empty(),
        )
        .unwrap();
    }

    for expected_key in 0..2 {
        let mut cmsg_space =
            [MaybeUninit::uninit(); rustix::cmsg_space!(ScmTimestamping(1), ExtendedError(1))];
        let (timestamps, err) = (0..500)
            .find_map(|_| {
                let mut cmsg_buffer = RecvAncillaryBuffer::new(cmsg_space.as_mut_slice());
                match recvmsg(
                    &send_sock,
                    &mut [],
                    &mut cmsg_buffer,
                    RecvFlags::ERRQUEUE | RecvFlags::DONTWAIT,
                ) {
                    Ok(_) => {}
                    Err(Errno::AGAIN) => {
                        std::thread::sleep(Duration::from_millis(10));
                        return None;
                    }
                    Err(err) => panic!("{err}"),
                }
                let mut timestamps = None;
                let mut err = None;
                for msg in cmsg_buffer.drain() {
                    match msg {
                        RecvAncillaryMessage::ScmTimestamping(msg) => timestamps = Some(msg),
                        RecvAncillaryMessage::ExtendedError(msg) => err = Some(msg),
                        _ => {}
                    }
                }
                Some((
                    timestamps.expect("no SCM_TIMESTAMPING message"),
                    err.expect("no IP_RECVERR message"),
                ))
            })
            .expect("no error queue message");
        let after = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();

        assert_eq!(timestamps.hardware, None);
        let time = timestamps.software.unwrap();
        let time = Duration::new(time.tv_sec as u64, time.tv_nsec as u32);
        assert!(before <= time, "{before:?} {time:?}");
        assert!(time <= after, "{time:?} {after:?}");

        assert_eq!(err.errno(), Some(Errno::NOMSG));
        assert_eq!(err.origin(), ExtendedErrorOrigin::TIMESTAMPING);
        assert_eq!(err.offender(), None);
        assert_eq!(TxTimeError::try_from(err.clone()), Err(Errno::INVAL));
        assert_eq!(
            TxTimestamp::try_from(err),
            Ok(TxTimestamp {
                stage: TimestampingStage::SND,
                key: expected_key,
            })
        );
    }
}

#[cfg(linux_raw_dep)]
#[test]
fn test_extended_error_icmp() {
    use rustix::io::Errno;
    use rustix::net::{
        bind, connect, getsockname, recvmsg, send, socket, sockopt, AddressFamily,
        ExtendedErrorOrigin, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendFlags,
        SocketAddrAny, SocketType,
    };
    use std::mem::MaybeUninit;
    use std::net::{Ipv4Addr, SocketAddrV4};
    use std::time::Duration;

    crate::init();

    // Find a port that nothing listens on.
    let closed = socket(AddressFamily::INET, SocketType::DGRAM, None).unwrap();
    bind(&closed, &SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
    let addr = getsockname(&closed).unwrap();
    drop(closed);

    let sock = socket(AddressFamily::INET, SocketType::DGRAM, None).unwrap();
    sockopt::set_ip_recverr(&sock, true).unwrap();
    connect(&sock, &addr).unwrap();
    send(&sock, b"x", SendFlags::empty()).unwrap();

    let mut cmsg_space = [MaybeUninit::uninit(); rustix::cmsg_space!(ExtendedError(1))];
    let err = (0..500)
        .find_map(|_| {
            let mut cmsg_buffer = RecvAncillaryBuffer::new(cmsg_space.as_mut_slice());
            match recvmsg(
                &sock,
                &mut [],
                &mut cmsg_buffer,
                RecvFlags::ERRQUEUE | RecvFlags::DONTWAIT,
            ) {
                Ok(_) => {}
                Err(Errno::AGAIN) => {
                    std::thread::sleep(Duration::from_millis(10));
                    return None;
                }
                Err(err) => panic!("{err}"),
            }
            cmsg_buffer.drain().find_map(|msg| match msg {
                RecvAncillaryMessage::ExtendedError(err) => Some(err),
                _ => None,
            })
        })
        .expect("no IP_RECVERR message");

    // ICMP destination unreachable, port unreachable.
    assert_eq!(err.errno(), Some(Errno::CONNREFUSED));
    assert_eq!(err.origin(), ExtendedErrorOrigin::ICMP);
    assert_eq!(err.type_(), 3);
    assert_eq!(err.code(), 3);
    let offender = SocketAddrAny::from(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    assert_eq!(err.offender(), Some(&offender));
}
