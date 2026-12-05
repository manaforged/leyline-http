use std::io;

use socket2::Socket;

use super::PROFILE;
use crate::profile::TcpProfile;

#[cfg(unix)]
fn set_int_opt_with(
    socket: &Socket,
    level: libc::c_int,
    opt: libc::c_int,
    val: libc::c_int,
    label: &'static str,
    policy: super::Policy,
) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;
    // SAFETY: `socket` is borrowed for the whole call, so its fd stays open, and `val` lives on this stack frame with its exact size passed as the option length.
    let ret = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            level,
            opt,
            &val as *const _ as *const libc::c_void,
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    let result = if ret == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    };
    policy.settle(label, result)
}

#[cfg(unix)]
fn set_int_opt(
    socket: &Socket,
    level: libc::c_int,
    opt: libc::c_int,
    val: libc::c_int,
    label: &'static str,
) -> io::Result<()> {
    set_int_opt_with(socket, level, opt, val, label, PROFILE)
}

#[cfg(target_os = "linux")]
const CPU_WORD_BYTES: usize = std::mem::size_of::<usize>();
#[cfg(target_os = "linux")]
const CPU_WORD_BITS: usize = usize::BITS as usize;
#[cfg(target_os = "linux")]
const MIN_CPU_SET_WORDS: usize = 128 / CPU_WORD_BYTES;

#[cfg(target_os = "linux")]
pub(super) fn allowed_cpus() -> Vec<usize> {
    let mut words = vec![0usize; MIN_CPU_SET_WORDS];
    loop {
        let byte_len = words.len() * CPU_WORD_BYTES;
        // SAFETY: `pid = 0` queries the calling thread's affinity into `words`, whose exact byte length is `byte_len`.
        let rc = unsafe {
            libc::sched_getaffinity(0, byte_len, words.as_mut_ptr().cast::<libc::cpu_set_t>())
        };
        if rc == 0 {
            break;
        }
        if io::Error::last_os_error().raw_os_error() == Some(libc::EINVAL) && byte_len < 8192 {
            words.resize(words.len() * 2, 0);
            continue;
        }
        return Vec::new();
    }
    let mut cpus = Vec::new();
    for (idx, &word) in words.iter().enumerate() {
        let mut bits = word;
        while bits != 0 {
            let tz = bits.trailing_zeros() as usize;
            cpus.push(idx * CPU_WORD_BITS + tz);
            bits &= bits - 1;
        }
    }
    cpus
}

#[cfg(target_os = "linux")]
pub(super) fn pin_to_cpu(cpu: usize) {
    let word_idx = cpu / CPU_WORD_BITS;
    let mut words = vec![0usize; MIN_CPU_SET_WORDS.max(word_idx + 1)];
    words[word_idx] = 1usize << (cpu % CPU_WORD_BITS);
    let byte_len = words.len() * CPU_WORD_BYTES;
    // SAFETY: `words` is a valid aligned bitset of `byte_len` bytes with only `cpu` set.
    let rc =
        unsafe { libc::sched_setaffinity(0, byte_len, words.as_ptr().cast::<libc::cpu_set_t>()) };
    if rc != 0 {
        tracing::debug!(
            target: "leyline::cores",
            cpu,
            error = %io::Error::last_os_error(),
            "failed to pin worker thread"
        );
    }
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TcpMetrics {
    pub(crate) rtt: std::time::Duration,
    pub(crate) rtt_var: std::time::Duration,
    pub(crate) cwnd: u32,
    pub(crate) retransmits: u32,
}

#[cfg(target_os = "linux")]
pub(crate) fn tcp_info(fd: std::os::fd::RawFd) -> Option<TcpMetrics> {
    // SAFETY: `libc::tcp_info` is a plain C struct of integer fields where all-zero is valid.
    let mut info: libc::tcp_info = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::tcp_info>() as libc::socklen_t;
    // SAFETY: `fd` belongs to a live socket borrowed by the caller, and `info` is valid for `len` bytes.
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::IPPROTO_TCP,
            libc::TCP_INFO,
            (&mut info as *mut libc::tcp_info).cast::<libc::c_void>(),
            &mut len,
        )
    };
    let min_len =
        std::mem::offset_of!(libc::tcp_info, tcpi_total_retrans) + std::mem::size_of::<u32>();
    if rc != 0 || (len as usize) < min_len {
        return None;
    }
    Some(TcpMetrics {
        rtt: std::time::Duration::from_micros(u64::from(info.tcpi_rtt)),
        rtt_var: std::time::Duration::from_micros(u64::from(info.tcpi_rttvar)),
        cwnd: info.tcpi_snd_cwnd,
        retransmits: info.tcpi_total_retrans,
    })
}

#[cfg(target_os = "linux")]
pub(super) fn rearm_quickack(fd: std::os::fd::RawFd) {
    let val: libc::c_int = 1;
    // SAFETY: `fd` belongs to the live socket owned by the caller's stream for this call, and `val` is a stack-local `c_int` with its exact size passed.
    unsafe {
        let _ = libc::setsockopt(
            fd,
            libc::IPPROTO_TCP,
            libc::TCP_QUICKACK,
            &val as *const _ as *const libc::c_void,
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
}

#[cfg(target_os = "linux")]
pub(super) fn apply_low_latency(socket: &Socket, options: &super::SocketOptions) -> io::Result<()> {
    let policy = super::Policy::unsupported(options.strict);
    if let Some(on) = options.tcp_quickack {
        set_int_opt_with(
            socket,
            libc::IPPROTO_TCP,
            libc::TCP_QUICKACK,
            libc::c_int::from(on),
            "TCP_QUICKACK",
            policy,
        )?;
    }
    if let Some(dur) = options.tcp_busy_poll {
        let micros = super::SocketOptions::busy_poll_micros(dur).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                super::SocketOptions::BUSY_POLL_RANGE_ERR,
            )
        })?;
        set_int_opt_with(
            socket,
            libc::SOL_SOCKET,
            libc::SO_BUSY_POLL,
            micros,
            "SO_BUSY_POLL",
            policy,
        )?;
        const SO_PREFER_BUSY_POLL: libc::c_int = 69;
        const SO_BUSY_POLL_BUDGET: libc::c_int = 70;
        const BUSY_POLL_BUDGET: libc::c_int = 64;
        drop(set_int_opt(
            socket,
            libc::SOL_SOCKET,
            SO_PREFER_BUSY_POLL,
            1,
            "SO_PREFER_BUSY_POLL",
        ));
        drop(set_int_opt(
            socket,
            libc::SOL_SOCKET,
            SO_BUSY_POLL_BUDGET,
            BUSY_POLL_BUDGET,
            "SO_BUSY_POLL_BUDGET",
        ));
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub(super) fn apply_low_latency(
    _socket: &Socket,
    options: &super::SocketOptions,
) -> io::Result<()> {
    let policy = super::Policy::unsupported(options.strict);
    if options.tcp_quickack.is_some() {
        super::settle_unsupported_option(policy, "tcp_quickack")?;
    }
    if options.tcp_busy_poll.is_some() {
        super::settle_unsupported_option(policy, "tcp_busy_poll")?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub(super) fn apply(socket: &Socket, profile: &TcpProfile, is_v6: bool) -> io::Result<()> {
    if profile.mss > 0 {
        set_int_opt(
            socket,
            libc::IPPROTO_TCP,
            libc::TCP_MAXSEG,
            profile.mss as libc::c_int,
            "TCP_MAXSEG",
        )?;
    }

    if profile.df {
        let (level, opt, label) = if is_v6 {
            (
                libc::IPPROTO_IPV6,
                libc::IPV6_MTU_DISCOVER,
                "IPV6_MTU_DISCOVER",
            )
        } else {
            (libc::IPPROTO_IP, libc::IP_MTU_DISCOVER, "IP_MTU_DISCOVER")
        };
        set_int_opt(socket, level, opt, 2, label)?;
    }

    if profile.window_scale > 0 {
        const TCP_WINDOW_CLAMP: libc::c_int = 10;
        let clamp = (profile.window_size as u64)
            .checked_shl(profile.window_scale)
            .unwrap_or(u32::MAX as u64)
            .min(i32::MAX as u64) as libc::c_int;
        set_int_opt(
            socket,
            libc::IPPROTO_TCP,
            TCP_WINDOW_CLAMP,
            clamp,
            "TCP_WINDOW_CLAMP",
        )?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub(super) fn apply(socket: &Socket, profile: &TcpProfile, is_v6: bool) -> io::Result<()> {
    if profile.df {
        let (level, opt, label) = if is_v6 {
            (libc::IPPROTO_IPV6, 62, "IPV6_DONTFRAG")
        } else {
            (libc::IPPROTO_IP, 28, "IP_DONTFRAG")
        };
        set_int_opt(socket, level, opt, 1, label)?;
    }
    Ok(())
}

#[cfg(target_os = "windows")]
pub(super) fn apply(socket: &Socket, profile: &TcpProfile, is_v6: bool) -> io::Result<()> {
    use std::os::windows::io::AsRawSocket;

    if profile.df {
        unsafe extern "system" {
            fn setsockopt(
                s: usize,
                level: i32,
                optname: i32,
                optval: *const u8,
                optlen: i32,
            ) -> i32;
        }
        let (level, optname, label) = if is_v6 {
            (41, 14, "IPV6_DONTFRAG")
        } else {
            (0, 14, "IP_DONTFRAGMENT")
        };
        let val: u32 = 1;
        // SAFETY: `socket` is a live `Socket`, so `as_raw_socket()` is a valid open SOCKET handle for the duration of this call. `val` is a stack-local u32 that outlives the call, and the passed length is exactly sizeof(u32).
        let ret = unsafe {
            setsockopt(
                socket.as_raw_socket() as usize,
                level,
                optname,
                &val as *const u32 as *const u8,
                std::mem::size_of::<u32>() as i32,
            )
        };
        let result = if ret == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        };
        PROFILE.settle(label, result)?;
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
pub(super) fn apply(_socket: &Socket, _profile: &TcpProfile, _is_v6: bool) -> io::Result<()> {
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "android", target_os = "fuchsia"))]
pub(super) fn bind_interface(socket: &Socket, name: &str, _is_v6: bool) -> io::Result<()> {
    super::SocketOptions::validate_interface_name(name)?;
    socket.bind_device(Some(name.as_bytes())).map_err(|err| {
        if err.raw_os_error() == Some(libc::ENODEV) {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("unknown network interface `{name}`"),
            )
        } else if err.raw_os_error() == Some(libc::EINVAL) {
            super::SocketOptions::invalid_interface_name(name)
        } else {
            err
        }
    })
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "tvos",
    target_os = "watchos",
    target_os = "visionos"
))]
pub(super) fn bind_interface(socket: &Socket, name: &str, is_v6: bool) -> io::Result<()> {
    super::SocketOptions::validate_interface_name(name)?;
    let c_name = std::ffi::CString::new(name)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
    // SAFETY: `c_name` is a valid NUL-terminated C string for the duration of this call.
    let index = unsafe { libc::if_nametoindex(c_name.as_ptr()) };
    let Some(index) = std::num::NonZeroU32::new(index) else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("unknown network interface `{name}`"),
        ));
    };
    if is_v6 {
        socket.bind_device_by_index_v6(Some(index))
    } else {
        socket.bind_device_by_index_v4(Some(index))
    }
}

#[cfg(all(feature = "http3", target_os = "linux"))]
pub(super) fn try_send_udp_batch(
    socket: &tokio::net::UdpSocket,
    buf: &[u8],
    lens: &[usize],
) -> io::Result<usize> {
    use std::os::fd::AsRawFd;

    let count = lens.len().min(super::MAX_UDP_BATCH);
    if count == 0 {
        return Ok(0);
    }
    let mut iovecs = [libc::iovec {
        iov_base: std::ptr::null_mut(),
        iov_len: 0,
    }; super::MAX_UDP_BATCH];
    // SAFETY: libc::mmsghdr is a plain C struct where zero-initialization is a valid empty header.
    let mut msgs: [libc::mmsghdr; super::MAX_UDP_BATCH] = unsafe { std::mem::zeroed() };
    let mut offset = 0usize;
    for (i, &len) in lens[..count].iter().enumerate() {
        let slice = &buf[offset..offset + len];
        offset += len;
        iovecs[i] = libc::iovec {
            iov_base: slice.as_ptr().cast_mut().cast::<libc::c_void>(),
            iov_len: len,
        };
        msgs[i].msg_hdr.msg_iov = &raw mut iovecs[i];
        msgs[i].msg_hdr.msg_iovlen = 1;
    }
    let n_msgs = u32::try_from(count).unwrap_or(u32::MAX);
    socket.try_io(tokio::io::Interest::WRITABLE, || {
        // SAFETY: fd is valid for this borrow, msgs[..count] and iovecs[..count] point to live slices in buf, and sendmmsg reads at most count entries.
        let ret = unsafe {
            libc::sendmmsg(
                socket.as_raw_fd(),
                msgs.as_mut_ptr(),
                n_msgs,
                libc::MSG_DONTWAIT,
            )
        };
        if ret < 0 {
            return Err(io::Error::last_os_error());
        }
        if ret == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "sendmmsg sent zero messages",
            ));
        }
        Ok(usize::try_from(ret).unwrap_or(0))
    })
}

#[cfg(all(feature = "http3", target_os = "linux"))]
pub(super) fn try_send_udp_gso(
    socket: &tokio::net::UdpSocket,
    buf: &[u8],
    segment_size: u16,
) -> io::Result<usize> {
    use std::os::fd::AsRawFd;

    const UDP_SEGMENT: libc::c_int = 103;
    const CTRL_CAP: usize = 32;
    #[repr(C)]
    union ControlBuf {
        bytes: [u8; CTRL_CAP],
        _align: libc::cmsghdr,
    }

    if buf.is_empty() || segment_size == 0 {
        return Ok(0);
    }
    let mut iov = libc::iovec {
        iov_base: buf.as_ptr().cast_mut().cast::<libc::c_void>(),
        iov_len: buf.len(),
    };
    let mut ctrl = ControlBuf {
        bytes: [0u8; CTRL_CAP],
    };
    // SAFETY: CMSG_SPACE and CMSG_LEN are pure size calculations for a u16 payload.
    let (ctrl_space, ctrl_len) = unsafe {
        (
            libc::CMSG_SPACE(std::mem::size_of::<u16>() as libc::c_uint),
            libc::CMSG_LEN(std::mem::size_of::<u16>() as libc::c_uint),
        )
    };
    debug_assert!((ctrl_space as usize) <= CTRL_CAP);

    // SAFETY: libc::msghdr is a plain C struct where zero-initialization is valid.
    let mut hdr: libc::msghdr = unsafe { std::mem::zeroed() };
    hdr.msg_iov = &raw mut iov;
    hdr.msg_iovlen = 1;
    hdr.msg_control = (&raw mut ctrl).cast::<libc::c_void>();
    hdr.msg_controllen = ctrl_space as _;

    // SAFETY: `hdr.msg_control` points to an aligned `ControlBuf` of at least `ctrl_space` bytes, so `CMSG_FIRSTHDR` returns a valid pointer to write the `UDP_SEGMENT` u16 option.
    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&hdr);
        (*cmsg).cmsg_level = libc::SOL_UDP;
        (*cmsg).cmsg_type = UDP_SEGMENT;
        (*cmsg).cmsg_len = ctrl_len as _;
        std::ptr::write_unaligned(libc::CMSG_DATA(cmsg).cast::<u16>(), segment_size);
    }

    socket.try_io(tokio::io::Interest::WRITABLE, || {
        // SAFETY: fd is valid for this borrow, `hdr` points to live `iov` and `ctrl` on this stack frame, and `buf` outlives the syscall.
        let ret = unsafe { libc::sendmsg(socket.as_raw_fd(), &hdr, libc::MSG_DONTWAIT) };
        if ret < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(usize::try_from(ret).unwrap_or(0))
    })
}

#[cfg(all(feature = "http3", target_os = "linux"))]
pub(super) fn try_recv_udp_batch(
    socket: &tokio::net::UdpSocket,
    buf: &mut [u8],
    slot_len: usize,
    lens: &mut [usize],
) -> io::Result<usize> {
    use std::os::fd::AsRawFd;

    let count = lens
        .len()
        .min(super::MAX_UDP_BATCH)
        .min(buf.len().checked_div(slot_len).unwrap_or(0));
    if count == 0 {
        return Ok(0);
    }
    let mut iovecs = [libc::iovec {
        iov_base: std::ptr::null_mut(),
        iov_len: 0,
    }; super::MAX_UDP_BATCH];
    // SAFETY: libc::mmsghdr is a plain C struct where zero-initialization is a valid empty header.
    let mut msgs: [libc::mmsghdr; super::MAX_UDP_BATCH] = unsafe { std::mem::zeroed() };
    let base = buf.as_mut_ptr();
    for i in 0..count {
        // SAFETY: `i * slot_len + slot_len <= buf.len()` because `count <= buf.len() / slot_len`, and slots are disjoint.
        let slot_ptr = unsafe { base.add(i * slot_len) };
        iovecs[i] = libc::iovec {
            iov_base: slot_ptr.cast::<libc::c_void>(),
            iov_len: slot_len,
        };
        msgs[i].msg_hdr.msg_iov = &raw mut iovecs[i];
        msgs[i].msg_hdr.msg_iovlen = 1;
    }
    let n_msgs = u32::try_from(count).unwrap_or(u32::MAX);
    let received = socket.try_io(tokio::io::Interest::READABLE, || {
        // SAFETY: fd is valid for this borrow, msgs[..count] and iovecs[..count] point to disjoint writable slices in buf, and recvmmsg writes at most count entries.
        let ret = unsafe {
            libc::recvmmsg(
                socket.as_raw_fd(),
                msgs.as_mut_ptr(),
                n_msgs,
                libc::MSG_DONTWAIT,
                std::ptr::null_mut(),
            )
        };
        if ret < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(usize::try_from(ret).unwrap_or(0))
    })?;
    for i in 0..received {
        lens[i] = if (msgs[i].msg_hdr.msg_flags & libc::MSG_TRUNC) != 0 {
            usize::MAX
        } else {
            msgs[i].msg_len as usize
        };
    }
    Ok(received)
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "fuchsia",
    target_os = "macos",
    target_os = "ios",
    target_os = "tvos",
    target_os = "watchos",
    target_os = "visionos"
)))]
pub(super) fn bind_interface(_socket: &Socket, _name: &str, _is_v6: bool) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "binding sockets to a network interface is not supported on this platform",
    ))
}
