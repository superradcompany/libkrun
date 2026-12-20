use super::{
    defs::{self, uapi},
    proxy::{ProxyRemoval, RecvPkt},
};

use nix::errno::Errno;
#[cfg(target_os = "macos")]
use nix::fcntl::FdFlag;
use nix::fcntl::{fcntl, FcntlArg, OFlag};
use nix::sys::socket::{
    accept, bind, connect, getsockopt, listen, recv, send, shutdown, socket, sockopt,
    AddressFamily, Backlog, MsgFlags, Shutdown, SockFlag, SockType, UnixAddr,
};
#[cfg(target_os = "linux")]
use nix::sys::stat::{fchmod, Mode};
use std::collections::HashMap;
use std::collections::VecDeque;
use std::io;
use std::num::Wrapping;
use std::os::fd::{AsFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// Optional peer-acceptance filter invoked on each accepted host Unix domain
/// socket before injecting the stream into the guest via virtio-vsock.
///
/// Returning `false` closes the accepted socket immediately while keeping the
/// listener active.
pub type UnixPeerFilter = Arc<dyn Fn(BorrowedFd<'_>) -> bool + Send + Sync>;

#[cfg(target_os = "macos")]
use super::super::linux_errno::linux_errno_raw;
use super::super::Queue as VirtQueue;
use super::muxer::{push_packet, MuxerRx};
use super::muxer_rxq::MuxerRxQ;
use super::packet::{TsiAcceptReq, TsiConnectReq, TsiListenReq, TsiSendtoAddr, VsockPacket};
use super::proxy::{NewProxyType, PendingWriteBudget, Proxy, ProxyError, ProxyStatus, ProxyUpdate};
use utils::epoll::EventSet;

use vm_memory::GuestMemoryMmap;

pub struct UnixProxy {
    id: u64,
    cid: u64,
    endpoint: StreamEndpoint,
    pub status: ProxyStatus,
    mem: GuestMemoryMmap,
    queue: Arc<Mutex<VirtQueue>>,
    rxq: Arc<Mutex<MuxerRxQ>>,
    path: PathBuf,
    peer_port: u32,
    local_port: u32,
    control_port: u32,
    peer_fwd_cnt: Wrapping<u32>,
    peer_buf_alloc: u32,
    tx_cnt: Wrapping<u32>,
    last_tx_cnt_sent: Wrapping<u32>,
    push_cnt: Wrapping<u32>,
    rx_cnt: Wrapping<u32>,
    pending_write: VecDeque<u8>,
    tx_budget: PendingWriteBudget,
}

impl Drop for UnixProxy {
    fn drop(&mut self) {
        self.tx_budget.release(self.pending_write.len());
    }
}

enum StreamEndpoint {
    Unix(OwnedFd),
}

impl StreamEndpoint {
    fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Unix(fd) => recv(fd.as_raw_fd(), buf, MsgFlags::MSG_DONTWAIT)
                .map_err(|err| io::Error::from_raw_os_error(err as i32)),
        }
    }

    fn write(&self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Unix(fd) => {
                #[cfg(target_os = "macos")]
                let flags = MsgFlags::empty();
                #[cfg(target_os = "linux")]
                let flags = MsgFlags::MSG_NOSIGNAL;
                send(fd.as_raw_fd(), buf, flags)
                    .map_err(|err| io::Error::from_raw_os_error(err as i32))
            }
        }
    }

    fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        match self {
            Self::Unix(fd) => shutdown(fd.as_raw_fd(), how)
                .map_err(|err| io::Error::from_raw_os_error(err as i32)),
        }
    }
}

impl AsRawFd for StreamEndpoint {
    fn as_raw_fd(&self) -> RawFd {
        match self {
            Self::Unix(fd) => fd.as_raw_fd(),
        }
    }
}

fn proxy_fd_create(id: u64) -> Result<OwnedFd, ProxyError> {
    let fd = socket(
        AddressFamily::Unix,
        SockType::Stream,
        SockFlag::empty(),
        None,
    )
    .map_err(ProxyError::CreatingSocket)?;

    // macOS forces us to do this here instead of just using SockFlag::SOCK_NONBLOCK above.
    match fcntl(&fd, FcntlArg::F_GETFL) {
        Ok(flags) => match OFlag::from_bits(flags) {
            Some(flags) => {
                if let Err(e) = fcntl(&fd, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK)) {
                    warn!("error switching to non-blocking: id={id}, err={e}");
                }
            }
            None => error!("invalid fd flags id={id}"),
        },
        Err(e) => error!("couldn't obtain fd flags id={id}, err={e}"),
    };

    #[cfg(target_os = "macos")]
    {
        // nix doesn't provide an abstraction for SO_NOSIGPIPE, fall back to libc.
        let option_value: libc::c_int = 1;
        unsafe {
            libc::setsockopt(
                fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_NOSIGPIPE,
                &option_value as *const _ as *const libc::c_void,
                std::mem::size_of_val(&option_value) as libc::socklen_t,
            )
        };
    }

    Ok(fd)
}

impl UnixProxy {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: u64,
        cid: u64,
        local_port: u32,
        control_port: u32,
        mem: GuestMemoryMmap,
        queue: Arc<Mutex<VirtQueue>>,
        rxq: Arc<Mutex<MuxerRxQ>>,
        path: PathBuf,
        tx_budget: PendingWriteBudget,
    ) -> Result<Self, ProxyError> {
        let fd = proxy_fd_create(id)?;

        Ok(UnixProxy {
            id,
            cid,
            local_port,
            peer_port: 0,
            control_port,
            endpoint: StreamEndpoint::Unix(fd),
            status: ProxyStatus::Idle,
            mem,
            queue,
            rxq,
            peer_buf_alloc: 0,
            peer_fwd_cnt: Wrapping(0),
            path,
            tx_cnt: Wrapping(0),
            last_tx_cnt_sent: Wrapping(0),
            push_cnt: Wrapping(0),
            rx_cnt: Wrapping(0),
            pending_write: VecDeque::new(),
            tx_budget,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_reverse(
        id: u64,
        cid: u64,
        local_port: u32,
        peer_port: u32,
        fd: OwnedFd,
        mem: GuestMemoryMmap,
        queue: Arc<Mutex<VirtQueue>>,
        rxq: Arc<Mutex<MuxerRxQ>>,
        tx_budget: PendingWriteBudget,
    ) -> Self {
        debug!("new_reverse: id={id} local_port={local_port} peer_port={peer_port}");
        // Accepted sockets are not guaranteed to inherit O_NONBLOCK. Keeping
        // them nonblocking prevents a slow peer from stalling the muxer.
        if let Ok(flags) = fcntl(&fd, FcntlArg::F_GETFL) {
            if let Some(flags) = OFlag::from_bits(flags) {
                if let Err(err) = fcntl(&fd, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK)) {
                    warn!("failed to make reverse Unix vsock nonblocking: {err}");
                }
            }
        }
        UnixProxy {
            id,
            cid,
            local_port,
            peer_port,
            control_port: 0,
            endpoint: StreamEndpoint::Unix(fd),
            status: ProxyStatus::ReverseInit,
            mem,
            queue,
            rxq,
            rx_cnt: Wrapping(0),
            tx_cnt: Wrapping(0),
            last_tx_cnt_sent: Wrapping(0),
            peer_buf_alloc: 0,
            peer_fwd_cnt: Wrapping(0),
            push_cnt: Wrapping(0),
            path: Default::default(),
            pending_write: VecDeque::new(),
            tx_budget,
        }
    }

    fn switch_to_connected(&mut self) {
        self.status = ProxyStatus::Connected;
    }

    /// Connect a typed AF_VSOCK route without emitting TSI control packets.
    pub fn connect_vsock(&mut self) -> Result<ProxyUpdate, i32> {
        let addr = UnixAddr::new(&self.path).map_err(|_| -libc::EINVAL)?;
        let mut update = ProxyUpdate::default();

        match connect(self.endpoint.as_raw_fd(), &addr) {
            Ok(()) => self.switch_to_connected(),
            Err(Errno::EINPROGRESS) => self.status = ProxyStatus::Connecting,
            Err(err) => {
                #[cfg(target_os = "macos")]
                return Err(-linux_errno_raw(err as i32));
                #[cfg(target_os = "linux")]
                return Err(-(err as i32));
            }
        }

        update.polling = Some((
            self.id,
            self.endpoint.as_raw_fd(),
            if self.status == ProxyStatus::Connecting {
                EventSet::IN | EventSet::OUT
            } else {
                EventSet::IN
            },
        ));
        Ok(update)
    }

    /// Record peer flow-control state while a nonblocking route connect is pending.
    pub fn prepare_vsock_connect(&mut self, pkt: &VsockPacket) {
        self.peer_buf_alloc = pkt.buf_alloc();
        self.peer_fwd_cnt = Wrapping(pkt.fwd_cnt());
        self.local_port = pkt.dst_port();
        self.peer_port = pkt.src_port();
    }

    /// Confirm a completed route connection to the guest.
    pub fn confirm_vsock_connect(&mut self, pkt: &VsockPacket) {
        self.prepare_vsock_connect(pkt);
        self.push_vsock_connect_response();
    }

    fn push_vsock_connect_response(&self) {
        let rx = MuxerRx::OpResponse {
            local_port: self.local_port,
            peer_port: self.peer_port,
        };
        push_packet(self.cid, rx, &self.rxq, &self.queue, &self.mem);
    }

    fn push_connect_rsp(&self, result: i32) {
        debug!(
            "push_connect_rsp: id: {}, control_port: {}, result: {}",
            self.id, self.control_port, result
        );

        // This response goes to the control port (DGRAM).
        let rx = MuxerRx::ConnResponse {
            local_port: 1025,
            peer_port: self.control_port,
            result,
        };
        push_packet(self.cid, rx, &self.rxq, &self.queue, &self.mem);
    }

    fn push_reset(&self) {
        debug!(
            "push_reset: id: {}, peer_port: {}, local_port: {}",
            self.id, self.peer_port, self.local_port
        );

        let rx = MuxerRx::Reset {
            local_port: self.local_port,
            peer_port: self.peer_port,
            fwd_cnt: self.tx_cnt.0,
        };

        push_packet(self.cid, rx, &self.rxq, &self.queue, &self.mem);
    }

    fn peer_avail_credit(&self) -> usize {
        (Wrapping(self.peer_buf_alloc) - (self.rx_cnt - self.peer_fwd_cnt)).0 as usize
    }

    fn recv_to_pkt(&self, pkt: &mut VsockPacket) -> RecvPkt {
        if let Some(buf) = pkt.buf_mut() {
            let peer_credit = self.peer_avail_credit();
            let max_len = std::cmp::min(buf.len(), peer_credit);

            debug!(
                "recv_to_pkt: peer_avail_credit={}, buf.len={}, max_len={}",
                self.peer_avail_credit(),
                buf.len(),
                max_len
            );

            if max_len == 0 {
                return RecvPkt::WaitForCredit;
            }

            match self.endpoint.read(&mut buf[..max_len]) {
                Ok(cnt) => {
                    if cnt > max_len {
                        warn!(
                            "vsock backend returned invalid read length: count={cnt}, capacity={max_len}"
                        );
                        return RecvPkt::Error;
                    }
                    debug!("recv cnt={cnt}");
                    if cnt > 0 {
                        debug!("recv rx_cnt={}", self.rx_cnt);
                        RecvPkt::Read(cnt)
                    } else {
                        RecvPkt::Close
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => RecvPkt::Error,
                Err(e) => {
                    debug!("recv_pkt: recv error: {e:?}");
                    RecvPkt::Error
                }
            }
        } else {
            debug!("recv_pkt: pkt without buf");
            RecvPkt::Error
        }
    }

    fn recv_pkt(&mut self) -> (bool, bool) {
        let mut have_used = false;
        let mut wait_credit = false;
        let mut queue = self.queue.lock().unwrap();

        while let Some(head) = queue.pop(&self.mem) {
            let len = match VsockPacket::from_rx_virtq_head(&head) {
                Ok(mut pkt) => match self.recv_to_pkt(&mut pkt) {
                    RecvPkt::WaitForCredit => {
                        wait_credit = true;
                        0
                    }
                    RecvPkt::Read(cnt) => {
                        self.rx_cnt += Wrapping(cnt as u32);
                        self.init_data_pkt(&mut pkt);
                        pkt.set_len(cnt as u32);
                        pkt.hdr().len() + cnt
                    }
                    RecvPkt::Close => {
                        self.status = ProxyStatus::Closed;
                        0
                    }
                    RecvPkt::Error => 0,
                },
                Err(e) => {
                    debug!("recv_pkt: RX queue error: {e:?}");
                    0
                }
            };

            if len == 0 {
                queue.undo_pop();
                break;
            } else {
                have_used = true;
                self.push_cnt += Wrapping(len as u32);
                debug!(
                    "recv_pkt: pushing packet with {} bytes, push_cnt={}",
                    len, self.push_cnt
                );
                if let Err(e) = queue.add_used(&self.mem, head.index, len as u32) {
                    error!("failed to add used elements to the queue: {e:?}");
                }
            }
        }

        debug!("recv_pkt: have_used={have_used}");
        (have_used, wait_credit)
    }

    fn flush_pending_write(&mut self) -> io::Result<usize> {
        let mut total_written = 0;
        while !self.pending_write.is_empty() {
            let (front, back) = self.pending_write.as_slices();
            let buf = if front.is_empty() { back } else { front };
            match self.endpoint.write(buf) {
                Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
                Ok(written) => {
                    if written > buf.len() {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "vsock backend returned a write length larger than its input",
                        ));
                    }
                    self.pending_write.drain(..written);
                    self.tx_budget.release(written);
                    self.tx_cnt += Wrapping(written as u32);
                    total_written += written;
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(total_written),
                Err(err) => return Err(err),
            }
        }
        Ok(total_written)
    }

    fn has_pending_credit(&self) -> bool {
        matches!(
            self.status,
            ProxyStatus::Connected | ProxyStatus::WaitingCreditUpdate
        ) && self.tx_cnt != self.last_tx_cnt_sent
    }

    fn maybe_push_credit_update(&mut self, update: &mut ProxyUpdate) {
        if !self.has_pending_credit() {
            return;
        }
        let mut queue = self.queue.lock().unwrap();
        let mut rxq = self.rxq.lock().unwrap();
        while rxq.is_empty() {
            let Some(head) = queue.pop(&self.mem) else {
                break;
            };
            let len = match VsockPacket::from_rx_virtq_head(&head) {
                Ok(mut pkt) => {
                    self.init_data_pkt(&mut pkt);
                    pkt.set_op(uapi::VSOCK_OP_CREDIT_UPDATE)
                        .set_len(0)
                        .set_flags(0);
                    pkt.hdr().len() as u32
                }
                Err(err) => {
                    debug!("unix vsock credit RX queue error: {err:?}");
                    0
                }
            };
            if let Err(err) = queue.add_used(&self.mem, head.index, len) {
                error!("failed to publish unix vsock credit: {err:?}");
                return;
            }
            update.signal_queue = true;
            if len != 0 {
                self.last_tx_cnt_sent = self.tx_cnt;
                return;
            }
        }
        if rxq.push_credit_update(self.local_port, self.peer_port, self.tx_cnt.0) {
            self.last_tx_cnt_sent = self.tx_cnt;
            update.signal_queue = true;
        }
    }

    fn fail(&mut self, update: &mut ProxyUpdate, context: &str, err: &io::Error) {
        warn!("{context}: {err}");
        self.push_reset();
        self.status = ProxyStatus::Closed;
        update.signal_queue = true;
        update.remove_proxy = ProxyRemoval::Deferred;
        update.polling = Some((self.id, self.endpoint.as_raw_fd(), EventSet::empty()));
    }

    fn connected_poll_events(&self) -> EventSet {
        if self.pending_write.is_empty() {
            EventSet::IN
        } else {
            EventSet::IN | EventSet::OUT
        }
    }

    fn init_data_pkt(&self, pkt: &mut VsockPacket) {
        debug!(
            "init_data_pkt: id={}, local_port={}, peer_port={}",
            self.id, self.local_port, self.peer_port
        );

        pkt.set_op(uapi::VSOCK_OP_RW)
            .set_src_cid(uapi::VSOCK_HOST_CID)
            .set_dst_cid(self.cid)
            .set_src_port(self.local_port)
            .set_dst_port(self.peer_port)
            .set_type(uapi::VSOCK_TYPE_STREAM)
            .set_buf_alloc(defs::CONN_TX_BUF_SIZE as u32)
            .set_fwd_cnt(self.tx_cnt.0);
    }
}

impl Proxy for UnixProxy {
    fn id(&self) -> u64 {
        self.id
    }

    fn pollable(&self) -> RawFd {
        self.as_raw_fd()
    }

    fn status(&self) -> ProxyStatus {
        self.status
    }

    fn connect(&mut self, _pkt: &VsockPacket, _req: TsiConnectReq) -> ProxyUpdate {
        let mut update = ProxyUpdate::default();

        let addr = match UnixAddr::new(&self.path) {
            Ok(addr) => addr,
            Err(err) => {
                warn!(
                    "invalid Unix socket path for vsock route {:?}: {err}",
                    self.path
                );
                self.push_connect_rsp(-libc::EINVAL);
                update.signal_queue = true;
                update.remove_proxy = ProxyRemoval::Immediate;
                return update;
            }
        };

        let result = match connect(self.endpoint.as_raw_fd(), &addr) {
            Ok(()) => {
                debug!("connect: Connected");
                self.switch_to_connected();
                0
            }
            Err(nix::errno::Errno::EINPROGRESS) => {
                debug!("connect: Connecting");
                self.status = ProxyStatus::Connecting;
                0
            }
            Err(e) => {
                debug!("Error connecting: {e}");
                #[cfg(target_os = "macos")]
                let errno = -linux_errno_raw(Errno::last_raw());
                #[cfg(target_os = "linux")]
                let errno = -Errno::last_raw();
                errno
            }
        };

        if self.status == ProxyStatus::Connecting {
            update.polling = Some((
                self.id,
                self.endpoint.as_raw_fd(),
                EventSet::IN | EventSet::OUT,
            ));
        } else {
            if self.status == ProxyStatus::Connected {
                update.polling = Some((self.id, self.endpoint.as_raw_fd(), EventSet::IN));
            }
            self.push_connect_rsp(result);
        }

        update
    }

    fn confirm_connect(&mut self, pkt: &VsockPacket) -> Option<ProxyUpdate> {
        debug!(
            "confirm_connect: local_port={} peer_port={}, src_port={}, dst_port={}",
            pkt.dst_port(),
            pkt.src_port(),
            self.local_port,
            self.peer_port,
        );

        self.confirm_vsock_connect(pkt);

        None
    }

    fn getpeername(&mut self, _pkt: &VsockPacket) {
        warn!(
            "unix vsock proxy received unexpected TSI getpeername: id={}",
            self.id
        );
    }

    fn sendmsg(&mut self, pkt: &VsockPacket) -> ProxyUpdate {
        let mut update = ProxyUpdate::default();

        let Some(buf) = pkt.payload() else {
            let err = io::Error::new(
                io::ErrorKind::InvalidData,
                "vsock packet payload does not match its declared length",
            );
            self.fail(&mut update, "invalid unix vsock packet", &err);
            update.remove_proxy = ProxyRemoval::Immediate;
            return update;
        };

        if let Err(err) = self.flush_pending_write() {
            self.fail(&mut update, "vsock backend write failed", &err);
            return update;
        }

        if buf.len() > defs::CONN_TX_BUF_SIZE.saturating_sub(self.pending_write.len())
            || !self.tx_budget.try_reserve(buf.len())
        {
            let err = io::Error::new(
                io::ErrorKind::InvalidData,
                "guest exceeded the unix vsock stream receive window",
            );
            self.fail(&mut update, "invalid unix vsock stream credit", &err);
            update.remove_proxy = ProxyRemoval::Immediate;
            return update;
        }

        self.pending_write.extend(buf);
        if let Err(err) = self.flush_pending_write() {
            self.fail(&mut update, "vsock backend write failed", &err);
            return update;
        }
        self.maybe_push_credit_update(&mut update);
        update.polling = Some((
            self.id,
            self.endpoint.as_raw_fd(),
            self.connected_poll_events(),
        ));

        debug!("sendmsg len={}", buf.len());

        update
    }

    fn sendto_addr(&mut self, _req: TsiSendtoAddr) -> ProxyUpdate {
        warn!(
            "unix vsock proxy received unexpected TSI sendto: id={}",
            self.id
        );
        ProxyUpdate::default()
    }

    fn listen(
        &mut self,
        _pkt: &VsockPacket,
        _req: TsiListenReq,
        _host_port_map: &Option<HashMap<u16, u16>>,
    ) -> ProxyUpdate {
        warn!(
            "unix vsock proxy received unexpected TSI listen: id={}",
            self.id
        );
        ProxyUpdate::default()
    }

    fn accept(&mut self, _req: TsiAcceptReq) -> ProxyUpdate {
        warn!(
            "unix vsock proxy received unexpected TSI accept: id={}",
            self.id
        );
        ProxyUpdate::default()
    }

    fn update_peer_credit(&mut self, pkt: &VsockPacket) -> ProxyUpdate {
        debug!(
            "update_credit: buf_alloc={} rx_cnt={} fwd_cnt={}",
            pkt.buf_alloc(),
            self.rx_cnt,
            pkt.fwd_cnt()
        );
        self.peer_buf_alloc = pkt.buf_alloc();
        self.peer_fwd_cnt = Wrapping(pkt.fwd_cnt());

        self.status = ProxyStatus::Connected;
        self.kick();

        ProxyUpdate {
            polling: Some((
                self.id,
                self.endpoint.as_raw_fd(),
                self.connected_poll_events(),
            )),
            ..Default::default()
        }
    }

    fn push_op_request(&self) {
        debug!(
            "push_op_request: id={}, local_port={} peer_port={}",
            self.id, self.local_port, self.peer_port
        );

        // This packet goes to the connection.
        let rx = MuxerRx::OpRequest {
            local_port: self.local_port,
            peer_port: self.peer_port,
        };
        push_packet(self.cid, rx, &self.rxq, &self.queue, &self.mem);
    }

    fn process_op_response(&mut self, pkt: &VsockPacket) -> ProxyUpdate {
        debug!(
            "process_op_response: id={} src_port={} dst_port={}",
            self.id,
            pkt.src_port(),
            pkt.dst_port()
        );

        self.peer_buf_alloc = pkt.buf_alloc();
        self.peer_fwd_cnt = Wrapping(pkt.fwd_cnt());

        self.switch_to_connected();

        ProxyUpdate {
            polling: Some((
                self.id,
                self.endpoint.as_raw_fd(),
                self.connected_poll_events(),
            )),
            ..Default::default()
        }
    }

    fn enqueue_accept(&mut self) {
        warn!(
            "unix vsock proxy received unexpected enqueue_accept: id={}",
            self.id
        );
    }

    fn shutdown(&mut self, pkt: &VsockPacket) {
        let recv_off = pkt.flags() & uapi::VSOCK_FLAGS_SHUTDOWN_RCV != 0;
        let send_off = pkt.flags() & uapi::VSOCK_FLAGS_SHUTDOWN_SEND != 0;

        let how = if recv_off && send_off {
            Shutdown::Both
        } else if recv_off {
            Shutdown::Read
        } else {
            Shutdown::Write
        };

        if let Err(e) = self.endpoint.shutdown(how) {
            warn!("error sending shutdown to socket: {e}");
        }
    }

    fn release(&mut self) -> ProxyUpdate {
        debug!(
            "release: id={}, tx_cnt={}, last_tx_cnt={}",
            self.id, self.tx_cnt, self.last_tx_cnt_sent
        );
        let remove_proxy = ProxyRemoval::Deferred;

        ProxyUpdate {
            remove_proxy,
            ..Default::default()
        }
    }

    fn process_event(&mut self, evset: EventSet) -> ProxyUpdate {
        let mut update = ProxyUpdate::default();

        if evset.contains(EventSet::HANG_UP) {
            debug!("process_event: HANG_UP");

            self.push_reset();

            self.status = ProxyStatus::Closed;
            update.polling = Some((self.id, self.endpoint.as_raw_fd(), EventSet::empty()));
            update.signal_queue = true;
            update.remove_proxy = ProxyRemoval::Deferred;

            return update;
        }

        if evset.contains(EventSet::IN) {
            debug!("process_event: IN");
            if self.status == ProxyStatus::Connected {
                if !self.pending_write.is_empty() {
                    if let Err(err) = self.flush_pending_write() {
                        self.fail(&mut update, "vsock backend write failed", &err);
                        return update;
                    }
                    self.maybe_push_credit_update(&mut update);
                }
                let (signal_queue, wait_credit) = self.recv_pkt();
                update.signal_queue |= signal_queue;

                if wait_credit && self.status != ProxyStatus::WaitingCreditUpdate {
                    self.status = ProxyStatus::WaitingCreditUpdate;
                    let rx = MuxerRx::CreditRequest {
                        local_port: self.local_port,
                        peer_port: self.peer_port,
                        fwd_cnt: self.tx_cnt.0,
                    };
                    update.push_credit_req = Some(rx);
                }

                if self.status == ProxyStatus::Closed {
                    debug!(
                        "process_event: endpoint closed, sending reset: id={}",
                        self.id
                    );

                    self.push_reset();
                    update.signal_queue = true;
                    update.polling =
                        Some((self.id(), self.endpoint.as_raw_fd(), EventSet::empty()));
                    return update;
                } else if self.status == ProxyStatus::WaitingCreditUpdate {
                    debug!("process_event: WaitingCreditUpdate");
                    update.polling =
                        Some((self.id(), self.endpoint.as_raw_fd(), EventSet::empty()));
                }
            } else {
                debug!("EventSet::IN while not connected: {:?}", self.status);
            }
        }

        if evset.contains(EventSet::OUT) {
            debug!("process_event: OUT");
            if self.status == ProxyStatus::Connecting {
                let connect_error = match &self.endpoint {
                    StreamEndpoint::Unix(fd) => {
                        getsockopt(fd, sockopt::SocketError).unwrap_or(libc::EIO)
                    }
                };
                if connect_error != 0 {
                    warn!("Unix vsock connect failed asynchronously: errno {connect_error}");
                    self.push_reset();
                    self.status = ProxyStatus::Closed;
                    update.signal_queue = true;
                    update.remove_proxy = ProxyRemoval::Deferred;
                    update.polling =
                        Some((self.id(), self.endpoint.as_raw_fd(), EventSet::empty()));
                    return update;
                }
                self.switch_to_connected();
                self.push_vsock_connect_response();
                update.signal_queue = true;
                if let Err(err) = self.flush_pending_write() {
                    self.fail(
                        &mut update,
                        "vsock backend write failed after connect",
                        &err,
                    );
                    return update;
                }
                self.maybe_push_credit_update(&mut update);
                update.polling = Some((
                    self.id(),
                    self.endpoint.as_raw_fd(),
                    self.connected_poll_events(),
                ));
            } else if self.status == ProxyStatus::Connected {
                if let Err(err) = self.flush_pending_write() {
                    self.fail(&mut update, "vsock backend write failed", &err);
                    return update;
                }
                self.maybe_push_credit_update(&mut update);
                update.polling = Some((
                    self.id(),
                    self.endpoint.as_raw_fd(),
                    self.connected_poll_events(),
                ));
            } else {
                error!("EventSet::OUT in unexpected state: {:?}", self.status);
            }
        }

        update
    }

    fn retry_credit(&mut self) -> bool {
        let mut update = ProxyUpdate::default();
        self.maybe_push_credit_update(&mut update);
        update.signal_queue
    }
}

impl AsRawFd for UnixProxy {
    fn as_raw_fd(&self) -> RawFd {
        self.endpoint.as_raw_fd()
    }
}

pub struct UnixAcceptorProxy {
    id: u64,
    fd: OwnedFd,
    peer_port: u32,
    peer_filter: Option<UnixPeerFilter>,
}

impl UnixAcceptorProxy {
    pub fn new(
        id: u64,
        path: &PathBuf,
        peer_port: u32,
        peer_filter: Option<UnixPeerFilter>,
    ) -> Result<Self, ProxyError> {
        #[cfg(target_os = "linux")]
        let sock_flags = SockFlag::SOCK_CLOEXEC;
        #[cfg(not(target_os = "linux"))]
        let sock_flags = SockFlag::empty();
        let fd = socket(AddressFamily::Unix, SockType::Stream, sock_flags, None)
            .map_err(ProxyError::CreatingSocket)?;
        #[cfg(target_os = "macos")]
        fcntl(&fd, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC)).map_err(ProxyError::CreatingSocket)?;
        // Restrict the unbound socket inode to 0o600 before bind() so Linux
        // materializes the filesystem socket with owner-only permissions
        // atomically without mutating process-wide umask.
        #[cfg(target_os = "linux")]
        fchmod(&fd, Mode::S_IRUSR | Mode::S_IWUSR).map_err(ProxyError::CreatingSocket)?;
        bind(
            fd.as_raw_fd(),
            &UnixAddr::new(path).map_err(ProxyError::CreatingSocket)?,
        )
        .map_err(ProxyError::CreatingSocket)?;
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        listen(&fd, Backlog::new(5).map_err(ProxyError::CreatingSocket)?)
            .map_err(ProxyError::CreatingSocket)?;
        Ok(UnixAcceptorProxy {
            id,
            fd,
            peer_port,
            peer_filter,
        })
    }

    pub fn pollable(&self) -> RawFd {
        self.as_raw_fd()
    }

    pub fn process_event(&mut self, evset: EventSet) -> ProxyUpdate {
        let mut update = ProxyUpdate::default();

        if evset.contains(EventSet::HANG_UP) {
            debug!("process_event: HANG_UP");
            update.polling = Some((self.id, self.fd.as_raw_fd(), EventSet::empty()));
            update.signal_queue = true;
            update.remove_proxy = ProxyRemoval::Deferred;
            return update;
        }
        if evset.contains(EventSet::IN) {
            match accept(self.fd.as_raw_fd()) {
                Ok(accept_fd) => {
                    // Safe because we've just obtained the FD from the `accept` call above.
                    let new_fd = unsafe { OwnedFd::from_raw_fd(accept_fd) };
                    if let Some(filter) = &self.peer_filter {
                        if !filter(new_fd.as_fd()) {
                            warn!(
                                "rejected Unix vsock peer connection: id={}, port={}",
                                self.id, self.peer_port
                            );
                            return update;
                        }
                    }
                    update.new_proxy = Some((
                        self.peer_port,
                        new_fd,
                        AddressFamily::Unix,
                        NewProxyType::Unix,
                    ));
                    update.signal_queue = true;
                }
                Err(e) => warn!("error accepting connection: id={}, err={}", self.id, e),
            };
        }
        update
    }
}

impl AsRawFd for UnixAcceptorProxy {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

#[cfg(test)]
mod tests {
    use nix::sys::socket::{socketpair, AddressFamily, SockFlag, SockType};
    use vm_memory::GuestAddress;

    use super::*;

    // Like the custom stream proxy, a Unix proxy's reset carries the
    // connection's forwarded count: once the guest has sent more than one
    // window, a fwd_cnt of 0 would leave its send credit clamped to zero.
    #[test]
    fn reset_carries_the_forwarded_count() {
        let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x1000)]).unwrap();
        let (fd, _peer) = socketpair(
            AddressFamily::Unix,
            SockType::Stream,
            None,
            SockFlag::empty(),
        )
        .unwrap();
        // The virtqueue is not ready, so the reset is left in the muxer queue.
        let rxq = Arc::new(Mutex::new(MuxerRxQ::new()));
        let mut proxy = UnixProxy::new_reverse(
            1,
            3,
            1025,
            2000,
            fd,
            mem,
            Arc::new(Mutex::new(VirtQueue::new(256))),
            rxq.clone(),
            PendingWriteBudget::new(defs::MAX_TOTAL_TX_BUF_BYTES),
        );
        let sent = (defs::CONN_TX_BUF_SIZE + 1024 * 1024) as u32;
        proxy.tx_cnt = Wrapping(sent);

        proxy.push_reset();
        assert!(matches!(
            rxq.lock().unwrap().pop(),
            Some(MuxerRx::Reset {
                local_port: 1025,
                peer_port: 2000,
                fwd_cnt,
            }) if fwd_cnt == sent
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn unix_acceptor_proxy_sets_0600_mode_and_applies_peer_filter() {
        use std::os::unix::fs::MetadataExt;
        use std::os::unix::net::UnixStream;
        use std::sync::atomic::{AtomicBool, Ordering};

        let dir = utils::tempfile::TempFile::new().unwrap();
        let path = dir.as_path().with_extension("sock");
        let _ = std::fs::remove_file(&path);

        let allow = Arc::new(AtomicBool::new(false));
        let allow_cb = Arc::clone(&allow);
        let filter: UnixPeerFilter = Arc::new(move |_fd| allow_cb.load(Ordering::SeqCst));
        let mut proxy = UnixAcceptorProxy::new(1, &path, 5000, Some(filter)).unwrap();

        let mode = std::fs::symlink_metadata(&path).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o600, "UnixAcceptorProxy must bind with 0600 mode");

        let _rejected_client = UnixStream::connect(&path).unwrap();
        let rejected_update = proxy.process_event(EventSet::IN);
        assert!(rejected_update.new_proxy.is_none());

        allow.store(true, Ordering::SeqCst);
        let _accepted_client = UnixStream::connect(&path).unwrap();
        let accepted_update = proxy.process_event(EventSet::IN);
        assert!(accepted_update.new_proxy.is_some());

        let _ = std::fs::remove_file(&path);
    }
}
