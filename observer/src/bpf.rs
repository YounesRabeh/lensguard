#[cfg(not(feature = "ring-buffer"))]
use aya::maps::AsyncPerfEventArray;
use aya::maps::{Array, HashMap, MapData};
use aya::programs::TracePoint;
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
    active: HashMap<MapData, [u32; 2], [u8; 40]>,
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

const PROGRAM: &[u8] = include_bytes_aligned!(concat!(env!("OUT_DIR"), "/v4l2.bpf.o"));

pub fn attach(sender: &mpsc::Sender<KernelEvent>) -> Result<AttachedBpf, BpfError> {
    // Aya otherwise permits loading without relocations when BTF is missing.
    let btf = Btf::from_sys_fs().map_err(|error| BpfError::KernelBtf(error.to_string()))?;
    let mut ebpf = EbpfLoader::new().btf(Some(&btf)).load(PROGRAM)?;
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
    for (name, category, tracepoint) in [
        ("exit_ioctl", "syscalls", "sys_exit_ioctl"),
        ("exit_close", "syscalls", "sys_exit_close"),
        ("enter_close", "syscalls", "sys_enter_close"),
        ("enter_ioctl", "syscalls", "sys_enter_ioctl"),
    ] {
        attach_tracepoint(&mut attached.ebpf, name, category, tracepoint)?;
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
        let key = [
            event.thread_group_id,
            u32::from_ne_bytes(event.file_descriptor.to_ne_bytes()),
        ];
        match self.active.get(&key, 0) {
            Ok(payload) => parse_kernel_event(&payload)
                .map(Some)
                .ok_or(BpfError::TrackingFailed),
            Err(aya::maps::MapError::KeyNotFound) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    pub fn discard(&mut self, event: KernelEvent) {
        let key = [
            event.thread_group_id,
            u32::from_ne_bytes(event.file_descriptor.to_ne_bytes()),
        ];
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

fn parse_kernel_event(payload: &[u8]) -> Option<KernelEvent> {
    if payload.len() < 40 {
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
    Some(KernelEvent {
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
        let mut unknown = [0_u8; 40];
        unknown[28..32].copy_from_slice(&99_u32.to_ne_bytes());
        assert!(parse_kernel_event(&unknown).is_none());
    }

    #[test]
    fn parses_metadata_without_payload_data() {
        let mut raw = [0_u8; 40];
        raw[0..8].copy_from_slice(&42_u64.to_ne_bytes());
        raw[8..16].copy_from_slice(&((7_u64 << 32) | 9).to_ne_bytes());
        raw[16..24].copy_from_slice(&1000_u64.to_ne_bytes());
        raw[24..28].copy_from_slice(&3_i32.to_ne_bytes());
        raw[28..32].copy_from_slice(&1_u32.to_ne_bytes());
        let event = parse_kernel_event(&raw).unwrap();
        assert_eq!(event.thread_group_id, 7);
        assert_eq!(event.process_id, 9);
        assert_eq!(event.operation, KernelOperation::StreamStarted);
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
        let original = Object::parse(PROGRAM).unwrap();
        let mut relocated = Object::parse(PROGRAM).unwrap();
        relocated.relocate_btf(&target).unwrap();
        for (name, count) in [
            ("enter_ioctl", 2),
            ("exit_ioctl", 1),
            ("enter_close", 1),
            ("exit_close", 1),
        ] {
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
