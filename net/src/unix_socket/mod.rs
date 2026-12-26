//! Kernel AF_UNIX (Unix domain) stream socket implementation.
//!
//! Per-slot state is a [`slot::SlotState`] typestate enum, so each variant
//! carries only the data meaningful in that state. Connected halves share one
//! refcounted [`pair::ConnectionPair`], freed when the second close drops it.
//!
//! [`UNIX_STATE`] covers both slot data and the pair table; wait queues live in
//! separate statics, so no path holds a wait-queue lock and `UNIX_STATE` at
//! once.

mod buffer;
mod handle;
mod pair;
mod slot;

use slopos_abi::Errno;
use slopos_abi::event::{KernelEvent, UnixSocketSlot};
use slopos_abi::quota::{CustodyAxis, TableSlot};
use slopos_abi::syscall::{POLLHUP, POLLIN, POLLOUT};
use slopos_ostd::handle::{Handle, HandleTable};
use slopos_ostd::lock_class;
use slopos_ostd::sync::{BUS, LOCK_LEVEL_REGISTRY, SpinLock};
use slopos_ostd::{KVec, KVecDeque};

use pair::{PairHandle, PairSide, PairTable};
use slopos_fs::vfs::{SocketName, Subject, VfsError, vfs_make_socket_at, vfs_socket_at};
use slopos_fs::{FileRef, LeafFileRef};
use slopos_ostd::process::quota::{Reservation, try_charge};
use slopos_ostd::process::{AccountId, Identity};
use slot::{MAX_BACKLOG, SlotState, UNIX_PATH_MAX, UnixSlot};

pub use buffer::UNIX_BUF_SIZE;
pub use handle::SocketHandle;

pub use slopos_abi::event::MAX_UNIX_SOCKETS;

/// Readiness event for a Unix socket slot. Recv- and send-blockers share one
/// queue per socket, so a single publish wakes both.
#[inline]
fn unix_ev(slot: usize) -> KernelEvent {
    KernelEvent::UnixSocket {
        sock: UnixSocketSlot(slot as u32),
    }
}

struct UnixSocketState {
    slots: HandleTable<UnixSlot>,
    pairs: PairTable,
}

impl UnixSocketState {
    const fn new() -> Self {
        Self {
            slots: HandleTable::new(),
            pairs: PairTable::new(),
        }
    }
}

static UNIX_STATE: SpinLock<UnixSocketState> = SpinLock::new(
    UnixSocketState::new(),
    lock_class!("UNIX_STATE", LOCK_LEVEL_REGISTRY),
);

/// Allocate a new AF_UNIX socket slot. Returns a [`SocketHandle`], or `None`
/// when the system-wide cap is reached.
pub fn unix_create() -> Option<SocketHandle> {
    let mut state = UNIX_STATE.lock();
    if state.slots.len() >= MAX_UNIX_SOCKETS {
        return None;
    }
    state
        .slots
        .insert(UnixSlot::created())
        .ok()
        .map(SocketHandle::from_handle)
}

/// Bind a socket to `path`, making its node as `who` with `mode`.
pub fn unix_bind(handle: SocketHandle, path: &[u8], cwd: &[u8], mode: u16, who: &Subject) -> i32 {
    if path.is_empty() || path.len() > UNIX_PATH_MAX {
        return Errno::EINVAL.raw();
    }

    // Pre-allocate the path buffer outside the lock.
    let mut owned_path = match KVec::<u8>::with_capacity(path.len()) {
        Ok(v) => v,
        Err(_) => return Errno::ENOMEM.raw(),
    };
    if owned_path.extend_from_slice(path).is_err() {
        return Errno::ENOMEM.raw();
    }

    let h = handle.handle();
    {
        let mut state = UNIX_STATE.lock();
        match state.slots.get_mut(h) {
            Ok(slot) if matches!(slot.state, SlotState::Created) && !slot.binding => {
                slot.binding = true;
            }
            Ok(_) => return Errno::EINVAL.raw(),
            Err(_) => return Errno::EBADF.raw(),
        }
    }

    // The filesystem may sleep, so the node is made with the state unlocked,
    // and `made` outlives the guard: dropping a name may free its node.
    let made = vfs_make_socket_at(path, cwd, mode, who);
    let mut state = UNIX_STATE.lock();
    let Ok(slot) = state.slots.get_mut(h) else {
        return Errno::EBADF.raw();
    };
    slot.binding = false;
    match made {
        Ok(name) => {
            slot.state = SlotState::Bound {
                path: owned_path,
                name,
            };
            0
        }
        Err(VfsError::AlreadyExists) => Errno::EADDRINUSE.raw(),
        Err(e) => e.to_errno().raw(),
    }
}

/// Mark a bound socket as listening, `owner` being who every client that
/// connects to it is told it reached.
pub fn unix_listen(handle: SocketHandle, _backlog: u32, owner: Identity) -> i32 {
    let backlog: KVecDeque<SocketHandle> = match KVecDeque::with_capacity(MAX_BACKLOG) {
        Ok(d) => d,
        Err(_) => return Errno::ENOMEM.raw(),
    };

    let mut state = UNIX_STATE.lock();
    let Ok(slot) = state.slots.get_mut(handle.handle()) else {
        return Errno::EBADF.raw();
    };

    let (path, name) = match core::mem::replace(&mut slot.state, SlotState::Created) {
        SlotState::Bound { path, name } => (path, name),
        other => {
            slot.state = other;
            return Errno::EINVAL.raw();
        }
    };
    slot.state = SlotState::Listening {
        path,
        name,
        backlog,
        owner,
    };
    0
}

/// Accept a pending connection from a listening socket. Blocks until one
/// arrives unless the socket is non-blocking.
pub fn unix_accept(handle: SocketHandle) -> Result<SocketHandle, i32> {
    let Some(wq_idx) = handle.slot_for_wq() else {
        return Err(Errno::EBADF.raw());
    };

    loop {
        let (nonblocking, got) = {
            let mut state = UNIX_STATE.lock();
            let Ok(slot) = state.slots.get_mut(handle.handle()) else {
                return Err(Errno::EBADF.raw());
            };
            let nb = slot.nonblocking;
            let accepted = match &mut slot.state {
                SlotState::Listening { backlog, .. } => backlog.pop_front(),
                _ => return Err(Errno::EINVAL.raw()),
            };
            if let Some(connection) = accepted
                && let Ok(slot) = state.slots.get_mut(connection.handle())
            {
                slot.unaccepted.take();
            }
            (nb, accepted)
        };

        if let Some(accepted_handle) = got {
            return Ok(accepted_handle);
        }

        if nonblocking {
            return Err(Errno::EAGAIN.raw());
        }

        let waited = BUS.subscribe(unix_ev(wq_idx)).wait_event(|| {
            let state = UNIX_STATE.lock();
            match state.slots.get(handle.handle()) {
                Err(_) => true,
                Ok(slot) => match &slot.state {
                    SlotState::Listening { backlog, .. } => !backlog.is_empty(),
                    _ => true,
                },
            }
        });
        if waited.is_err() {
            return Err(Errno::EINTR.raw());
        }
    }
}

/// Connect to the socket listening at `path`, which `who` must be able to
/// reach and write, attesting `identity` to it.
///
/// Allocates the pair and a fresh slot for the accepted side; the listener's
/// backlog records that handle for `accept()` to dequeue. `payer` holds its
/// place in the table until then, so no client fills the table with
/// connections nobody takes.
pub fn unix_connect(
    handle: SocketHandle,
    path: &[u8],
    cwd: &[u8],
    who: &Subject,
    identity: Identity,
    payer: AccountId,
) -> i32 {
    if path.is_empty() || path.len() > UNIX_PATH_MAX {
        return Errno::EINVAL.raw();
    }
    // Before the lock, as every charge is.
    let Ok(place) = try_charge::<TableSlot>(payer, 1) else {
        return Errno::ENFILE.raw();
    };
    // Both declared before the guard, so each drops after it.
    let named = match vfs_socket_at(path, cwd, who) {
        Ok(Some(named)) => named,
        Ok(None) => return Errno::ECONNREFUSED.raw(),
        Err(e) => return e.to_errno().raw(),
    };
    let node = named.node();
    let mut state = UNIX_STATE.lock();
    let h_a = handle.handle();

    match state.slots.get(h_a) {
        Ok(slot) if slot.binding => return Errno::EINVAL.raw(),
        Ok(slot) => match slot.state {
            SlotState::Created | SlotState::Bound { .. } => {}
            SlotState::Connected { .. } => return Errno::EISCONN.raw(),
            SlotState::Listening { .. } => return Errno::EOPNOTSUPP.raw(),
        },
        Err(_) => return Errno::EBADF.raw(),
    }

    let mut listener = None;
    for (lh, slot) in state.slots.iter() {
        if let SlotState::Listening { backlog, owner, .. } = &slot.state
            && slot.listening_at(&node)
        {
            if backlog.len() >= MAX_BACKLOG {
                return Errno::EAGAIN.raw();
            }
            listener = Some((lh, *owner));
            break;
        }
    }
    let Some((h_listener, listener_owner)) = listener else {
        return Errno::ECONNREFUSED.raw();
    };

    if state.slots.len() >= MAX_UNIX_SOCKETS {
        return Errno::ENFILE.raw();
    }

    // The connecting client pays for side B's slot, the pair entry and both
    // FIFOs, so a connect flood exhausts the caller rather than the server;
    // keep the allocation here. The FIFOs' pages are charged to the root as
    // `KernelMeta` by the large-alloc tier, so charging them again here would
    // double-count them.
    let pair_handle = match state.pairs.allocate() {
        Ok(Some(ph)) => ph,
        Ok(None) => return Errno::ENFILE.raw(),
        Err(_) => return Errno::ENOMEM.raw(),
    };

    let accepted_side = UnixSlot::created();
    accepted_side.unaccepted.put(place);
    let Ok(h_b) = state.slots.insert(accepted_side) else {
        state.pairs.discard(pair_handle);
        return Errno::ENFILE.raw();
    };
    let given_up = join(
        &mut state.slots,
        pair_handle,
        (h_a, &listener_owner),
        (h_b, &identity),
        h_listener,
    );

    let listener_idx = h_listener.slot() as usize;
    drop(state);
    drop(given_up);
    BUS.publish(unix_ev(listener_idx));

    0
}

/// Pair slots A and B, each told the other's identity, and queue B on the
/// listener; answers the name A held. Out of line to keep the slot states off
/// `unix_connect`'s frame.
#[inline(never)]
fn join(
    slots: &mut HandleTable<UnixSlot>,
    pair: PairHandle,
    (h_a, a_peer): (Handle<UnixSlot>, &Identity),
    (h_b, b_peer): (Handle<UnixSlot>, &Identity),
    h_listener: Handle<UnixSlot>,
) -> Option<SocketName> {
    let a_handle = SocketHandle::from_handle(h_a);
    let b_handle = SocketHandle::from_handle(h_b);
    let mut given_up = None;
    if let Ok(slot) = slots.get_mut(h_a) {
        let connected = SlotState::Connected {
            pair,
            side: PairSide::A,
            peer: b_handle,
            peer_closed: false,
            peer_identity: *a_peer,
        };
        if let SlotState::Bound { name, .. } = core::mem::replace(&mut slot.state, connected) {
            given_up = Some(name);
        }
    }
    if let Ok(slot) = slots.get_mut(h_b) {
        slot.state = SlotState::Connected {
            pair,
            side: PairSide::B,
            peer: a_handle,
            peer_closed: false,
            peer_identity: *b_peer,
        };
    }
    if let Ok(slot) = slots.get_mut(h_listener)
        && let SlotState::Listening { backlog, .. } = &mut slot.state
    {
        backlog
            .push_back(b_handle)
            .expect("backlog pre-reserved at listen");
    }
    given_up
}

/// Two sockets connected to each other, each telling the other it reached
/// `who`.
pub fn unix_socketpair(who: Identity) -> Result<(SocketHandle, SocketHandle), Errno> {
    let mut state = UNIX_STATE.lock();
    if state.slots.len() + 2 > MAX_UNIX_SOCKETS {
        return Err(Errno::ENFILE);
    }
    let pair = match state.pairs.allocate() {
        Ok(Some(pair)) => pair,
        Ok(None) => return Err(Errno::ENFILE),
        Err(_) => return Err(Errno::ENOMEM),
    };
    let Ok(h_a) = state.slots.insert(UnixSlot::created()) else {
        state.pairs.discard(pair);
        return Err(Errno::ENFILE);
    };
    let a = SocketHandle::from_handle(h_a);
    let Ok(h_b) = state.slots.insert(UnixSlot {
        state: SlotState::Connected {
            pair,
            side: PairSide::B,
            peer: a,
            peer_closed: false,
            peer_identity: who,
        },
        ..UnixSlot::created()
    }) else {
        let _ = state.slots.remove(h_a);
        state.pairs.discard(pair);
        return Err(Errno::ENFILE);
    };
    let b = SocketHandle::from_handle(h_b);
    if let Ok(slot) = state.slots.get_mut(h_a) {
        slot.state = SlotState::Connected {
            pair,
            side: PairSide::A,
            peer: b,
            peer_closed: false,
            peer_identity: who,
        };
    }
    Ok((a, b))
}

/// Who the peer was when it connected — or, for a listener, who listened —
/// and `None` for a socket that has neither.
pub fn unix_peer_identity(handle: SocketHandle) -> Result<Option<Identity>, Errno> {
    let state = UNIX_STATE.lock();
    let slot = state.slots.get(handle.handle()).map_err(|_| Errno::EBADF)?;
    Ok(match slot.state {
        SlotState::Connected { peer_identity, .. } => Some(peer_identity),
        SlotState::Listening { owner, .. } => Some(owner),
        SlotState::Created | SlotState::Bound { .. } => None,
    })
}

/// Send data on a connected AF_UNIX socket (no SCM_RIGHTS ancillary).
///
/// Thin wrapper around [`unix_sendmsg`], so the FIFO, ancillary-queue and
/// peer-wake ordering invariants live in exactly one place.
pub fn unix_send(handle: SocketHandle, data: &[u8]) -> i32 {
    let mut no_files: KVec<LeafFileRef> = KVec::new();
    // No fds, so no custody is ever charged and the account is never read.
    unix_sendmsg(handle, data, &mut no_files, AccountId::NONE)
}

/// Receive data from a connected AF_UNIX socket.
pub fn unix_recv(handle: SocketHandle, buf: &mut [u8]) -> i32 {
    if buf.is_empty() {
        return 0;
    }
    let Some(wq_idx) = handle.slot_for_wq() else {
        return Errno::EBADF.raw();
    };

    loop {
        let result = {
            let mut state = UNIX_STATE.lock();
            let (nonblocking, pair_handle, side, peer_idx, peer_closed) =
                match state.slots.get(handle.handle()) {
                    Ok(slot) => match slot.state {
                        SlotState::Connected {
                            pair,
                            side,
                            peer,
                            peer_closed,
                            ..
                        } => (slot.nonblocking, pair, side, peer.slot(), peer_closed),
                        _ => return Errno::ENOTCONN.raw(),
                    },
                    Err(_) => return Errno::ENOTCONN.raw(),
                };

            let pair = match state.pairs.get_mut(pair_handle) {
                Some(p) => p,
                None => {
                    return if peer_closed {
                        0
                    } else {
                        Errno::ENOTCONN.raw()
                    };
                }
            };
            let rbuf = pair.recv_fifo(side);
            if !rbuf.is_empty() {
                Ok((rbuf.read(buf), peer_idx))
            } else if peer_closed {
                Ok((0, peer_idx)) // EOF
            } else {
                Err(nonblocking)
            }
        };

        match result {
            Ok((n, peer)) => {
                if n > 0 && peer < MAX_UNIX_SOCKETS {
                    BUS.publish(unix_ev(peer));
                }
                return n as i32;
            }
            Err(true) => return Errno::EAGAIN.raw(),
            Err(false) => {
                let waited = BUS.subscribe(unix_ev(wq_idx)).wait_event(|| {
                    let state = UNIX_STATE.lock();
                    match state.slots.get(handle.handle()) {
                        Err(_) => true,
                        Ok(slot) => match slot.state {
                            SlotState::Connected {
                                pair,
                                side,
                                peer_closed,
                                ..
                            } => {
                                if peer_closed {
                                    return true;
                                }
                                match state.pairs.get(pair) {
                                    Some(p) => !p.recv_fifo_ref(side).is_empty(),
                                    None => true,
                                }
                            }
                            _ => true,
                        },
                    }
                });
                if waited.is_err() {
                    return Errno::EINTR.raw();
                }
            }
        }
    }
}

/// Single-direct-copy [`unix_recv`]: drains the recv FIFO straight into the
/// pinned user pages via `writer`, with no kernel scratch. Same EOF, blocking
/// and wake semantics; returns the byte count the writer accepted.
pub fn unix_recv_into(handle: SocketHandle, writer: &mut slopos_ostd::mm::VmWriter<'_>) -> i32 {
    if !writer.has_remain() {
        return 0;
    }
    let Some(wq_idx) = handle.slot_for_wq() else {
        return Errno::EBADF.raw();
    };

    loop {
        let result = {
            let mut state = UNIX_STATE.lock();
            let (nonblocking, pair_handle, side, peer_idx, peer_closed) =
                match state.slots.get(handle.handle()) {
                    Ok(slot) => match slot.state {
                        SlotState::Connected {
                            pair,
                            side,
                            peer,
                            peer_closed,
                            ..
                        } => (slot.nonblocking, pair, side, peer.slot(), peer_closed),
                        _ => return Errno::ENOTCONN.raw(),
                    },
                    Err(_) => return Errno::ENOTCONN.raw(),
                };

            let pair = match state.pairs.get_mut(pair_handle) {
                Some(p) => p,
                None => {
                    return if peer_closed {
                        0
                    } else {
                        Errno::ENOTCONN.raw()
                    };
                }
            };
            let rbuf = pair.recv_fifo(side);
            if !rbuf.is_empty() {
                Ok((rbuf.read_into(writer), peer_idx))
            } else if peer_closed {
                Ok((0, peer_idx)) // EOF
            } else {
                Err(nonblocking)
            }
        };

        match result {
            Ok((n, peer)) => {
                if n > 0 && peer < MAX_UNIX_SOCKETS {
                    BUS.publish(unix_ev(peer));
                }
                return n as i32;
            }
            Err(true) => return Errno::EAGAIN.raw(),
            Err(false) => {
                let waited = BUS.subscribe(unix_ev(wq_idx)).wait_event(|| {
                    let state = UNIX_STATE.lock();
                    match state.slots.get(handle.handle()) {
                        Err(_) => true,
                        Ok(slot) => match slot.state {
                            SlotState::Connected {
                                pair,
                                side,
                                peer_closed,
                                ..
                            } => {
                                if peer_closed {
                                    return true;
                                }
                                match state.pairs.get(pair) {
                                    Some(p) => !p.recv_fifo_ref(side).is_empty(),
                                    None => true,
                                }
                            }
                            _ => true,
                        },
                    }
                });
                if waited.is_err() {
                    return Errno::EINTR.raw();
                }
            }
        }
    }
}

/// Send data on a connected AF_UNIX socket with optional in-flight fds (SCM_RIGHTS).
///
/// # Atomicity contract
///
/// Data bytes and ancillary fds become visible to the peer **together**: the
/// peer's next `unix_recvmsg` either sees both or neither. One critical
/// section settles every refusal the ancillary batch has — the
/// `MAX_INFLIGHT_FDS` cap and the sender's custody charge for *all* of
/// `files`, both taken before any of it moves — then pushes fds before data,
/// unlocks once and wakes once. Ancillary transfer is all-or-nothing; data may
/// write partially, per Linux's per-skb semantics.
///
/// Nothing publishes partially. `files` are owned aliases: on commit they move
/// into the peer's ancillary queue, and on any error return they stay in the
/// caller's `KVec` and close when it drops them — no net lock is held there, so
/// the possibly recursive file teardown is safe.
/// Ancillary transfer takes [`LeafFileRef`]s, not bare [`FileRef`]s.
///
/// A description that owns other descriptions can be made part of a cycle no
/// refcount collects: pass a socket into its own pair, or a ring holding an
/// in-flight reference to that socket, and the slot is never freed. The
/// witness type is what makes that unrepresentable here rather than checked at
/// whichever call sites were remembered.
pub fn unix_sendmsg(
    handle: SocketHandle,
    data: &[u8],
    files: &mut KVec<LeafFileRef>,
    sender_account: AccountId,
) -> i32 {
    let Some(wq_idx) = handle.slot_for_wq() else {
        return Errno::EBADF.raw();
    };

    // Custody tokens for the batch, one per file. Allocated here because
    // `AncillaryQueue::reserve` fills it under the socket lock, where an
    // allocation has no business being.
    let mut custody: KVec<Reservation<CustodyAxis>> = match KVec::with_capacity(files.len()) {
        Ok(v) => v,
        Err(_) => return Errno::ENOMEM.raw(),
    };

    loop {
        let result = {
            let mut state = UNIX_STATE.lock();
            let conn = match state.slots.get(handle.handle()) {
                Ok(slot) => match slot.state {
                    SlotState::Connected {
                        pair,
                        side,
                        peer,
                        peer_closed,
                        ..
                    } => Ok((slot.nonblocking, pair, side, peer.slot(), peer_closed)),
                    _ => Err(Errno::ENOTCONN.raw()),
                },
                Err(_) => Err(Errno::ENOTCONN.raw()),
            };
            let (nonblocking, pair_handle, side, peer_idx, peer_closed) = match conn {
                Ok(t) => t,
                Err(e) => return e,
            };
            if peer_closed {
                return Errno::EPIPE.raw();
            }

            let pair = match state.pairs.get_mut(pair_handle) {
                Some(p) => p,
                None => return Errno::EPIPE.raw(),
            };

            let fd_count = files.len();
            if fd_count > 0 && !pair.send_anc(side).has_room(fd_count) {
                // Refused before the park below: a batch that cannot fit will
                // not start fitting because the data FIFO drained.
                return Errno::ENOMEM.raw();
            }

            let data_has_space = data.is_empty() || pair.send_fifo(side).has_space();
            if !data_has_space {
                Err(nonblocking)
            } else {
                if fd_count > 0 {
                    let anc = pair.send_anc(side);
                    if !anc.reserve(fd_count, sender_account, &mut custody) {
                        // Nothing has moved yet: `files` is still the
                        // caller's, and `custody` refunds off-lock what it
                        // took. Reporting a byte count for a descriptor this
                        // send then dropped is the alternative.
                        return Errno::ENOMEM.raw();
                    }
                    // One token per file, so neither side of the zip runs
                    // short and every push commits. The loop has no refusal
                    // arm left, which is what the contract above requires.
                    for (file, token) in files.drain(..).zip(custody.drain(..)) {
                        anc.push(file, token);
                    }
                }
                let n = if data.is_empty() {
                    0
                } else {
                    pair.send_fifo(side).write(data) as i32
                };
                Ok((n, peer_idx, fd_count))
            }
        };

        match result {
            Ok((n, peer, committed_fds)) => {
                if (n > 0 || committed_fds > 0) && peer < MAX_UNIX_SOCKETS {
                    BUS.publish(unix_ev(peer));
                }
                return n;
            }
            Err(true) => {
                // No fds were committed this iteration; they stay with the caller.
                return Errno::EAGAIN.raw();
            }
            Err(false) => {
                // `files` stays with the caller across the park, abort included.
                let waited = BUS.subscribe(unix_ev(wq_idx)).wait_event(|| {
                    let state = UNIX_STATE.lock();
                    match state.slots.get(handle.handle()) {
                        Err(_) => true,
                        Ok(slot) => match slot.state {
                            SlotState::Connected {
                                pair,
                                side,
                                peer_closed,
                                ..
                            } => {
                                if peer_closed {
                                    return true;
                                }
                                match state.pairs.get(pair) {
                                    Some(p) => p.send_fifo_ref(side).has_space(),
                                    None => true,
                                }
                            }
                            _ => true,
                        },
                    }
                });
                if waited.is_err() {
                    return Errno::EINTR.raw();
                }
            }
        }
    }
}

/// Single-direct-copy `unix_send` (no fds): appends data pulled straight from
/// the pinned user pages via `reader` into the peer FIFO, with no kernel
/// scratch. Never parks — a full FIFO returns `-EAGAIN`. Returns bytes written,
/// `-EAGAIN`, or an errno.
pub fn unix_send_from(handle: SocketHandle, reader: &mut slopos_ostd::mm::VmReader<'_>) -> i32 {
    let (n, peer_idx) = {
        let mut state = UNIX_STATE.lock();
        let (pair_handle, side, peer_idx) = match state.slots.get(handle.handle()) {
            Ok(slot) => match slot.state {
                SlotState::Connected {
                    pair,
                    side,
                    peer,
                    peer_closed,
                    ..
                } => {
                    if peer_closed {
                        return Errno::EPIPE.raw();
                    }
                    (pair, side, peer.slot())
                }
                _ => return Errno::ENOTCONN.raw(),
            },
            Err(_) => return Errno::ENOTCONN.raw(),
        };

        let pair = match state.pairs.get_mut(pair_handle) {
            Some(p) => p,
            None => return Errno::EPIPE.raw(),
        };

        let empty = !reader.has_remain();
        let data_has_space = empty || pair.send_fifo(side).has_space();
        if !data_has_space {
            return Errno::EAGAIN.raw();
        }
        let n = if empty {
            0
        } else {
            pair.send_fifo(side).write_from(reader) as i32
        };
        (n, peer_idx)
    };

    if n > 0 && peer_idx < MAX_UNIX_SOCKETS {
        BUS.publish(unix_ev(peer_idx));
    }
    n
}

/// Drain this side's pending SCM_RIGHTS files: up to `max_fds` move into
/// `out_files`; any excess is carried out of the state lock and dropped
/// here (closing those aliases). Returns the number delivered, or `None`
/// having taken nothing when `alone` and bytes are waiting.
fn drain_ancillary(
    handle: SocketHandle,
    out_files: &mut KVec<FileRef>,
    max_fds: usize,
    alone: bool,
) -> Option<usize> {
    // Pure move out of the locked region: nothing drops while the state lock
    // is held.
    let mut drained = {
        let mut state = UNIX_STATE.lock();
        let conn = match state.slots.get(handle.handle()) {
            Ok(slot) => match slot.state {
                SlotState::Connected { pair, side, .. } => Some((pair, side)),
                _ => None,
            },
            Err(_) => None,
        };
        match conn {
            Some((pair, side)) => match state.pairs.get_mut(pair) {
                Some(pair_ref) if alone && !pair_ref.recv_fifo_ref(side).is_empty() => {
                    return None;
                }
                Some(pair_ref) => pair_ref.recv_anc(side).drain(),
                None => KVec::new(),
            },
            None => KVec::new(),
        }
    };

    let mut received = 0usize;
    for entry in drained.drain(..) {
        // The custody charge drops with the entry, so the sender's in-flight
        // count falls whether the receiver takes the file or the cap drops it.
        if received < max_fds && out_files.push(entry.file).is_ok() {
            received += 1;
        }
    }
    Some(received)
}

/// Receive data from a connected AF_UNIX socket, with any in-flight files
/// appended to `out_files`. Files sent with bytes come with those bytes: a
/// read that finds none takes only files sent alone, and reads again when
/// bytes arrive between its look and its drain.
pub fn unix_recvmsg(
    handle: SocketHandle,
    buf: &mut [u8],
    out_files: &mut KVec<FileRef>,
    max_fds: usize,
) -> (i32, usize) {
    loop {
        let bytes_read = unix_recv(handle, buf);
        if let Some(fds) = drain_ancillary(handle, out_files, max_fds, bytes_read < 0) {
            return (bytes_read, fds);
        }
    }
}

/// Single-direct-copy [`unix_recvmsg`]: data drains straight into the pinned
/// user pages via `writer` with no kernel scratch; SCM_RIGHTS files drain into
/// `out_files`. Returns `(bytes_read, n_fds)`.
pub fn unix_recvmsg_into(
    handle: SocketHandle,
    writer: &mut slopos_ostd::mm::VmWriter<'_>,
    out_files: &mut KVec<FileRef>,
    max_fds: usize,
) -> (i32, usize) {
    loop {
        let bytes_read = unix_recv_into(handle, writer);
        if let Some(fds) = drain_ancillary(handle, out_files, max_fds, bytes_read < 0) {
            return (bytes_read, fds);
        }
    }
}

/// Tear down a closing listener's pending backlog: each entry is a side-B slot
/// created by `unix_connect()` and never accepted. Marks every side-A peer
/// closed, records their slots for post-lock wakes, and detaches freed pairs
/// into `freed_pairs`. Returns the wake count.
///
/// Split out of [`unix_close`] to keep its stack frame under the kernel gate.
#[inline(never)]
fn close_listener_backlog(
    slots: &mut HandleTable<UnixSlot>,
    pairs: &mut PairTable,
    backlog: &KVecDeque<SocketHandle>,
    backlog_a_peers: &mut [usize; MAX_BACKLOG],
    freed_pairs: &mut KVec<pair::ConnectionPair>,
) -> usize {
    let mut wake_count = 0usize;
    for h in backlog.iter().copied() {
        let Ok(b_old) = slots.remove(h.handle()) else {
            continue;
        };
        if let SlotState::Connected {
            pair: b_pair,
            peer: b_peer,
            ..
        } = b_old.state
        {
            if let Ok(a_slot) = slots.get_mut(b_peer.handle()) {
                if let SlotState::Connected {
                    peer_closed: ref mut pc,
                    ..
                } = a_slot.state
                {
                    *pc = true;
                }
                backlog_a_peers[wake_count] = b_peer.slot();
                wake_count += 1;
            }
            if let Some(freed) = pairs.release(b_pair) {
                let _ = freed_pairs.push(freed);
            }
        }
    }
    wake_count
}

/// Close an AF_UNIX socket. Wakes all waiters on the peer if connected; for a
/// listener, every unaccepted backlog entry is closed and its side-A peer
/// notified.
pub fn unix_close(handle: SocketHandle) -> i32 {
    let Some(wq_idx) = handle.slot_for_wq() else {
        return Errno::EBADF.raw();
    };

    // Wakeup targets collected under the lock; wakes happen after release.
    let mut wake_peer: Option<usize> = None;
    let mut backlog_a_peers: [usize; MAX_BACKLOG] = [usize::MAX; MAX_BACKLOG];
    let mut backlog_wake_count = 0usize;
    let mut was_listener = false;

    // Freed pairs drop only after the lock releases: their ancillary queues can
    // hold in-flight `FileRef`s whose teardown may recurse back into this
    // module. Reserved up front so collecting them never allocates under the
    // state lock.
    let mut freed_pairs = match KVec::with_capacity(MAX_BACKLOG + 1) {
        Ok(v) => v,
        Err(_) => return Errno::ENOMEM.raw(),
    };
    // Dropped after the lock too: the last hold on an unlinked node frees it.
    let mut given_up = None;

    {
        let mut state = UNIX_STATE.lock();
        let UnixSocketState { slots, pairs } = &mut *state;

        let Ok(closed) = slots.remove(handle.handle()) else {
            return Errno::EBADF.raw();
        };

        match closed.state {
            SlotState::Connected { pair, peer, .. } => {
                if let Ok(peer_slot) = slots.get_mut(peer.handle()) {
                    if let SlotState::Connected {
                        peer_closed: ref mut pc,
                        ..
                    } = peer_slot.state
                    {
                        *pc = true;
                    }
                }
                wake_peer = Some(peer.slot());
                if let Some(freed) = pairs.release(pair) {
                    let _ = freed_pairs.push(freed);
                }
            }
            SlotState::Bound { name, .. } => given_up = Some(name),
            SlotState::Listening { backlog, name, .. } => {
                given_up = Some(name);
                was_listener = true;
                backlog_wake_count = close_listener_backlog(
                    slots,
                    pairs,
                    &backlog,
                    &mut backlog_a_peers,
                    &mut freed_pairs,
                );
            }
            SlotState::Created => {}
        }
    }

    drop(freed_pairs);
    drop(given_up);

    if let Some(peer) = wake_peer {
        if peer < MAX_UNIX_SOCKETS {
            BUS.publish(unix_ev(peer));
        }
    }
    for k in 0..backlog_wake_count {
        let a_idx = backlog_a_peers[k];
        if a_idx < MAX_UNIX_SOCKETS {
            BUS.publish(unix_ev(a_idx));
        }
    }
    if was_listener {
        BUS.publish(unix_ev(wq_idx));
    }

    0
}

/// POLL* bitmask of currently ready events, shared by both poll entry points
/// so the two views stay in lockstep.
fn compute_revents(state: &UnixSocketState, handle: SocketHandle, requested: u16) -> u16 {
    let Ok(slot) = state.slots.get(handle.handle()) else {
        return 0;
    };
    match slot.state {
        SlotState::Listening { ref backlog, .. } => {
            if !backlog.is_empty() && (requested & POLLIN) != 0 {
                POLLIN
            } else {
                0
            }
        }
        SlotState::Connected {
            pair,
            side,
            peer_closed,
            ..
        } => {
            let mut revents = 0u16;
            if let Some(pair_ref) = state.pairs.get(pair) {
                if !pair_ref.recv_fifo_ref(side).is_empty() && (requested & POLLIN) != 0 {
                    revents |= POLLIN;
                }
                if pair_ref.send_fifo_ref(side).has_space() && (requested & POLLOUT) != 0 {
                    revents |= POLLOUT;
                }
            }
            if peer_closed {
                revents |= POLLHUP;
                if (requested & POLLIN) != 0 {
                    revents |= POLLIN;
                }
            }
            revents
        }
        _ => 0,
    }
}

/// Return POLL* bitmask of currently ready events for a Unix socket.
pub fn unix_poll_events(handle: SocketHandle, requested: u16) -> u16 {
    let state = UNIX_STATE.lock();
    compute_revents(&state, handle, requested)
}

/// Fused poll: register on wait queue THEN check readiness.
pub fn unix_poll_fused(handle: SocketHandle, requested: u16) -> (u16, bool) {
    let Some(wq_idx) = handle.slot_for_wq() else {
        return (0, false);
    };

    let registered = BUS.subscribe_current(unix_ev(wq_idx));

    let revents = {
        let state = UNIX_STATE.lock();
        if !state.slots.contains(handle.handle()) {
            return (0, false);
        }
        compute_revents(&state, handle, requested)
    };

    (revents, registered)
}

/// Enqueue the current task on the socket's wait queue for poll().
pub fn unix_poll_register(handle: SocketHandle) -> bool {
    let Some(wq_idx) = handle.slot_for_wq() else {
        return false;
    };
    BUS.subscribe_current(unix_ev(wq_idx))
}

pub fn unix_poll_waiter_count(handle: SocketHandle) -> usize {
    handle
        .slot_for_wq()
        .map_or(0, |wq_idx| BUS.waiter_count(unix_ev(wq_idx)))
}

/// Remove the current task from the socket's poll wait queue.
pub fn unix_poll_unregister(handle: SocketHandle) {
    let Some(wq_idx) = handle.slot_for_wq() else {
        return;
    };
    BUS.unsubscribe_current(unix_ev(wq_idx));
}

/// Set or clear non-blocking mode on a Unix socket.
pub fn unix_set_nonblocking(handle: SocketHandle, nonblocking: bool) -> i32 {
    let mut state = UNIX_STATE.lock();
    let Ok(slot) = state.slots.get_mut(handle.handle()) else {
        return Errno::EBADF.raw();
    };
    slot.nonblocking = nonblocking;
    0
}

/// Read a Unix socket's stored non-blocking flag. `None` for a stale handle.
pub fn unix_is_nonblocking(handle: SocketHandle) -> Option<bool> {
    let state = UNIX_STATE.lock();
    state.slots.get(handle.handle()).ok().map(|s| s.nonblocking)
}

/// Return the bound path for a Unix socket, if any.
pub fn unix_get_local_path(handle: SocketHandle) -> Option<[u8; UNIX_PATH_MAX]> {
    let state = UNIX_STATE.lock();
    let slot = state.slots.get(handle.handle()).ok()?;
    let path: &[u8] = match &slot.state {
        SlotState::Bound { path, .. } => path.as_slice(),
        SlotState::Listening { path, .. } => path.as_slice(),
        _ => return None,
    };
    if path.is_empty() {
        return None;
    }
    let mut out = [0u8; UNIX_PATH_MAX];
    out[..path.len()].copy_from_slice(path);
    Some(out)
}

/// Return the path length of the bound address for a Unix socket.
pub fn unix_get_local_path_len(handle: SocketHandle) -> usize {
    let state = UNIX_STATE.lock();
    let Ok(slot) = state.slots.get(handle.handle()) else {
        return 0;
    };
    match &slot.state {
        SlotState::Bound { path, .. } => path.len(),
        SlotState::Listening { path, .. } => path.len(),
        _ => 0,
    }
}

/// Return the bound path of the peer for a connected Unix socket.
pub fn unix_get_peer_path(handle: SocketHandle) -> Option<([u8; UNIX_PATH_MAX], usize)> {
    let state = UNIX_STATE.lock();
    let peer = match state.slots.get(handle.handle()).ok()?.state {
        SlotState::Connected { peer, .. } => peer,
        _ => return None,
    };
    let peer_path: &[u8] = match &state.slots.get(peer.handle()).ok()?.state {
        SlotState::Bound { path, .. } => path.as_slice(),
        SlotState::Listening { path, .. } => path.as_slice(),
        _ => return Some(([0u8; UNIX_PATH_MAX], 0)),
    };
    let len = peer_path.len();
    let mut out = [0u8; UNIX_PATH_MAX];
    if len > 0 {
        out[..len].copy_from_slice(peer_path);
    }
    Some((out, len))
}
