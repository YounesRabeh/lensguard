#[cfg(not(feature = "ring-buffer"))]
use aya::maps::AsyncPerfEventArray;
use aya::maps::{Array, HashMap, MapData};
use aya::programs::{KProbe, TracePoint};
#[cfg(not(feature = "ring-buffer"))]
use aya::util::online_cpus;
use aya::{Btf, Ebpf, EbpfLoader, include_bytes_aligned};
#[cfg(not(feature = "ring-buffer"))]
use bytes::BytesMut;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use thiserror::Error;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

#[derive(Clone, Copy, Debug)]
pub struct KernelEvent {
    pub timestamp_ns: u64,
    pub process_id: u32,
    pub thread_group_id: u32,
    pub user_id: u32,
    pub file_descriptor: i32,
    pub operation: KernelOperation,
    pub result: i64,
    pub session_id: u64,
    pub leader_start_ns: u64,
    pub device: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KernelOperation {
    StreamStarted,
    StreamStopped,
    DeviceClosed,
}

#[derive(Debug, Error)]
pub enum BpfError {
    #[error("kernel BTF required for CO-RE at /sys/kernel/btf/vmlinux: {0}")]
    KernelBtf(String),
    #[error("process exit monitoring failed: {0}")]
    Process(#[from] std::io::Error),
    #[error("kernel tracking map or event reader failed")]
    TrackingFailed,
    #[error("failed to load eBPF object: {0}")]
    Load(#[from] aya::EbpfError),
    #[error("eBPF program or map '{0}' is missing")]
    Missing(&'static str),
    #[error("failed to load or attach eBPF program: {0}")]
    Program(#[from] aya::programs::ProgramError),
    #[error("failed to open eBPF event map: {0}")]
    Map(#[from] aya::maps::MapError),
    #[cfg(not(feature = "ring-buffer"))]
    #[error("failed to open eBPF perf buffer: {0}")]
    Perf(#[from] aya::maps::perf::PerfBufferError),
    #[error("failed to initialize event reader: {0}")]
    Cpu(std::io::Error),
}

pub struct AttachedBpf {
    ebpf: Ebpf,
    active: HashMap<MapData, [u32; 2], [u8; 64]>,
    losses: Array<MapData, u64>,
    last_loss: u64,
    lost: Arc<AtomicBool>,
    readers: Vec<JoinHandle<()>>,
}

impl Drop for AttachedBpf {
    fn drop(&mut self) {
        for reader in &self.readers {
            reader.abort();
        }
    }
}

const PROGRAM: &[u8] = include_bytes_aligned!(concat!(env!("OUT_DIR"), "/syscall.bpf.o"));
const TARGETED: &[u8] = include_bytes_aligned!(concat!(env!("OUT_DIR"), "/v4l2.bpf.o"));

pub fn attach(targeted: bool) -> Result<(AttachedBpf, mpsc::Receiver<KernelEvent>), BpfError> {
    let (sender, receiver) = mpsc::channel(1024);
    let mut attached = load(&sender, targeted)?;
    if targeted {
        for (name, symbols) in [
            ("released", &["v4l2_release"][..]),
            ("started", &["v4l_streamon"]),
            ("stopped", &["v4l_streamoff"]),
            ("queue_enter", &["v4l_streamoff", "v4l_streamon"]),
        ] {
            let program: &mut KProbe = attached
                .ebpf
                .program_mut(name)
                .ok_or(BpfError::Missing(name))?
                .try_into()?;
            program.load()?;
            for symbol in symbols {
                program.attach(*symbol, 0)?;
            }
        }
    } else {
        for name in ["exit_ioctl", "exit_close", "enter_close", "enter_ioctl"] {
            attach_tracepoint(&mut attached.ebpf, name, "syscalls", &format!("sys_{name}"))?;
        }
    }
    Ok((attached, receiver))
}

fn load(sender: &mpsc::Sender<KernelEvent>, targeted: bool) -> Result<AttachedBpf, BpfError> {
    // Aya otherwise permits loading without relocations when BTF is missing.
    let btf = Btf::from_sys_fs().map_err(|error| BpfError::KernelBtf(error.to_string()))?;
    let mut ebpf =
        EbpfLoader::new()
            .btf(Some(&btf))
            .load(if targeted { TARGETED } else { PROGRAM })?;
    let active = HashMap::try_from(
        ebpf.take_map("ACTIVE_CAPTURE")
            .ok_or(BpfError::Missing("ACTIVE_CAPTURE"))?,
    )?;
    let losses = Array::try_from(ebpf.take_map("LOSSES").ok_or(BpfError::Missing("LOSSES"))?)?;
    let lost = Arc::new(AtomicBool::new(false));
    let map = ebpf.take_map("EVENTS").ok_or(BpfError::Missing("EVENTS"))?;
    let mut attached = AttachedBpf {
        ebpf,
        active,
        losses,
        lost: lost.clone(),
        last_loss: 0,
        readers: Vec::new(),
    };
    #[cfg(not(feature = "ring-buffer"))]
    {
        let mut events = AsyncPerfEventArray::try_from(map)?;
        let cpus = online_cpus().map_err(|(_, error)| BpfError::Cpu(error))?;

        for cpu in cpus {
            let mut buffer = events.open(cpu, None)?;
            let sender = sender.clone();
            let lost = lost.clone();
            attached.readers.push(tokio::spawn(async move {
                let mut buffers = (0..16)
                    .map(|_| BytesMut::with_capacity(64))
                    .collect::<Vec<_>>();
                loop {
                    match buffer.read_events(&mut buffers).await {
                        Ok(read) => {
                            if read.lost > 0 {
                                lost.store(true, Ordering::Release);
                            }
                            for payload in buffers.iter().take(read.read) {
                                if let Some(event) = parse_kernel_event(payload) {
                                    if sender.send(event).await.is_err() {
                                        return;
                                    }
                                } else {
                                    lost.store(true, Ordering::Release);
                                }
                            }
                        }
                        Err(error) => {
                            tracing::error!(%error, cpu, "eBPF event reader stopped");
                            return;
                        }
                    }
                }
            }));
        }
    }
    #[cfg(feature = "ring-buffer")]
    {
        let ring = aya::maps::RingBuf::try_from(map)?;
        let mut fd = tokio::io::unix::AsyncFd::new(ring).map_err(BpfError::Cpu)?;
        let sender = sender.clone();
        attached.readers.push(tokio::spawn(async move {
            while let Ok(mut ready) = fd.readable_mut().await {
                ready.clear_ready();
                while let Some(payload) = ready.get_inner_mut().next() {
                    let event = parse_kernel_event(&payload);
                    drop(payload);
                    if let Some(event) = event {
                        if sender.send(event).await.is_err() {
                            return;
                        }
                    } else {
                        lost.store(true, Ordering::Release);
                    }
                }
            }
        }));
    }
    Ok(attached)
}

fn replay_required(previous: &mut u64, count: u64, reader_loss: &AtomicBool) -> bool {
    let changed = *previous != count;
    *previous = count;
    reader_loss.swap(false, Ordering::AcqRel) || changed
}

impl AttachedBpf {
    pub fn needs_replay(&mut self) -> Result<bool, BpfError> {
        if self.readers.iter().any(JoinHandle::is_finished) || self.losses.get(&1, 0)? != 0 {
            return Err(BpfError::TrackingFailed);
        }
        let count = self.losses.get(&0, 0)?;
        Ok(replay_required(&mut self.last_loss, count, &self.lost))
    }

    pub fn snapshot(&self) -> Result<Vec<KernelEvent>, BpfError> {
        let mut events = Vec::new();
        for entry in self.active.iter() {
            let (_, payload) = entry?;
            events.push(parse_kernel_event(&payload).ok_or(BpfError::TrackingFailed)?);
        }
        events.sort_by_key(|event| event.timestamp_ns);
        Ok(events)
    }

    pub fn current_start(&self, event: KernelEvent) -> Result<Option<KernelEvent>, BpfError> {
        let key = event.map_key();
        match self.active.get(&key, 0) {
            Ok(payload) => parse_kernel_event(&payload)
                .map(Some)
                .ok_or(BpfError::TrackingFailed),
            Err(aya::maps::MapError::KeyNotFound) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    pub fn discard(&mut self, event: KernelEvent) {
        let key = event.map_key();
        if let Ok(payload) = self.active.get(&key, 0) {
            if parse_kernel_event(&payload)
                .is_some_and(|start| start.timestamp_ns <= event.timestamp_ns)
            {
                let _ = self.active.remove(&key);
            }
        }
    }
}

fn attach_tracepoint(
    ebpf: &mut Ebpf,
    program_name: &'static str,
    category: &str,
    tracepoint: &str,
) -> Result<(), BpfError> {
    let program: &mut TracePoint = ebpf
        .program_mut(program_name)
        .ok_or(BpfError::Missing(program_name))?
        .try_into()
        .map_err(BpfError::Program)?;
    program.load()?;
    program.attach(category, tracepoint)?;
    Ok(())
}

impl KernelEvent {
    fn map_key(self) -> [u32; 2] {
        if self.session_id == 0 {
            [
                self.thread_group_id,
                u32::from_ne_bytes(self.file_descriptor.to_ne_bytes()),
            ]
        } else {
            let bytes = self.session_id.to_ne_bytes();
            [
                u32::from_ne_bytes(bytes[..4].try_into().unwrap()),
                u32::from_ne_bytes(bytes[4..].try_into().unwrap()),
            ]
        }
    }
}

fn parse_kernel_event(payload: &[u8]) -> Option<KernelEvent> {
    if payload.len() != 64 {
        return None;
    }
    let timestamp_ns = u64::from_ne_bytes(payload[0..8].try_into().ok()?);
    let pid_tgid = u64::from_ne_bytes(payload[8..16].try_into().ok()?);
    let uid_gid = u64::from_ne_bytes(payload[16..24].try_into().ok()?);
    let file_descriptor = i32::from_ne_bytes(payload[24..28].try_into().ok()?);
    let operation = match u32::from_ne_bytes(payload[28..32].try_into().ok()?) {
        1 => KernelOperation::StreamStarted,
        2 => KernelOperation::StreamStopped,
        3 => KernelOperation::DeviceClosed,
        _ => return None,
    };
    let session_id = u64::from_ne_bytes(payload[40..48].try_into().ok()?);
    let device = u32::from_ne_bytes(payload[48..52].try_into().ok()?);
    let queue = u32::from_ne_bytes(payload[52..56].try_into().ok()?);
    if !(matches!(queue, 1 | 9) || queue == 0 && operation == KernelOperation::DeviceClosed) {
        return None;
    }
    if (session_id == 0 && (file_descriptor < 0 || device != 0))
        || (session_id != 0 && (file_descriptor != -1 || device == 0))
    {
        return None;
    }
    Some(KernelEvent {
        session_id,
        device,
        leader_start_ns: u64::from_ne_bytes(payload[56..64].try_into().ok()?),
        timestamp_ns,
        process_id: u32::try_from(pid_tgid & u64::from(u32::MAX)).ok()?,
        thread_group_id: u32::try_from(pid_tgid >> 32).ok()?,
        user_id: u32::try_from(uid_gid & u64::from(u32::MAX)).ok()?,
        file_descriptor,
        operation,
        result: i64::from_ne_bytes(payload[32..40].try_into().ok()?),
    })
}

#[cfg(test)]
mod tests {
    use super::{KernelOperation, parse_kernel_event};

    #[test]
    fn loss_bursts_request_one_replay_until_another_loss() {
        let signal = super::AtomicBool::new(false);
        let mut previous = 0;
        assert!(!super::replay_required(&mut previous, 0, &signal));
        assert!(super::replay_required(&mut previous, 10_000, &signal));
        assert!(!super::replay_required(&mut previous, 10_000, &signal));
        signal.store(true, super::Ordering::Release);
        assert!(super::replay_required(&mut previous, 10_000, &signal));
        assert!(!super::replay_required(&mut previous, 10_000, &signal));
    }

    #[test]
    fn rejects_short_and_unknown_kernel_events() {
        assert!(parse_kernel_event(&[0; 39]).is_none());
        let mut unknown = [0_u8; 64];
        unknown[28..32].copy_from_slice(&99_u32.to_ne_bytes());
        assert!(parse_kernel_event(&unknown).is_none());
    }

    #[test]
    fn parses_metadata_without_payload_data() {
        let mut raw = [0_u8; 64];
        raw[0..8].copy_from_slice(&42_u64.to_ne_bytes());
        raw[8..16].copy_from_slice(&((7_u64 << 32) | 9).to_ne_bytes());
        raw[16..24].copy_from_slice(&1000_u64.to_ne_bytes());
        raw[24..28].copy_from_slice(&3_i32.to_ne_bytes());
        raw[28..32].copy_from_slice(&1_u32.to_ne_bytes());
        for queue in [0_u32, 2, 10, 13] {
            raw[52..56].copy_from_slice(&queue.to_ne_bytes());
            assert!(parse_kernel_event(&raw).is_none());
        }
        raw[52..56].copy_from_slice(&1_u32.to_ne_bytes());
        let event = parse_kernel_event(&raw).unwrap();
        assert_eq!(event.thread_group_id, 7);
        assert_eq!(event.process_id, 9);
        assert_eq!(event.operation, KernelOperation::StreamStarted);
        assert_eq!(event.map_key(), [7, 3]);
        raw[24..28].copy_from_slice(&(-1_i32).to_ne_bytes());
        raw[40..48].copy_from_slice(&123_u64.to_ne_bytes());
        raw[48..52].copy_from_slice(&(81_u32 << 20).to_ne_bytes());
        raw[52..56].copy_from_slice(&9_u32.to_ne_bytes());
        assert_eq!(parse_kernel_event(&raw).unwrap().session_id, 123);
    }
}

#[cfg(test)]
mod portability {
    use super::{Btf, PROGRAM};
    use aya_obj::Object;

    #[test]
    fn relocate_syscall_fields() {
        let path = std::env::var_os("LENSGUARD_TEST_BTF").map_or_else(
            || std::path::PathBuf::from("/sys/kernel/btf/vmlinux"),
            std::path::PathBuf::from,
        );
        if !path.exists() && std::env::var_os("LENSGUARD_TEST_BTF").is_none() {
            eprintln!("No host BTF. Set LENSGUARD_TEST_BTF to a raw kernel BTF file.");
            return;
        }
        let target = Btf::parse_file(path, aya::Endianness::default()).unwrap();
        check(
            &target,
            PROGRAM,
            [
                ("enter_ioctl", 2),
                ("exit_ioctl", 1),
                ("enter_close", 1),
                ("exit_close", 1),
            ],
        );
        #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
        {
            let register = usize::from(cfg!(target_arch = "x86_64"));
            check(
                &target,
                super::TARGETED,
                [
                    ("queue_enter", 2),
                    ("started", register),
                    ("stopped", register),
                    ("released", register),
                ],
            );
        }
    }

    fn check(target: &Btf, program: &[u8], functions: [(&str, usize); 4]) {
        let original = Object::parse(program).unwrap();
        let mut relocated = Object::parse(program).unwrap();
        relocated.relocate_btf(target).unwrap();
        for (name, count) in functions {
            let (key, function) = relocated
                .functions
                .iter()
                .find(|(_, f)| f.name == name)
                .unwrap();
            let changed = function
                .instructions
                .iter()
                .zip(&original.functions[key].instructions)
                .filter(|(new, old)| new.off != old.off || new.imm != old.imm)
                .count();
            assert!(
                changed >= count,
                "missing field relocation in {name}: {changed}"
            );
            // Unresolved fields can be replaced with a deliberately invalid helper call.
            assert!(
                function.instructions.iter().all(|i| i.imm != 0x0bad_2310),
                "unresolved field in {name}"
            );
        }
    }
}
