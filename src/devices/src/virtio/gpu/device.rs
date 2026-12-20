use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use crossbeam_channel::Sender;
use utils::eventfd::{EventFd, EFD_NONBLOCK};
use vm_memory::{ByteValued, GuestMemoryMmap};

use super::super::{
    fs::ExportTable, ActivateError, ActivateResult, DeviceQueue, DeviceState, QueueConfig,
    VirtioDevice, VirtioShmRegion, VirtioStateError,
};
use super::defs;
use super::defs::uapi;
use super::defs::uapi::virtio_gpu_config;
use super::virtio_gpu::GpuConfig;
use super::worker::{GpuWorkerState, Worker};
use crate::virtio::display::DisplayInfo;
use crate::virtio::InterruptTransport;
use krun_display::DisplayBackend;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use utils::worker_message::WorkerMessage;

// Supported features.
pub(crate) const AVAIL_FEATURES: u64 = (1u64 << uapi::VIRTIO_F_VERSION_1)
    | (1u64 << uapi::VIRTIO_GPU_F_VIRGL)
    | (1u64 << uapi::VIRTIO_GPU_F_EDID)
    | (1u64 << uapi::VIRTIO_GPU_F_RESOURCE_UUID)
    | (1u64 << uapi::VIRTIO_GPU_F_RESOURCE_BLOB)
    | (1u64 << uapi::VIRTIO_GPU_F_CONTEXT_INIT);

const QUEUE_SIZE: u16 = 256;
static QUEUE_CONFIG: [QueueConfig; defs::NUM_QUEUES] =
    [QueueConfig::new(QUEUE_SIZE); defs::NUM_QUEUES];

pub struct Gpu {
    pub(crate) avail_features: u64,
    pub(crate) acked_features: u64,
    pub(crate) device_state: DeviceState,
    shm_region: Option<VirtioShmRegion>,
    virgl_flags: u32,
    gpu_config: GpuConfig,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    map_sender: Sender<WorkerMessage>,
    export_table: Option<ExportTable>,
    displays: Box<[DisplayInfo]>,
    display_backend: DisplayBackend<'static>,
    worker_thread: Option<JoinHandle<GpuWorkerState>>,
    worker_stopfd: EventFd,
    worker_barrier_fd: EventFd,
    worker_barrier_ack: Option<crossbeam_channel::Receiver<Option<String>>>,
    active_state: Arc<AtomicBool>,
    quiesced_active_detail: Option<String>,
}

impl Gpu {
    pub fn new(
        virgl_flags: u32,
        displays: Box<[DisplayInfo]>,
        display_backend: DisplayBackend<'static>,
        #[cfg(any(target_os = "linux", target_os = "macos"))] map_sender: Sender<WorkerMessage>,
    ) -> super::Result<Gpu> {
        Self::with_config(
            virgl_flags,
            GpuConfig::default(),
            displays,
            display_backend,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            map_sender,
        )
    }

    pub fn with_config(
        virgl_flags: u32,
        gpu_config: GpuConfig,
        displays: Box<[DisplayInfo]>,
        display_backend: DisplayBackend<'static>,
        #[cfg(any(target_os = "linux", target_os = "macos"))] map_sender: Sender<WorkerMessage>,
    ) -> super::Result<Gpu> {
        let worker_stopfd = EventFd::new(EFD_NONBLOCK).map_err(super::GpuError::EventFd)?;
        let worker_barrier_fd = EventFd::new(EFD_NONBLOCK).map_err(super::GpuError::EventFd)?;
        Ok(Gpu {
            avail_features: AVAIL_FEATURES,
            acked_features: 0,
            device_state: DeviceState::Inactive,
            shm_region: None,
            virgl_flags,
            gpu_config,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            map_sender,
            export_table: None,
            displays,
            display_backend,
            worker_thread: None,
            worker_stopfd,
            worker_barrier_fd,
            worker_barrier_ack: None,
            active_state: Arc::new(AtomicBool::new(false)),
            quiesced_active_detail: None,
        })
    }

    pub fn id(&self) -> &str {
        defs::GPU_DEV_ID
    }

    pub fn set_shm_region(&mut self, shm_region: VirtioShmRegion) {
        debug!("virtio_gpu: set_shm_region");
        self.shm_region = Some(shm_region);
    }

    pub fn set_export_table(&mut self, export_table: ExportTable) {
        self.export_table = Some(export_table);
    }

    /*
    pub fn process_ctl(&mut self) -> bool {
        debug!("gpu: process_ctl()");
        let mem = match self.device_state {
            DeviceState::Activated(ref mem) => mem,
            // This should never happen, it's been already validated in the event handler.
            DeviceState::Inactive => unreachable!(),
        };

        let mut have_used = false;

        //while let Some(head) = self.queues[CTL_INDEX].pop(mem) {
        if let Some(head) = self.queues[CTL_INDEX].pop(mem) {
            let index = head.index;
            let mut written = 0;
            for desc in head.into_iter() {
                error!("gpu: process_ctl() unimplemented");
                self.queues[CTL_INDEX].go_to_previous_position();
                break;
            }

            have_used = true;
            self.queues[CTL_INDEX].add_used(mem, index, written);
        }

        have_used
    }

    pub fn process_cur(&mut self) -> bool {
        debug!("gpu: process_cur()");
        let mem = match self.device_state {
            DeviceState::Activated(ref mem) => mem,
            // This should never happen, it's been already validated in the event handler.
            DeviceState::Inactive => unreachable!(),
        };

        let mut have_used = false;

        while let Some(head) = self.queues[CTL_INDEX].pop(mem) {
            let index = head.index;
            let mut written = 0;
            for desc in head.into_iter() {
                error!("gpu: process_cur() unimplemented");
                self.queues[CTL_INDEX].go_to_previous_position();
                break;
            }

            have_used = true;
            self.queues[CTL_INDEX].add_used(mem, index, written);
        }

        have_used
    }
    */
}

impl VirtioDevice for Gpu {
    fn avail_features(&self) -> u64 {
        self.avail_features
    }

    fn acked_features(&self) -> u64 {
        self.acked_features
    }

    fn set_acked_features(&mut self, acked_features: u64) {
        self.acked_features = acked_features
    }

    fn device_type(&self) -> u32 {
        uapi::VIRTIO_ID_GPU
    }

    fn device_name(&self) -> &str {
        "gpu"
    }

    fn queue_config(&self) -> &[QueueConfig] {
        &QUEUE_CONFIG
    }

    fn read_config(&self, offset: u64, mut data: &mut [u8]) {
        let config = virtio_gpu_config {
            events_read: 0,
            events_clear: 0,
            num_scanouts: self.displays.len() as u32,
            num_capsets: 5,
        };

        let config_slice = config.as_slice();
        let config_len = config_slice.len() as u64;
        if offset >= config_len {
            error!("Failed to read config space");
            return;
        }
        if let Some(end) = offset.checked_add(data.len() as u64) {
            // This write can't fail, offset and end are checked against config_len.
            data.write_all(&config_slice[offset as usize..std::cmp::min(end, config_len) as usize])
                .unwrap();
        }
    }

    fn write_config(&mut self, offset: u64, data: &[u8]) {
        warn!(
            "gpu: guest driver attempted to write device config (offset={:x}, len={:x})",
            offset,
            data.len()
        );
    }

    fn activate(
        &mut self,
        mem: GuestMemoryMmap,
        interrupt: InterruptTransport,
        queues: Vec<DeviceQueue>,
    ) -> ActivateResult {
        if self.worker_thread.is_some() {
            error!("virtio_gpu: worker thread already running during activate");
            return Err(ActivateError::BadActivate);
        }

        let [control_q, cursor_q]: [_; defs::NUM_QUEUES] = queues.try_into().map_err(|_| {
            error!(
                "Cannot perform activate. Expected {} queue(s)",
                defs::NUM_QUEUES
            );
            ActivateError::BadActivate
        })?;

        let shm_region = match self.shm_region.as_ref() {
            Some(s) => s.clone(),
            None => {
                error!("virtio_gpu: missing SHM region");
                return Err(ActivateError::BadActivate);
            }
        };

        // Drain any stale stop/barrier signals before starting a fresh worker thread.
        let _ = self.worker_stopfd.read();
        let _ = self.worker_barrier_fd.read();
        let stop_fd = self.worker_stopfd.try_clone().map_err(|e| {
            error!("virtio_gpu: failed to clone stop_fd: {e:?}");
            ActivateError::BadActivate
        })?;
        let barrier_fd = self.worker_barrier_fd.try_clone().map_err(|e| {
            error!("virtio_gpu: failed to clone barrier_fd: {e:?}");
            ActivateError::BadActivate
        })?;
        let (barrier_tx, barrier_rx) = crossbeam_channel::unbounded();

        let worker = Worker::new(
            control_q,
            cursor_q,
            stop_fd,
            barrier_fd,
            barrier_tx,
            mem.clone(),
            interrupt.clone(),
            shm_region,
            self.virgl_flags,
            self.gpu_config.clone(),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            self.map_sender.clone(),
            self.export_table.take(),
            self.displays.clone(),
            self.display_backend,
            self.active_state.clone(),
        );
        self.worker_barrier_ack = Some(barrier_rx);
        self.worker_thread = Some(worker.run());
        self.quiesced_active_detail = None;

        self.device_state = DeviceState::Activated(mem, interrupt);

        Ok(())
    }

    fn is_activated(&self) -> bool {
        self.device_state.is_activated()
    }

    fn reset(&mut self) -> bool {
        self.worker_barrier_ack = None;
        if let Some(handle) = self.worker_thread.take() {
            if let Err(e) = self.worker_stopfd.write(1) {
                error!("virtio_gpu: failed to signal worker stop during reset: {e:?}");
            }
            if let Ok(state) = handle.join() {
                self.export_table = state.export_table;
            }
        }
        self.quiesced_active_detail = None;
        self.device_state = DeviceState::Inactive;
        true
    }

    fn supports_quiesce(&self) -> bool {
        true
    }

    fn can_capture_state(&self) -> Result<(), VirtioStateError> {
        if let Some(ref detail) = self.quiesced_active_detail {
            return Err(VirtioStateError::Device(std::io::Error::other(format!(
                "virtio_gpu: cannot capture snapshot while GPU resources, contexts, or fences are active ({detail})"
            ))));
        }
        // Synchronize with the live worker loop so any command dequeued just before vCPU pause
        // is drained and reflected accurately without tearing down VirglRenderer.
        if let Some(ref barrier_rx) = self.worker_barrier_ack {
            self.worker_barrier_fd.write(1).map_err(|e| {
                VirtioStateError::Device(std::io::Error::other(format!(
                    "virtio_gpu: failed signaling worker barrier before snapshot: {e}"
                )))
            })?;
            let detail = barrier_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .map_err(|_| {
                    VirtioStateError::Device(std::io::Error::other(
                        "virtio_gpu: timed out synchronizing with worker before snapshot",
                    ))
                })?;
            if let Some(detail) = detail {
                return Err(VirtioStateError::Device(std::io::Error::other(format!(
                    "virtio_gpu: cannot capture snapshot while GPU resources, contexts, or fences are active ({detail})"
                ))));
            }
        }
        if self.active_state.load(Ordering::Acquire) {
            return Err(VirtioStateError::Device(std::io::Error::other(
                "virtio_gpu: cannot capture snapshot while GPU resources, contexts, or fences are active",
            )));
        }
        Ok(())
    }

    fn quiesce(&mut self) -> Result<Vec<DeviceQueue>, VirtioStateError> {
        self.worker_barrier_ack = None;
        let Some(handle) = self.worker_thread.take() else {
            self.device_state = DeviceState::Inactive;
            self.quiesced_active_detail = None;
            return Ok(Vec::new());
        };
        if let Err(e) = self.worker_stopfd.write(1) {
            self.worker_thread = Some(handle);
            return Err(VirtioStateError::Device(std::io::Error::other(format!(
                "virtio_gpu: failed to signal worker stop: {e}"
            ))));
        }
        let state = handle.join().map_err(|_| {
            VirtioStateError::Device(std::io::Error::other(
                "virtio_gpu: worker thread panicked during quiesce",
            ))
        })?;
        self.export_table = state.export_table;
        self.quiesced_active_detail = state.active_detail;
        self.device_state = DeviceState::Inactive;
        Ok(vec![state.control_q, state.cursor_q])
    }

    fn capture_device_state(&self) -> Result<Vec<u8>, VirtioStateError> {
        if let Some(ref detail) = self.quiesced_active_detail {
            return Err(VirtioStateError::Device(std::io::Error::other(format!(
                "virtio_gpu: cannot capture snapshot while GPU resources, contexts, or fences are active ({detail})"
            ))));
        }
        Ok(Vec::new())
    }

    fn validate_device_state(&self, state: &[u8]) -> Result<(), VirtioStateError> {
        if state.is_empty() {
            Ok(())
        } else {
            Err(VirtioStateError::Incompatible(
                "virtio_gpu expects empty device-specific state".into(),
            ))
        }
    }

    fn restore_device_state(&mut self, state: &[u8]) -> Result<(), VirtioStateError> {
        self.validate_device_state(state)?;
        self.quiesced_active_detail = None;
        Ok(())
    }

    fn shm_region(&self) -> Option<&VirtioShmRegion> {
        debug!("virtio_gpu: GET_shm_region");
        self.shm_region.as_ref()
    }
}

impl Drop for Gpu {
    fn drop(&mut self) {
        if let Some(handle) = self.worker_thread.take() {
            let _ = self.worker_stopfd.write(1);
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crossbeam_channel::unbounded;
    use krun_display::IntoDisplayBackend;
    use utils::eventfd::{EventFd, EFD_NONBLOCK};
    use vm_memory::{GuestAddress, GuestMemoryMmap};

    use super::*;
    use crate::legacy::DummyIrqChip;
    use crate::virtio::display::NoopDisplayBackend;
    use crate::virtio::{InterruptTransport, Queue};

    fn make_queues() -> Vec<DeviceQueue> {
        QUEUE_CONFIG
            .iter()
            .map(|cfg| DeviceQueue {
                queue: Queue::new(cfg.size),
                event: Arc::new(EventFd::new(EFD_NONBLOCK).unwrap()),
            })
            .collect()
    }

    static VIRGL_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn test_gpu_quiesce_capture_restore_and_reactivate() {
        let _guard = VIRGL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (tx, _rx) = unbounded();
        let config = GpuConfig {
            wayland_socket: None,
            inherit_host_display_env: false,
            allow_fallback: false,
        };
        // VIRGLRENDERER_NO_VIRGL (1 << 7) avoids initializing a host OpenGL context in headless tests.
        const VIRGLRENDERER_NO_VIRGL: u32 = 1 << 7;
        let virgl_flags = VIRGLRENDERER_NO_VIRGL;
        let mut gpu = Gpu::with_config(
            virgl_flags,
            config,
            Box::new([]),
            NoopDisplayBackend::into_display_backend(None),
            tx,
        )
        .unwrap();
        assert!(gpu.supports_quiesce());
        gpu.set_shm_region(VirtioShmRegion {
            host_addr: 0,
            guest_addr: 0x1_0000_0000,
            size: 0x1000_0000,
        });

        let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x10000)]).unwrap();
        let interrupt =
            InterruptTransport::new(DummyIrqChip::new().into(), "gpu-quiesce".into()).unwrap();

        gpu.activate(mem.clone(), interrupt.clone(), make_queues())
            .unwrap();
        assert!(gpu.is_activated());

        // Quiesce stops worker, tears down VirglRenderer, and returns both queues.
        let queues = gpu.quiesce().unwrap();
        assert_eq!(queues.len(), defs::NUM_QUEUES);
        assert!(!gpu.is_activated());

        let state = gpu.capture_device_state().unwrap();
        assert!(state.is_empty());
        assert!(gpu.validate_device_state(&[0x42]).is_err());
        gpu.restore_device_state(&state).unwrap();

        // Re-activating re-initializes VirglRenderer cleanly (verifying INIT_ONCE reset).
        gpu.activate(mem, interrupt, queues).unwrap();
        assert!(gpu.is_activated());
        let queues = gpu.quiesce().unwrap();
        assert_eq!(queues.len(), defs::NUM_QUEUES);
        assert!(!gpu.is_activated());
    }

    #[test]
    fn test_gpu_can_capture_state_rejects_active_gpu_without_deactivating() {
        let _guard = VIRGL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (tx, _rx) = unbounded();
        let config = GpuConfig {
            wayland_socket: None,
            inherit_host_display_env: false,
            allow_fallback: false,
        };
        const VIRGLRENDERER_NO_VIRGL: u32 = 1 << 7;
        let mut gpu = Gpu::with_config(
            VIRGLRENDERER_NO_VIRGL,
            config,
            Box::new([]),
            NoopDisplayBackend::into_display_backend(None),
            tx,
        )
        .unwrap();
        gpu.set_shm_region(VirtioShmRegion {
            host_addr: 0,
            guest_addr: 0x1_0000_0000,
            size: 0x1000_0000,
        });
        let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x10000)]).unwrap();
        let interrupt =
            InterruptTransport::new(DummyIrqChip::new().into(), "gpu-active-reject".into())
                .unwrap();

        gpu.activate(mem, interrupt, make_queues()).unwrap();
        assert!(gpu.can_capture_state().is_ok());

        // Simulate active GPU resources/contexts while the worker is running.
        // Without a live worker barrier ack, active_state catches it; with a live worker,
        // the barrier drains pending commands and checks authoritative worker state.
        gpu.worker_barrier_ack = None;
        gpu.active_state.store(true, Ordering::Release);
        let err = gpu
            .can_capture_state()
            .expect_err("active GPU must reject snapshot pre-check");
        assert!(err.to_string().contains("active"));
        // Pre-check must leave the live device activated and its worker undisturbed.
        assert!(gpu.is_activated());
        assert!(gpu.worker_thread.is_some());

        // Once GPU becomes idle again, pre-check and quiesce succeed.
        gpu.active_state.store(false, Ordering::Release);
        assert!(gpu.can_capture_state().is_ok());
        let queues = gpu.quiesce().unwrap();
        assert_eq!(queues.len(), defs::NUM_QUEUES);
    }
}
