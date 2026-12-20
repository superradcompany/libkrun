use std::collections::HashMap;
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;

use super::super::Queue as VirtQueue;
use super::muxer::{push_packet, MuxerRx, ProxyMap};
use super::muxer_rxq::MuxerRxQ;
use super::proxy::{NewProxyType, PendingWriteBudget, Proxy, ProxyRemoval, ProxyUpdate};
use super::tsi_stream::TsiStreamProxy;

use crate::virtio::vsock::defs;
use crate::virtio::vsock::unix::{UnixAcceptorProxy, UnixPeerFilter, UnixProxy};
use crate::virtio::InterruptTransport;
use crossbeam_channel::Sender;
use rand::{rng, rngs::ThreadRng, Rng};
use utils::epoll::{ControlOperation, Epoll, EpollEvent, EventSet};
use utils::eventfd::EventFd;
use vm_memory::GuestMemoryMmap;

pub struct MuxerThread {
    cid: u64,
    pub epoll: Arc<Epoll>,
    rxq: Arc<Mutex<MuxerRxQ>>,
    proxy_map: ProxyMap,
    mem: GuestMemoryMmap,
    queue: Arc<Mutex<VirtQueue>>,
    interrupt: InterruptTransport,
    reaper_sender: Sender<u64>,
    unix_ipc_port_map: HashMap<u32, (PathBuf, bool)>,
    unix_listen_peer_filters: HashMap<u32, UnixPeerFilter>,
    tx_budget: PendingWriteBudget,
    stop_evt: EventFd,
}

impl MuxerThread {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cid: u64,
        epoll: Arc<Epoll>,
        rxq: Arc<Mutex<MuxerRxQ>>,
        proxy_map: ProxyMap,
        mem: GuestMemoryMmap,
        queue: Arc<Mutex<VirtQueue>>,
        interrupt: InterruptTransport,
        reaper_sender: Sender<u64>,
        unix_ipc_port_map: HashMap<u32, (PathBuf, bool)>,
        unix_listen_peer_filters: HashMap<u32, UnixPeerFilter>,
        tx_budget: PendingWriteBudget,
        stop_evt: EventFd,
    ) -> Self {
        MuxerThread {
            cid,
            epoll,
            rxq,
            proxy_map,
            mem,
            queue,
            interrupt,
            reaper_sender,
            unix_ipc_port_map,
            unix_listen_peer_filters,
            tx_budget,
            stop_evt,
        }
    }

    pub fn run(self) -> thread::JoinHandle<()> {
        thread::Builder::new()
            .name("vsock muxer".into())
            .spawn(|| self.work())
            .unwrap()
    }

    fn send_credit_request(&self, credit_rx: MuxerRx) {
        debug!("send_credit_request");
        push_packet(self.cid, credit_rx, &self.rxq, &self.queue, &self.mem);
    }

    pub fn update_polling(&self, id: u64, fd: RawFd, evset: EventSet) {
        debug!("update_polling id={id} fd={fd:?} evset={evset:?}");
        let _ = self
            .epoll
            .ctl(ControlOperation::Delete, fd, &EpollEvent::default());
        if !evset.is_empty() {
            let _ = self
                .epoll
                .ctl(ControlOperation::Add, fd, &EpollEvent::new(evset, id));
        }
    }

    fn process_proxy_update(&self, id: u64, update: ProxyUpdate, thread_rng: &mut ThreadRng) {
        if let Some(polling) = update.polling {
            self.update_polling(polling.0, polling.1, polling.2);
        }

        if let Some(credit_rx) = update.push_credit_req {
            debug!("send_credit_request");
            self.send_credit_request(credit_rx);
        }

        match update.remove_proxy {
            ProxyRemoval::Keep => {}
            ProxyRemoval::Immediate => {
                warn!("immediately removing proxy: {id}");
                self.proxy_map.write().unwrap().remove(&id);
            }
            ProxyRemoval::Deferred => {
                warn!("deferring proxy removal: {id}");
                if self.reaper_sender.send(id).is_err() {
                    self.proxy_map.write().unwrap().remove(&id);
                }
            }
        }

        let mut should_signal = update.signal_queue;

        if let Some((peer_port, accept_fd, family, proxy_type)) = update.new_proxy {
            let mut proxy_map = self.proxy_map.write().unwrap();
            if proxy_map.len() >= defs::MAX_ACTIVE_PROXIES {
                warn!(
                    "vsock active proxy limit ({}) reached; dropping accepted connection for port {peer_port}",
                    defs::MAX_ACTIVE_PROXIES
                );
                drop(proxy_map);
            } else {
                let mut new_id = 0u64;
                let mut local_port = 0u32;
                let mut found = false;
                for _ in 0..32 {
                    let candidate_port: u32 = thread_rng.random_range(1024..u32::MAX);
                    let candidate_id: u64 = ((peer_port as u64) << 32) | (candidate_port as u64);
                    if !proxy_map.contains_key(&candidate_id) {
                        local_port = candidate_port;
                        new_id = candidate_id;
                        found = true;
                        break;
                    }
                }
                if !found {
                    warn!("failed to allocate unique local port for reverse vsock connection on port {peer_port}");
                    drop(proxy_map);
                } else {
                    let new_proxy: Box<dyn Proxy> = match proxy_type {
                        NewProxyType::Tcp => Box::new(TsiStreamProxy::new_reverse(
                            new_id,
                            self.cid,
                            id,
                            family,
                            local_port,
                            peer_port,
                            accept_fd,
                            self.mem.clone(),
                            self.queue.clone(),
                            self.rxq.clone(),
                        )),
                        NewProxyType::Unix => Box::new(UnixProxy::new_reverse(
                            new_id,
                            self.cid,
                            local_port,
                            peer_port,
                            accept_fd,
                            self.mem.clone(),
                            self.queue.clone(),
                            self.rxq.clone(),
                            self.tx_budget.clone(),
                        )),
                    };
                    proxy_map.insert(new_id, Mutex::new(new_proxy));
                    if let Some(proxy) = proxy_map.get(&new_id) {
                        proxy.lock().unwrap().push_op_request();
                    }
                    drop(proxy_map);
                    should_signal = true;
                }
            }
        }

        if should_signal {
            debug!("signal IRQ");
            self.interrupt.signal_used_queue();
        }
    }

    fn create_listening_ipc_sockets(&self) -> HashMap<u64, UnixAcceptorProxy> {
        // Assign epoll tokens descending from `STOP_EVENT - 1` so acceptor events occupy a
        // namespace disjoint from guest-addressable `proxy_map` IDs (whose low 32 bits are
        // non-u32::MAX host ports). Acceptors are kept exclusively in this local map so guest
        // TX packets can never look up or invoke methods on them.
        let mut acceptors = HashMap::new();
        let mut next_token = u64::MAX - 1;
        for (port, (path, do_listen)) in &self.unix_ipc_port_map {
            if !do_listen {
                continue;
            }
            let token = next_token;
            next_token = next_token.saturating_sub(1);
            let peer_filter = self.unix_listen_peer_filters.get(port).cloned();
            let acceptor = match UnixAcceptorProxy::new(token, path, *port, peer_filter) {
                Ok(acceptor) => acceptor,
                Err(e) => {
                    warn!("Failed to create listening proxy at {path:?}: {e:?}");
                    continue;
                }
            };
            let fd = acceptor.pollable();
            acceptors.insert(token, acceptor);
            self.update_polling(token, fd, EventSet::IN);
        }
        acceptors
    }

    fn work(self) {
        const STOP_EVENT: u64 = u64::MAX;
        let mut thread_rng = rng();
        let mut acceptors = self.create_listening_ipc_sockets();
        let stop_fd = self.stop_evt.as_raw_fd();
        let _ = self.epoll.ctl(
            ControlOperation::Add,
            stop_fd,
            &EpollEvent::new(EventSet::IN, STOP_EVENT),
        );
        loop {
            let mut epoll_events = vec![EpollEvent::new(EventSet::empty(), 0); 32];
            match self
                .epoll
                .wait(epoll_events.len(), -1, epoll_events.as_mut_slice())
            {
                Ok(ev_cnt) => {
                    // Stop has priority over backend readiness from the same wait batch. Once the
                    // owner asks for quiescence, no additional proxy event may consume a queue or
                    // write guest memory.
                    if epoll_events[..ev_cnt]
                        .iter()
                        .any(|event| event.data() == STOP_EVENT)
                    {
                        let _ = self.stop_evt.read();
                        let _ = self.epoll.ctl(
                            ControlOperation::Delete,
                            stop_fd,
                            &EpollEvent::default(),
                        );
                        return;
                    }
                    for ev in &epoll_events[0..ev_cnt] {
                        debug!("Event: ev.data={} ev.fd={}", ev.data(), ev.fd());
                        let evset = EventSet::from_bits_truncate(ev.events);
                        let id = ev.data();

                        if let Some(acceptor) = acceptors.get_mut(&id) {
                            let mut update = acceptor.process_event(evset);
                            if !matches!(update.remove_proxy, ProxyRemoval::Keep) {
                                acceptors.remove(&id);
                                update.remove_proxy = ProxyRemoval::Keep;
                            }
                            self.process_proxy_update(id, update, &mut thread_rng);
                            continue;
                        }

                        let update = self.proxy_map.read().unwrap().get(&id).map(|proxy_lock| {
                            let mut proxy = proxy_lock.lock().unwrap();
                            proxy.process_event(evset)
                        });

                        if let Some(update) = update {
                            self.process_proxy_update(id, update, &mut thread_rng);
                        }
                    }
                }
                Err(e) => {
                    debug!("failed to consume muxer epoll event: {e}");
                }
            }
        }
    }
}
