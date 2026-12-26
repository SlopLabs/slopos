use slopos_abi::Errno;
use slopos_abi::file_ops::FileKind;
use slopos_abi::io::{IoBufRead, IoBufWrite};
use slopos_abi::net::{
    AF_INET, AF_UNIX, IPPROTO_ICMP, IPPROTO_UDP, SOCK_CLOEXEC, SOCK_DGRAM, SOCK_MAX, SOCK_NONBLOCK,
    SOCK_STREAM, SOCK_TYPE_MASK, SockAddrIn,
};
use slopos_abi::syscall::{
    IPPROTO_TCP, MSG_NOSIGNAL, MsgHdr, SCM_MAX_FDS, SO_ERROR, SO_PEERCRED, SO_PEERPACKAGE,
    SO_PEERPIDFD, SO_PEERPROGRAM, SOL_SLOPOS, SOL_SOCKET, UCred,
};
use slopos_abi::unix::SockAddrUn;
use slopos_fs::fileio::FdTable;
use slopos_mm::user_copy::{
    copy_bytes_from_user, copy_bytes_to_user, copy_from_user, copy_to_user,
};
use slopos_mm::user_msghdr::{msg_iovec_buf, scm_rights_fds};
use slopos_net::types::{Ipv4Addr, Port, SockAddr};
use slopos_net::unix_socket::SocketHandle;
use slopos_net::{dns, socket, unix_socket, unix_socket_file_ops};
use slopos_ostd::KVec;
use slopos_ostd::process::{Identity, Program};
use slopos_ostd::user::ptr::{UserBytes as OstdUserBytes, UserPtr as OstdUserPtr};

use crate::syscall::args::{Fd, UserBytes, UserPtr};
use crate::syscall::common::{errno_from_neg, errno_from_neg64};
use crate::syscall::fs::path_handlers::raise_sigpipe_on_epipe;

fn rc_i32_to_unit(rc: i32) -> Result<(), Errno> {
    if rc < 0 {
        Err(errno_from_neg(rc))
    } else {
        Ok(())
    }
}

fn rc_i32_to_u64(rc: i32) -> Result<u64, Errno> {
    if rc < 0 {
        Err(errno_from_neg(rc))
    } else {
        Ok(rc as u64)
    }
}

fn rc_i64_to_u64(rc: i64) -> Result<u64, Errno> {
    if rc < 0 {
        Err(errno_from_neg64(rc))
    } else {
        Ok(rc as u64)
    }
}

/// Socket fd lookup result: an AF_UNIX handle or a raw AF_INET pool index.
enum SocketFd {
    Unix(SocketHandle),
    Inet(u32),
}

fn socket_fd_for(table: FdTable, fd: i32) -> Result<SocketFd, Errno> {
    let Some((handle, ops)) = slopos_fs::fileio::fileio_get_handle_and_ops(table, fd) else {
        return Err(Errno::ENOTSOCK);
    };
    if ops.kind() != FileKind::Socket {
        return Err(Errno::ENOTSOCK);
    }
    if ops.is_unix_socket() {
        Ok(SocketFd::Unix(SocketHandle::from_usize(handle)))
    } else {
        Ok(SocketFd::Inet(handle as u32))
    }
}

/// Reject every `flags` bit: this kernel implements no input `MSG_*` option,
/// so there is nothing a caller can legitimately ask for, and a dropped bit is
/// worse than a refusal — a silently ignored `MSG_PEEK` consumes the datagram.
/// `MSG_CTRUNC` is not an input: it is a `msghdr::msg_flags` out-bit.
fn check_msg_flags(flags: u32) -> Result<(), Errno> {
    if flags == 0 {
        Ok(())
    } else {
        Err(Errno::EINVAL)
    }
}

fn check_send_flags(flags: u32) -> Result<(), Errno> {
    check_msg_flags(flags & !MSG_NOSIGNAL)
}

/// What `socket(2)` and `accept4(2)` apply to the descriptor they make.
#[derive(Clone, Copy)]
struct NewSocketFlags {
    fd: slopos_fs::FdFlags,
    nonblock: bool,
}

impl NewSocketFlags {
    const NONE: Self = Self {
        fd: slopos_fs::FdFlags::NONE,
        nonblock: false,
    };

    fn parse(flags: u32) -> Result<Self, Errno> {
        if flags & !(SOCK_NONBLOCK | SOCK_CLOEXEC) != 0 {
            return Err(Errno::EINVAL);
        }
        Ok(Self {
            fd: slopos_fs::FdFlags {
                cloexec: flags & SOCK_CLOEXEC != 0,
                close_on_fork: false,
            },
            nonblock: flags & SOCK_NONBLOCK != 0,
        })
    }
}

/// The backing owns the endpoint from its creation: a failed install closes it.
fn install_unix_socket(
    table: FdTable,
    handle: SocketHandle,
    flags: NewSocketFlags,
) -> Result<i32, Errno> {
    let backing =
        unix_socket_file_ops::unix_socket_backing(handle, table.account()).ok_or(Errno::ENFILE)?;
    let fd = slopos_fs::fileio_open_fd_with_ops_nonblock(
        table,
        &unix_socket_file_ops::UNIX_SOCKET_FILE_OPS,
        handle.as_usize(),
        Some(backing),
        flags.fd,
        flags.nonblock,
    );
    if fd < 0 {
        Err(errno_from_neg(fd))
    } else {
        Ok(fd)
    }
}

fn install_inet_socket(table: FdTable, sock_idx: u32, flags: NewSocketFlags) -> Result<i32, Errno> {
    let backing = slopos_net::socket_file_ops::socket_backing(sock_idx, table.account())
        .ok_or(Errno::ENFILE)?;
    let fd =
        slopos_fs::fileio_open_socket_fd(table, sock_idx, Some(backing), flags.fd, flags.nonblock);
    if fd < 0 {
        Err(errno_from_neg(fd))
    } else {
        Ok(fd)
    }
}

define_syscall!(syscall_socket
    (ctx, domain: u32, sock_type: u32, protocol: u32)
    cap(NoneSelf)
    requires(let process_id: process_id, let task_id: task_id)
    -> Result<u64, Errno>
{
    let flags = NewSocketFlags::parse(sock_type & !SOCK_TYPE_MASK)?;
    let sock_type = match socket_kind(domain, sock_type & SOCK_TYPE_MASK, protocol)? {
        SocketKind::Unix => {
            let handle = unix_socket::unix_create().ok_or(Errno::ENOMEM)?;
            return install_unix_socket(process_id, handle, flags).map(|fd| fd as u64);
        }
        SocketKind::Inet(sock_type) => sock_type,
    };

    // Both halves of the owner come from the syscall context, never from
    // userland: `net_query` gates owner disclosure by comparing against it.
    let owner = socket::SocketOwner {
        process: Some(process_id),
        task_id,
    };
    let sock_idx = socket::socket_create(AF_INET, sock_type, protocol as u16, owner);
    if sock_idx < 0 {
        return Err(errno_from_neg(sock_idx));
    }
    install_inet_socket(process_id, sock_idx as u32, flags).map(|fd| fd as u64)
});

enum SocketKind {
    Unix,
    Inet(u16),
}

/// What `socket` and `socketpair` may make of these arguments, refused as
/// Linux refuses them.
fn socket_kind(domain: u32, sock_type: u32, protocol: u32) -> Result<SocketKind, Errno> {
    if sock_type >= SOCK_MAX {
        return Err(Errno::EINVAL);
    }
    let sock_type = sock_type as u16;
    if domain == AF_UNIX as u32 {
        if protocol != 0 && protocol != AF_UNIX as u32 {
            return Err(Errno::EPROTONOSUPPORT);
        }
        if sock_type != SOCK_STREAM {
            return Err(Errno::ESOCKTNOSUPPORT);
        }
        return Ok(SocketKind::Unix);
    }
    if domain != AF_INET as u32 {
        return Err(Errno::EAFNOSUPPORT);
    }
    let protocols: &[u32] = match sock_type {
        SOCK_STREAM => &[0, IPPROTO_TCP as u32],
        SOCK_DGRAM => &[0, IPPROTO_UDP as u32, IPPROTO_ICMP as u32],
        _ => return Err(Errno::ESOCKTNOSUPPORT),
    };
    if !protocols.contains(&protocol) {
        return Err(Errno::EPROTONOSUPPORT);
    }
    Ok(SocketKind::Inet(sock_type))
}

define_syscall!(syscall_socketpair
    (ctx, domain: u32, sock_type: u32, protocol: u32, sv_ptr: u64)
    cap(NoneSelf)
    requires(let process_id: process_id)
    -> Result<(), Errno>
{
    let flags = NewSocketFlags::parse(sock_type & !SOCK_TYPE_MASK)?;
    let sv = OstdUserPtr::<[i32; 2]>::try_new(sv_ptr).map_err(|_| Errno::EFAULT)?;
    // Before either endpoint exists, so an unwritable `sv` leaves nothing to
    // take back.
    copy_to_user(sv, &[-1, -1]).map_err(|_| Errno::EFAULT)?;
    if let SocketKind::Inet(_) = socket_kind(domain, sock_type & SOCK_TYPE_MASK, protocol)? {
        return Err(Errno::EOPNOTSUPP);
    }

    let (a, b) = unix_socket::unix_socketpair(ctx.identity())?;
    let fd_a = install_unix_socket(process_id, a, flags).inspect_err(|_| {
        let _ = unix_socket::unix_close(b);
    })?;
    let fd_b = install_unix_socket(process_id, b, flags).inspect_err(|_| {
        let _ = slopos_fs::file_close_fd(process_id, fd_a);
    })?;
    copy_to_user(sv, &[fd_a, fd_b]).map_err(|_| {
        let _ = slopos_fs::file_close_fd(process_id, fd_a);
        let _ = slopos_fs::file_close_fd(process_id, fd_b);
        Errno::EFAULT
    })
});

define_syscall!(syscall_bind
    (ctx, fd: Fd, addr_ptr: u64, addr_len: u64)
    cap(NoneFd)
    requires(let process_id: process_id)
    -> Result<(), Errno>
{
    let sock_fd = socket_fd_for(process_id, fd.raw())?;

    if addr_ptr == 0 {
        return Err(Errno::EFAULT);
    }
    let addr_len = addr_len as usize;

    match sock_fd {
        SocketFd::Unix(sh) => {
            if addr_len < 4 {
                return Err(Errno::EINVAL);
            }
            let user_addr = OstdUserPtr::<SockAddrUn>::try_new(addr_ptr).map_err(|_| Errno::EFAULT)?;
            let sock_addr = copy_from_user(user_addr).map_err(|_| Errno::EFAULT)?;
            let path_len = (addr_len - 2).min(slopos_abi::unix::UNIX_PATH_MAX);
            let actual_len = sock_addr.path[..path_len]
                .iter()
                .position(|&b| b == 0)
                .unwrap_or(path_len);
            if actual_len == 0 {
                return Err(Errno::EINVAL);
            }
            let path = &sock_addr.path[..actual_len];
            let who = ctx.subject();
            let mode = crate::syscall::fs::at_handlers::creation_mode(0o777);
            ctx.with_cwd(|cwd| rc_i32_to_unit(unix_socket::unix_bind(sh, path, cwd, mode, &who)))
        }
        SocketFd::Inet(sock_idx) => {
            if addr_len < core::mem::size_of::<SockAddrIn>() {
                return Err(Errno::EINVAL);
            }
            let user_addr = OstdUserPtr::<SockAddrIn>::try_new(addr_ptr).map_err(|_| Errno::EFAULT)?;
            let sock_addr = copy_from_user(user_addr).map_err(|_| Errno::EFAULT)?;
            let port = u16::from_be(sock_addr.port);
            rc_i32_to_unit(socket::socket_bind(sock_idx, sock_addr.addr, port))
        }
    }
});

define_syscall!(syscall_listen
    (ctx, fd: Fd, backlog: u32)
    cap(NoneFd)
    requires(let process_id: process_id)
    -> Result<(), Errno>
{
    let sock_fd = socket_fd_for(process_id, fd.raw())?;
    match sock_fd {
        SocketFd::Unix(sh) => {
            rc_i32_to_unit(unix_socket::unix_listen(sh, backlog, ctx.identity()))
        }
        SocketFd::Inet(sock_idx) => rc_i32_to_unit(socket::socket_listen(sock_idx, backlog)),
    }
});

define_syscall!(syscall_accept
    (ctx, fd: Fd, peer_ptr: u64, addrlen_ptr: u64)
    cap(NoneFd)
    requires(let process_id: process_id)
    -> Result<u64, Errno>
{
    accept_connection(process_id, fd.raw(), peer_ptr, addrlen_ptr, NewSocketFlags::NONE)
});

define_syscall!(syscall_accept4
    (ctx, fd: Fd, peer_ptr: u64, addrlen_ptr: u64, flags: u32)
    cap(NoneFd)
    requires(let process_id: process_id)
    -> Result<u64, Errno>
{
    let flags = NewSocketFlags::parse(flags)?;
    accept_connection(process_id, fd.raw(), peer_ptr, addrlen_ptr, flags)
});

fn accept_connection(
    process_id: FdTable,
    fd: i32,
    peer_ptr: u64,
    addrlen_ptr: u64,
    flags: NewSocketFlags,
) -> Result<u64, Errno> {
    let sock_fd = socket_fd_for(process_id, fd)?;
    // `addrlen` is in/out: the caller's buffer size in, the peer address's real
    // length out. A null address pointer declines the peer; a non-null one with
    // no length to read is the malformed pair Linux faults on.
    if peer_ptr != 0 && addrlen_ptr == 0 {
        return Err(Errno::EFAULT);
    }
    let want_peer = peer_ptr != 0;
    let caller_len = if want_peer {
        read_socklen(addrlen_ptr)?
    } else {
        0
    };

    match sock_fd {
        SocketFd::Unix(sh) => {
            let accepted_handle = unix_socket::unix_accept(sh).map_err(errno_from_neg)?;
            // The accepting process pays: a connection is remote-triggered, so
            // charging the listener would let a peer exhaust its whole budget.
            let new_fd = install_unix_socket(process_id, accepted_handle, flags)?;
            // The descriptor is already installed, so a faulting copy-out must
            // not leave the caller holding a connection it was never told the
            // number of.
            if want_peer
                && let Err(e) = accept_peer_unix(accepted_handle, caller_len, peer_ptr, addrlen_ptr)
            {
                let _ = slopos_fs::file_close_fd(process_id, new_fd);
                return Err(e);
            }
            Ok(new_fd as u64)
        }
        SocketFd::Inet(sock_idx) => {
            let mut peer_ip = [0u8; 4];
            let mut peer_port = 0u16;

            let accepted_idx = socket::socket_accept(
                sock_idx,
                if want_peer {
                    &mut peer_ip as *mut [u8; 4]
                } else {
                    core::ptr::null_mut()
                },
                if want_peer {
                    &mut peer_port as *mut u16
                } else {
                    core::ptr::null_mut()
                },
            );
            if accepted_idx < 0 {
                return Err(errno_from_neg(accepted_idx));
            }
            let new_fd = install_inet_socket(process_id, accepted_idx as u32, flags)?;

            if want_peer {
                let peer = SockAddrIn {
                    family: AF_INET,
                    port: peer_port.to_be(),
                    addr: peer_ip,
                    _pad: [0; 8],
                };
                if let Err(e) = write_sockaddr(
                    slopos_ostd::util::byte_view::pod_as_bytes(&peer),
                    caller_len,
                    peer_ptr,
                    addrlen_ptr,
                ) {
                    let _ = slopos_fs::file_close_fd(process_id, new_fd);
                    return Err(e);
                }
            }

            Ok(new_fd as u64)
        }
    }
}

define_syscall!(syscall_connect
    (ctx, fd: Fd, addr_ptr: u64, addr_len: u64)
    cap(NoneFd)
    requires(let process_id: process_id)
    -> Result<(), Errno>
{
    let sock_fd = socket_fd_for(process_id, fd.raw())?;

    if addr_ptr == 0 {
        return Err(Errno::EFAULT);
    }
    let addr_len = addr_len as usize;

    match sock_fd {
        SocketFd::Unix(sh) => {
            if addr_len < 4 {
                return Err(Errno::EINVAL);
            }
            let user_addr = OstdUserPtr::<SockAddrUn>::try_new(addr_ptr).map_err(|_| Errno::EFAULT)?;
            let sock_addr = copy_from_user(user_addr).map_err(|_| Errno::EFAULT)?;
            let path_len = (addr_len - 2).min(slopos_abi::unix::UNIX_PATH_MAX);
            let actual_len = sock_addr.path[..path_len]
                .iter()
                .position(|&b| b == 0)
                .unwrap_or(path_len);
            if actual_len == 0 {
                return Err(Errno::EINVAL);
            }
            let path = &sock_addr.path[..actual_len];
            let who = ctx.subject();
            let payer = process_id.account();
            ctx.with_cwd(|cwd| {
                rc_i32_to_unit(unix_socket::unix_connect(
                    sh, path, cwd, &who, ctx.identity(), payer,
                ))
            })
        }
        SocketFd::Inet(sock_idx) => {
            if addr_len < core::mem::size_of::<SockAddrIn>() {
                return Err(Errno::EINVAL);
            }
            let user_addr = OstdUserPtr::<SockAddrIn>::try_new(addr_ptr).map_err(|_| Errno::EFAULT)?;
            let sock_addr = copy_from_user(user_addr).map_err(|_| Errno::EFAULT)?;
            let port = u16::from_be(sock_addr.port);
            rc_i32_to_unit(socket::socket_connect(sock_idx, sock_addr.addr, port))
        }
    }
});

fn sigpipe_unless_nosignal(
    ctx: &crate::syscall::context::SyscallContext<'_>,
    flags: u32,
    sent: Result<u64, Errno>,
) -> Result<u64, Errno> {
    if let Err(errno) = sent
        && flags & MSG_NOSIGNAL == 0
    {
        raise_sigpipe_on_epipe(ctx, errno);
    }
    sent
}

// A null `addr` is `send(2)`, which Linux x86-64 spells as `sendto`, so AF_UNIX
// takes it too. At most 4096 payload bytes move per call; the short count is
// the caller's to loop on.
define_syscall!(syscall_sendto
    (ctx, fd: Fd, buf: UserBytes, flags: u32, addr_ptr: u64, addr_len: u64)
    cap(NoneFd)
    requires(let process_id: process_id)
    -> Result<u64, Errno>
{
    check_send_flags(flags)?;
    let sent = sendto_impl(process_id, fd, buf, addr_ptr, addr_len);
    sigpipe_unless_nosignal(ctx, flags, sent)
});

#[inline(never)]
fn sendto_impl(
    table: FdTable,
    fd: Fd,
    buf: UserBytes,
    addr_ptr: u64,
    addr_len: u64,
) -> Result<u64, Errno> {
    let sock_fd = socket_fd_for(table, fd.raw())?;

    let len = buf.len().min(4096);
    let mut scratch = slopos_ostd::KVec::<u8>::zeroed(4096).map_err(|_| Errno::ENOMEM)?;
    let copied = if len > 0 {
        let user_data = OstdUserBytes::try_new(buf.base_u64(), len).map_err(|_| Errno::EFAULT)?;
        copy_bytes_from_user(user_data, &mut scratch[..len]).map_err(|_| Errno::EFAULT)?
    } else {
        0
    };

    match sock_fd {
        SocketFd::Unix(sh) => {
            if addr_ptr != 0 {
                return Err(Errno::EOPNOTSUPP);
            }
            rc_i32_to_u64(unix_socket::unix_send(sh, &scratch[..copied]))
        }
        SocketFd::Inet(sock_idx) => {
            if addr_ptr == 0 {
                return rc_i64_to_u64(socket::socket_send(sock_idx, &scratch[..copied]));
            }
            if (addr_len as usize) < core::mem::size_of::<SockAddrIn>() {
                return Err(Errno::EINVAL);
            }
            let user_addr =
                OstdUserPtr::<SockAddrIn>::try_new(addr_ptr).map_err(|_| Errno::EFAULT)?;
            let sock_addr = copy_from_user(user_addr).map_err(|_| Errno::EFAULT)?;
            if sock_addr.family != AF_INET {
                return Err(Errno::EAFNOSUPPORT);
            }
            rc_i64_to_u64(socket::socket_sendto(
                sock_idx,
                &scratch[..copied],
                sock_addr.addr,
                u16::from_be(sock_addr.port),
            ))
        }
    }
}

// A null `src` is `recv(2)`, the only spelling left for it. At most 4096
// payload bytes move per call; the short count is the caller's to loop on.
define_syscall!(syscall_recvfrom
    (ctx, fd: Fd, buf: UserBytes, flags: u32, src_ptr: u64, srclen_ptr: u64)
    cap(NoneFd)
    requires(let process_id: process_id)
    -> Result<u64, Errno>
{
    check_msg_flags(flags)?;
    let sock_fd = socket_fd_for(process_id, fd.raw())?;

    // `srclen` is in/out, as in `accept`: a null `src` declines the sender's
    // address, a non-null one with no length to read is a fault.
    if src_ptr != 0 && srclen_ptr == 0 {
        return Err(Errno::EFAULT);
    }
    let want_src = src_ptr != 0;
    let caller_len = if want_src { read_socklen(srclen_ptr)? } else { 0 };

    let len = buf.len().min(4096);
    let mut scratch = slopos_ostd::KVec::<u8>::zeroed(4096).map_err(|_| Errno::ENOMEM)?;

    let (copied, src) = match sock_fd {
        SocketFd::Unix(sh) => {
            let rc = unix_socket::unix_recv(sh, &mut scratch[..len]);
            if rc < 0 {
                return Err(errno_from_neg(rc));
            }
            (rc as usize, None)
        }
        SocketFd::Inet(sock_idx) => {
            // `socket_recvfrom` is the datagram path and refuses a stream
            // socket, so a stream receive takes the connection-oriented call
            // and reports no sender address, exactly as Linux does.
            if !want_src || socket::socket_is_tcp(sock_idx) {
                let rc = socket::socket_recv(sock_idx, &mut scratch[..len]);
                if rc < 0 {
                    return Err(errno_from_neg64(rc));
                }
                (rc as usize, None)
            } else {
                let mut from = SockAddr::new(Ipv4Addr::UNSPECIFIED, Port(0));
                let rc =
                    socket::socket_recvfrom(sock_idx, &mut scratch[..len], Some(&mut from));
                if rc < 0 {
                    return Err(errno_from_neg64(rc));
                }
                (rc as usize, Some(from))
            }
        }
    };

    if copied > 0 {
        let user_out = OstdUserBytes::try_new(buf.base_u64(), copied).map_err(|_| Errno::EFAULT)?;
        copy_bytes_to_user(user_out, &scratch[..copied]).map_err(|_| Errno::EFAULT)?;
    }

    if want_src {
        match src {
            Some(from) => {
                let peer = SockAddrIn {
                    family: AF_INET,
                    port: from.port.0.to_be(),
                    addr: from.ip.0,
                    _pad: [0; 8],
                };
                write_sockaddr(
                    slopos_ostd::util::byte_view::pod_as_bytes(&peer),
                    caller_len,
                    src_ptr,
                    srclen_ptr,
                )?;
            }
            // A stream receive carries no sender address: report length 0.
            None => write_sockaddr(&[], caller_len, src_ptr, srclen_ptr)?,
        }
    }

    Ok(copied as u64)
});

define_syscall!(syscall_setsockopt
    (ctx, fd: Fd, level: u32, optname: u32, optval: UserBytes)
    cap(NoneFd)
    requires(let process_id: process_id)
    -> Result<(), Errno>
{
    let sock_idx = match socket_fd_for(process_id, fd.raw())? {
        SocketFd::Inet(idx) => idx,
        SocketFd::Unix(_) => return Err(Errno::ENOTSOCK),
    };

    let optlen = optval.len().min(64);
    let mut scratch = [0u8; 64];
    if optlen > 0 {
        let user_data = OstdUserBytes::try_new(optval.base_u64(), optlen).map_err(|_| Errno::EFAULT)?;
        copy_bytes_from_user(user_data, &mut scratch[..optlen]).map_err(|_| Errno::EFAULT)?;
    }

    rc_i32_to_unit(socket::socket_setsockopt(sock_idx, level as i32, optname as i32, &scratch[..optlen]))
});

define_syscall!(syscall_getsockopt
    (ctx, fd: Fd, level: u32, optname: u32, optval_ptr: u64, optlen_ptr_raw: u64)
    cap(NoneFd)
    requires(let process_id: process_id)
    -> Result<(), Errno>
{
    let sock_idx = match socket_fd_for(process_id, fd.raw())? {
        SocketFd::Inet(idx) => idx,
        SocketFd::Unix(sh) => {
            return unix_getsockopt(process_id, sh, level as i32, optname as i32, optval_ptr, optlen_ptr_raw);
        }
    };

    if optval_ptr == 0 || optlen_ptr_raw == 0 {
        return Err(Errno::EFAULT);
    }

    let user_optlen = OstdUserPtr::<u32>::try_new(optlen_ptr_raw).map_err(|_| Errno::EFAULT)?;
    let optlen = copy_from_user(user_optlen).map_err(|_| Errno::EFAULT)? as usize;
    let optlen = optlen.min(64);

    let mut scratch = [0u8; 64];
    let rc = socket::socket_getsockopt(sock_idx, level as i32, optname as i32, &mut scratch[..optlen]);
    if rc < 0 {
        return Err(errno_from_neg(rc));
    }

    let written = rc as usize;
    if written > 0 {
        let user_data = OstdUserBytes::try_new(optval_ptr, written).map_err(|_| Errno::EFAULT)?;
        copy_bytes_to_user(user_data, &scratch[..written]).map_err(|_| Errno::EFAULT)?;
    }

    let actual_len = written as u32;
    copy_to_user(user_optlen, &actual_len).map_err(|_| Errno::EFAULT)?;

    Ok(())
});

/// The peer options: what the socket's peer attested when it connected, its
/// program for as long as it still runs it.
#[inline(never)]
fn unix_getsockopt(
    table: FdTable,
    sh: SocketHandle,
    level: i32,
    optname: i32,
    optval: u64,
    optlen_ptr: u64,
) -> Result<(), Errno> {
    if level != SOL_SOCKET && level != SOL_SLOPOS {
        return Err(Errno::EOPNOTSUPP);
    }
    let optlen = OstdUserPtr::<u32>::try_new(optlen_ptr).map_err(|_| Errno::EFAULT)?;
    let len = copy_from_user(optlen).map_err(|_| Errno::EFAULT)?;
    if (len as i32) < 0 {
        return Err(Errno::EINVAL);
    }
    let len = len as usize;
    let peer = unix_socket::unix_peer_identity(sh)?.map(Identity::now);
    match (level, optname) {
        (SOL_SOCKET, SO_ERROR) => write_option(&0i32.to_ne_bytes(), len, optval, optlen),
        (SOL_SOCKET, SO_PEERCRED) => {
            let cred = peer.map_or(UCred::NONE, |peer| UCred {
                pid: peer.pid as i32,
                uid: peer.uid,
                gid: peer.gid,
            });
            write_option(&cred.to_bytes(), len, optval, optlen)
        }
        (SOL_SOCKET, SO_PEERPIDFD) => {
            let pid = peer
                .map(|peer| peer.pid)
                .filter(|&pid| pid != 0)
                .ok_or(Errno::ENODATA)?;
            let fd = slopos_pidfd::pidfd_install(table, pid);
            if fd < 0 {
                return Err(errno_from_neg(fd));
            }
            write_option(&fd.to_ne_bytes(), len, optval, optlen).inspect_err(|_| {
                let _ = slopos_fs::file_close_fd(table, fd);
            })
        }
        (SOL_SLOPOS, SO_PEERPROGRAM) => {
            let path = program_path(peer.ok_or(Errno::ENOTCONN)?.program)?;
            whole_option(path.as_deref().unwrap_or_default(), len, optval, optlen)
        }
        (SOL_SLOPOS, SO_PEERPACKAGE) => {
            let label = slopos_fs::package::label_of(peer.ok_or(Errno::ENOTCONN)?.program);
            let bytes = label.map(|label| label.to_bytes());
            whole_option(
                bytes.as_ref().map_or(&[][..], |b| &b[..]),
                len,
                optval,
                optlen,
            )
        }
        _ => Err(Errno::ENOPROTOOPT),
    }
}

/// `value` whole, or `ERANGE` with the length it needs in `optlen`.
fn whole_option(
    value: &[u8],
    len: usize,
    optval: u64,
    optlen: OstdUserPtr<u32>,
) -> Result<(), Errno> {
    if len < value.len() {
        copy_to_user(optlen, &(value.len() as u32)).map_err(|_| Errno::EFAULT)?;
        return Err(Errno::ERANGE);
    }
    write_option(value, len, optval, optlen)
}

/// The path of `program` in its own generation, `None` for a program outside
/// the base and every activation, or of a generation that has gone.
fn program_path(program: Program) -> Result<Option<KVec<u8>>, Errno> {
    let gone = |e: slopos_fs::VfsError| match e {
        slopos_fs::VfsError::NotFound => Ok(None),
        e => Err(e.to_errno()),
    };
    let need = match slopos_fs::basefs::program_path(program, &mut []) {
        Ok(need) => need,
        Err(e) => return gone(e),
    };
    let mut path = KVec::<u8>::zeroed(need).map_err(|_| Errno::ENOMEM)?;
    match slopos_fs::basefs::program_path(program, &mut path) {
        Ok(len) if len == need => Ok(Some(path)),
        Ok(_) => Ok(None),
        Err(e) => gone(e),
    }
}

/// Copy `value` out, cut to the caller's `len`, and report how much went.
fn write_option(
    value: &[u8],
    len: usize,
    optval: u64,
    optlen: OstdUserPtr<u32>,
) -> Result<(), Errno> {
    let n = len.min(value.len());
    if n > 0 {
        let out = OstdUserBytes::try_new(optval, n).map_err(|_| Errno::EFAULT)?;
        copy_bytes_to_user(out, &value[..n]).map_err(|_| Errno::EFAULT)?;
    }
    copy_to_user(optlen, &(n as u32)).map_err(|_| Errno::EFAULT)
}

define_syscall!(syscall_shutdown
    (ctx, fd: Fd, how: u32)
    cap(NoneFd)
    requires(let process_id: process_id)
    -> Result<(), Errno>
{
    let sock_idx = match socket_fd_for(process_id, fd.raw())? {
        SocketFd::Inet(idx) => idx,
        SocketFd::Unix(_) => return Err(Errno::ENOTSOCK),
    };

    rc_i32_to_unit(socket::socket_shutdown(sock_idx, how as i32))
});

define_syscall!(syscall_resolve
    (ctx, hostname_ptr: u64, hostname_len: u64, result_ptr: u64)
    cap(NoneSelf)
    requires(let _process_id: process_id)
    -> Result<(), Errno>
{
    if hostname_ptr == 0 || result_ptr == 0 {
        return Err(Errno::EFAULT);
    }

    let hostname_len = hostname_len as usize;
    if hostname_len == 0 || hostname_len > 253 {
        return Err(Errno::EINVAL);
    }

    let mut hostname_buf = [0u8; 253];
    let user_hostname = OstdUserBytes::try_new(hostname_ptr, hostname_len).map_err(|_| Errno::EFAULT)?;
    let copied = copy_bytes_from_user(user_hostname, &mut hostname_buf[..hostname_len])
        .map_err(|_| Errno::EFAULT)?;
    if copied != hostname_len {
        return Err(Errno::EFAULT);
    }

    let result_addr = match dns::dns_resolve(&hostname_buf[..hostname_len]) {
        Ok(addr) => addr,
        Err(dns::DnsResolveError::InvalidHostname) => return Err(Errno::EINVAL),
        Err(dns::DnsResolveError::NoDnsServer) => return Err(Errno::ENETUNREACH),
        Err(
            dns::DnsResolveError::Timeout
            | dns::DnsResolveError::TransmitFailed
            | dns::DnsResolveError::ServerFailure
            | dns::DnsResolveError::Busy,
        ) => return Err(Errno::EAGAIN),
        Err(dns::DnsResolveError::NameNotFound) => return Err(Errno::EHOSTUNREACH),
        Err(dns::DnsResolveError::ParseFailed) => return Err(Errno::EIO),
        Err(dns::DnsResolveError::Interrupted) => return Err(Errno::EINTR),
    };

    let user_result = OstdUserBytes::try_new(result_ptr, 4).map_err(|_| Errno::EFAULT)?;
    copy_bytes_to_user(user_result, &result_addr).map_err(|_| Errno::EFAULT)?;

    Ok(())
});

/// Staging-buffer cap for AF_UNIX user↔kernel marshalling, the same 4 KiB
/// bound `sendto`/`recvfrom` above stage through. The short count is the
/// caller's to loop on.
const MSG_STAGING_CAP: usize = 4096;

/// Turn the descriptor numbers a control buffer names into owned aliases of
/// the sender's open-file descriptions.
fn collect_scm_rights(
    table: FdTable,
    msg: &MsgHdr,
    files: &mut KVec<slopos_fs::LeafFileRef>,
) -> Result<(), Errno> {
    let mut fd_buf = [0i32; SCM_MAX_FDS];
    let n_fds = scm_rights_fds(msg, &mut fd_buf)?;
    for &send_fd in fd_buf.iter().take(n_fds) {
        let file = slopos_fs::fileio_clone_file_ref(table, send_fd).ok_or(Errno::EBADF)?;
        // A description that owns descriptions cannot travel this way: passing
        // one into a queue it can reach closes a reference cycle nothing
        // collects.
        let leaf = slopos_fs::LeafFileRef::try_new(file).map_err(|refused| {
            drop(refused);
            Errno::EOPNOTSUPP
        })?;
        files.push(leaf).map_err(|_| Errno::ENOMEM)?;
    }
    Ok(())
}

define_syscall!(syscall_sendmsg
    (ctx, fd: Fd, msg_ptr: UserPtr<MsgHdr>, flags: u32)
    cap(NoneFd)
    requires(let process_id: process_id)
    -> Result<u64, Errno>
{
    check_send_flags(flags)?;
    let sent = sendmsg_impl(process_id, fd, msg_ptr);
    sigpipe_unless_nosignal(ctx, flags, sent)
});

#[inline(never)]
fn sendmsg_impl(table: FdTable, fd: Fd, msg_ptr: UserPtr<MsgHdr>) -> Result<u64, Errno> {
    let sock_fd = socket_fd_for(table, fd.raw())?;
    let sh = match sock_fd {
        SocketFd::Unix(sh) => sh,
        SocketFd::Inet(_) => return Err(Errno::ENOTSOCK),
    };

    let msg: MsgHdr = copy_from_user(msg_ptr.inner()).map_err(|_| Errno::EFAULT)?;

    let io_buf = msg_iovec_buf(&msg)?;
    let data_len = IoBufRead::len(&io_buf).min(MSG_STAGING_CAP);
    let mut scratch = KVec::<u8>::zeroed(MSG_STAGING_CAP).map_err(|_| Errno::ENOMEM)?;
    let staged = if data_len > 0 {
        io_buf.copy_out(0, &mut scratch[..data_len])?
    } else {
        0
    };

    // Owned aliases of the fds being passed, each sharing the sender's open-file
    // description per POSIX fd-passing semantics; on error the vec drops them.
    let mut files: KVec<slopos_fs::LeafFileRef> =
        KVec::with_capacity(SCM_MAX_FDS).map_err(|_| Errno::ENOMEM)?;
    collect_scm_rights(table, &msg, &mut files)?;

    let rc = unix_socket::unix_sendmsg(sh, &scratch[..staged], &mut files, table.account());
    if rc < 0 {
        // Uncommitted aliases drop with `files`.
        return Err(errno_from_neg(rc));
    }
    Ok(rc as u64)
}

#[inline(never)]
fn recvmsg_impl(table: FdTable, fd: Fd, msg_ptr: UserPtr<MsgHdr>) -> Result<u64, Errno> {
    let sh = match socket_fd_for(table, fd.raw())? {
        SocketFd::Unix(sh) => sh,
        SocketFd::Inet(_) => return Err(Errno::ENOTSOCK),
    };

    let msg: MsgHdr = copy_from_user(msg_ptr.inner()).map_err(|_| Errno::EFAULT)?;

    let mut io_buf = msg_iovec_buf(&msg)?;
    let data_len = IoBufWrite::len(&io_buf).min(MSG_STAGING_CAP);
    let mut scratch = KVec::<u8>::zeroed(MSG_STAGING_CAP).map_err(|_| Errno::ENOMEM)?;

    let mut received: KVec<slopos_fs::FileRef> =
        KVec::with_capacity(SCM_MAX_FDS).map_err(|_| Errno::ENOMEM)?;
    let (bytes_read, n_fds) =
        unix_socket::unix_recvmsg(sh, &mut scratch[..data_len], &mut received, SCM_MAX_FDS);

    if bytes_read < 0 {
        // `received` drops, closing any drained aliases.
        return Err(errno_from_neg(bytes_read));
    }
    debug_assert_eq!(n_fds, received.len());

    let copied = bytes_read as usize;
    if copied > 0 {
        io_buf.copy_in(0, &scratch[..copied])?;
    }

    slopos_fs::fileio::fileio_deliver_scm_rights(table, &msg, received, msg_ptr.inner())?;

    Ok(copied as u64)
}

define_syscall!(syscall_recvmsg
    (ctx, fd: Fd, msg_ptr: UserPtr<MsgHdr>, flags: u32)
    cap(NoneFd)
    requires(let process_id: process_id)
    -> Result<u64, Errno>
{
    check_msg_flags(flags)?;
    recvmsg_impl(process_id, fd, msg_ptr)
});

// `accept` and `getsockname` / `getpeername` each stage a 110-byte
// `SockAddrUn` on the unix branch, built from the 108-byte path copy
// `unix_get_peer_path` returns by value. Neither branch is near the 2 KiB
// stack gate; the `#[inline(never)]` split is frame hygiene, keeping the
// dispatch frame off the union of both branches' staging rather than being
// what makes the gate pass.

/// Read an in/out `socklen_t*`. A negative length is `EINVAL`, as in Linux's
/// `move_addr_to_user`.
fn read_socklen(addrlen_ptr: u64) -> Result<usize, Errno> {
    let user_len_ptr = OstdUserPtr::<u32>::try_new(addrlen_ptr).map_err(|_| Errno::EFAULT)?;
    let caller_len = copy_from_user(user_len_ptr).map_err(|_| Errno::EFAULT)?;
    if (caller_len as i32) < 0 {
        return Err(Errno::EINVAL);
    }
    Ok(caller_len as usize)
}

/// Copy `addr` out truncated to the caller's buffer, then report the address's
/// real length through `addrlen_ptr`.
fn write_sockaddr(
    addr: &[u8],
    caller_len: usize,
    addr_buf: u64,
    addrlen_ptr: u64,
) -> Result<(), Errno> {
    let copy_len = caller_len.min(addr.len());
    if copy_len > 0 {
        let user_buf = OstdUserBytes::try_new(addr_buf, copy_len).map_err(|_| Errno::EFAULT)?;
        copy_bytes_to_user(user_buf, &addr[..copy_len]).map_err(|_| Errno::EFAULT)?;
    }
    let user_len_ptr = OstdUserPtr::<u32>::try_new(addrlen_ptr).map_err(|_| Errno::EFAULT)?;
    let actual = addr.len() as u32;
    copy_to_user(user_len_ptr, &actual).map_err(|_| Errno::EFAULT)?;
    Ok(())
}

#[inline(never)]
fn write_unix_sockaddr(
    addr_un: &SockAddrUn,
    path_len: usize,
    addr_buf: u64,
    addrlen_ptr: u64,
) -> Result<(), Errno> {
    let caller_len = read_socklen(addrlen_ptr)?;
    let addr_bytes = slopos_ostd::util::byte_view::pod_as_bytes(addr_un);
    write_sockaddr(
        &addr_bytes[..2 + path_len],
        caller_len,
        addr_buf,
        addrlen_ptr,
    )
}

#[inline(never)]
fn write_inet_sockaddr(
    sock_addr_in: &SockAddrIn,
    addr_buf: u64,
    addrlen_ptr: u64,
) -> Result<(), Errno> {
    let caller_len = read_socklen(addrlen_ptr)?;
    let addr_bytes = slopos_ostd::util::byte_view::pod_as_bytes(sock_addr_in);
    write_sockaddr(addr_bytes, caller_len, addr_buf, addrlen_ptr)
}

#[inline(never)]
fn accept_peer_unix(
    handle: SocketHandle,
    caller_len: usize,
    addr_buf: u64,
    addrlen_ptr: u64,
) -> Result<(), Errno> {
    let mut addr_un = SockAddrUn::default();
    addr_un.family = AF_UNIX;
    let path_len = match unix_socket::unix_get_peer_path(handle) {
        Some((path, len)) => {
            addr_un.path[..len].copy_from_slice(&path[..len]);
            len
        }
        None => 0,
    };
    let addr_bytes = slopos_ostd::util::byte_view::pod_as_bytes(&addr_un);
    write_sockaddr(
        &addr_bytes[..2 + path_len],
        caller_len,
        addr_buf,
        addrlen_ptr,
    )
}

#[inline(never)]
fn getpeername_unix(sh: SocketHandle, addr_buf: u64, addrlen_ptr: u64) -> Result<(), Errno> {
    let (path, path_len) = unix_socket::unix_get_peer_path(sh).ok_or(Errno::ENOTCONN)?;
    let mut addr_un = SockAddrUn::default();
    addr_un.family = AF_UNIX;
    if path_len > 0 {
        addr_un.path[..path_len].copy_from_slice(&path[..path_len]);
    }
    write_unix_sockaddr(&addr_un, path_len, addr_buf, addrlen_ptr)
}

#[inline(never)]
fn getpeername_inet(sock_idx: u32, addr_buf: u64, addrlen_ptr: u64) -> Result<(), Errno> {
    let peer = socket::socket_get_peer_addr(sock_idx).ok_or(Errno::ENOTCONN)?;
    let sock_addr_in = peer.to_user();
    write_inet_sockaddr(&sock_addr_in, addr_buf, addrlen_ptr)
}

#[inline(never)]
fn getsockname_unix(sh: SocketHandle, addr_buf: u64, addrlen_ptr: u64) -> Result<(), Errno> {
    let path_len = unix_socket::unix_get_local_path_len(sh);
    let mut addr_un = SockAddrUn::default();
    addr_un.family = AF_UNIX;
    if path_len > 0 {
        if let Some(path) = unix_socket::unix_get_local_path(sh) {
            addr_un.path[..path_len].copy_from_slice(&path[..path_len]);
        }
    }
    write_unix_sockaddr(&addr_un, path_len, addr_buf, addrlen_ptr)
}

#[inline(never)]
fn getsockname_inet(sock_idx: u32, addr_buf: u64, addrlen_ptr: u64) -> Result<(), Errno> {
    let local = match socket::socket_get_local_addr(sock_idx) {
        Some(l) => l,
        None => {
            // POSIX: getsockname on an unbound socket returns
            // AF_INET + zero/zero rather than EINVAL.
            let zeroed = SockAddrIn {
                family: AF_INET,
                port: 0,
                addr: [0; 4],
                _pad: [0; 8],
            };
            return write_inet_sockaddr(&zeroed, addr_buf, addrlen_ptr);
        }
    };
    let sock_addr_in = local.to_user();
    write_inet_sockaddr(&sock_addr_in, addr_buf, addrlen_ptr)
}

define_syscall!(syscall_getpeername
    (ctx, fd: Fd, addr_buf: u64, addrlen_ptr: u64)
    cap(NoneFd)
    requires(let process_id: process_id)
    -> Result<(), Errno>
{
    if addr_buf == 0 || addrlen_ptr == 0 {
        return Err(Errno::EFAULT);
    }
    match socket_fd_for(process_id, fd.raw())? {
        SocketFd::Unix(sh) => getpeername_unix(sh, addr_buf, addrlen_ptr),
        SocketFd::Inet(sock_idx) => getpeername_inet(sock_idx, addr_buf, addrlen_ptr),
    }
});

define_syscall!(syscall_getsockname
    (ctx, fd: Fd, addr_buf: u64, addrlen_ptr: u64)
    cap(NoneFd)
    requires(let process_id: process_id)
    -> Result<(), Errno>
{
    if addr_buf == 0 || addrlen_ptr == 0 {
        return Err(Errno::EFAULT);
    }
    match socket_fd_for(process_id, fd.raw())? {
        SocketFd::Unix(sh) => getsockname_unix(sh, addr_buf, addrlen_ptr),
        SocketFd::Inet(sock_idx) => getsockname_inet(sock_idx, addr_buf, addrlen_ptr),
    }
});
