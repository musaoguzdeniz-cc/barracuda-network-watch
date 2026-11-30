use crate::monitor::{Key, Process, Traffic, process_info};
use std::collections::HashMap;
use std::mem::size_of;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::ptr::null;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows_sys::Win32::Foundation::GetLastError;
use windows_sys::Win32::System::Diagnostics::Etw::*;
use windows_sys::core::GUID;

const UDP_PROVIDER: GUID = GUID::from_u128(0xbf3a50c5_a9c9_4988_a005_2df0b7c80f80);
const MAX_FLOWS: usize = 4096;
const TTL: Duration = Duration::from_secs(15 * 60);

pub struct Flow {
    pub key: Key,
    pub process: Process,
    pub bytes: Traffic<u64>,
    pub last_seen: Instant,
}

#[derive(Default)]
struct TraceData {
    flows: HashMap<Key, Flow>,
    limited: bool,
}

#[repr(C)]
struct Properties {
    value: EVENT_TRACE_PROPERTIES,
    name: [u16; 128],
}

impl Properties {
    fn new() -> Self {
        let mut value = EVENT_TRACE_PROPERTIES::default();
        value.Wnode.BufferSize = size_of::<Self>() as u32;
        value.Wnode.Flags = WNODE_FLAG_TRACED_GUID;
        value.Wnode.ClientContext = 1;
        value.LoggerNameOffset = size_of::<EVENT_TRACE_PROPERTIES>() as u32;
        value.LogFileMode = EVENT_TRACE_REAL_TIME_MODE | EVENT_TRACE_SYSTEM_LOGGER_MODE;
        value.EnableFlags = EVENT_TRACE_FLAG_NETWORK_TCPIP;
        value.FlushTimer = 1;
        Self {
            value,
            name: [0; 128],
        }
    }
}

pub struct Capture {
    session: CONTROLTRACE_HANDLE,
    shared: Arc<Shared>,
    outcome: mpsc::Receiver<u32>,
    pub status: Option<u32>,
}

#[derive(Default)]
struct Shared {
    trace: Mutex<TraceData>,
    lost: AtomicU32,
}

impl Capture {
    pub fn start() -> Result<Self, u32> {
        let epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let name: Vec<_> = format!("BarracudaNetworkWatch-{}-{epoch}", std::process::id())
            .encode_utf16()
            .chain([0])
            .collect();
        let mut session = CONTROLTRACE_HANDLE { Value: 0 };
        let status =
            unsafe { StartTraceW(&mut session, name.as_ptr(), &mut Properties::new().value) };
        if status != 0 {
            return Err(status);
        }
        let shared = Arc::new(Shared::default());
        let worker = Arc::clone(&shared);
        let (tx, outcome) = mpsc::sync_channel(1);
        let (ready, opened) = mpsc::sync_channel(1);
        let spawned = thread::Builder::new()
            .name("udp-etw".into())
            .spawn(move || {
                let mut name = name;
                let mut log = EVENT_TRACE_LOGFILEW {
                    LoggerName: name.as_mut_ptr(),
                    Context: Arc::as_ptr(&worker).cast_mut().cast(),
                    ..EVENT_TRACE_LOGFILEW::default()
                };
                log.Anonymous1.ProcessTraceMode =
                    PROCESS_TRACE_MODE_EVENT_RECORD | PROCESS_TRACE_MODE_REAL_TIME;
                log.Anonymous2.EventRecordCallback = Some(record);
                log.BufferCallback = Some(buffer);
                let consumer = unsafe { OpenTraceW(&mut log) };
                if consumer.Value == u64::MAX {
                    let _ = ready.send(Err(unsafe { GetLastError() }));
                    return;
                }
                let _ = ready.send(Ok(()));
                let status = unsafe { ProcessTrace(&consumer, 1, null(), null()) };
                unsafe { CloseTrace(consumer) };
                let _ = tx.send(status);
            });
        let ready = if spawned.is_ok() {
            opened.recv().unwrap_or(Err(31))
        } else {
            Err(8)
        };
        let capture = Self {
            session,
            shared,
            outcome,
            status: None,
        };
        ready.map(|()| capture)
    }

    pub fn refresh(&mut self) {
        if let Ok(status) = self.outcome.try_recv() {
            self.status = Some(status);
        }
    }

    pub fn flows(&self, show: impl FnOnce(&[&Flow], bool, u32)) {
        if let Ok(mut data) = self.shared.trace.lock() {
            let now = Instant::now();
            data.flows
                .retain(|_, flow| now.duration_since(flow.last_seen) <= TTL);
            let mut rows: Vec<_> = data.flows.values().collect();
            rows.sort_unstable_by(|a, b| b.last_seen.cmp(&a.last_seen));
            // Copy the small display records before yielding the capture lock to the ETW worker.
            let rows: Vec<_> = rows
                .into_iter()
                .map(|row| Flow {
                    key: row.key,
                    process: Process {
                        name: row.process.name.clone(),
                        image: None,
                    },
                    bytes: row.bytes,
                    last_seen: row.last_seen,
                })
                .collect();
            let limited = data.limited;
            drop(data);
            let refs: Vec<_> = rows.iter().collect();
            show(&refs, limited, self.shared.lost.load(Ordering::Relaxed));
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        unsafe {
            ControlTraceW(
                self.session,
                null(),
                &mut Properties::new().value,
                EVENT_TRACE_CONTROL_STOP,
            )
        };
    }
}

fn decode(opcode: u8, version: u8, bytes: &[u8]) -> Option<(Key, bool, u64)> {
    let (address_len, incoming) = match (opcode, version) {
        (10 | 11, 1..) => (4, opcode == 11),
        (26 | 27, 2..) => (16, opcode == 27),
        _ => return None,
    };
    let bytes = bytes.get(..12 + address_len * 2)?;
    let pid = u32::from_le_bytes(bytes[..4].try_into().ok()?);
    let size = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
    let ip = |start| {
        let addr = &bytes[start..start + address_len];
        if address_len == 4 {
            IpAddr::V4(Ipv4Addr::from(<[u8; 4]>::try_from(addr).unwrap()))
        } else {
            IpAddr::V6(Ipv6Addr::from(<[u8; 16]>::try_from(addr).unwrap()))
        }
    };
    let ports = 8 + address_len * 2;
    let port = |start| u16::from_be_bytes([bytes[start], bytes[start + 1]]);
    let dest = SocketAddr::new(ip(8), port(ports));
    let source = SocketAddr::new(ip(8 + address_len), port(ports + 2));
    let (local, remote) = if incoming {
        (dest, source)
    } else {
        (source, dest)
    };
    Some((Key { pid, local, remote }, incoming, u64::from(size)))
}

unsafe extern "system" fn record(record: *mut EVENT_RECORD) {
    // ETW supplies valid record, payload and callback context pointers for the callback duration.
    let record = unsafe { &*record };
    let provider = record.EventHeader.ProviderId;
    if provider.data1 != UDP_PROVIDER.data1
        || provider.data2 != UDP_PROVIDER.data2
        || provider.data3 != UDP_PROVIDER.data3
        || provider.data4 != UDP_PROVIDER.data4
        || record.UserData.is_null()
        || record.UserContext.is_null()
    {
        return;
    }
    let bytes = unsafe {
        std::slice::from_raw_parts(
            record.UserData.cast::<u8>(),
            usize::from(record.UserDataLength),
        )
    };
    let descriptor = record.EventHeader.EventDescriptor;
    let Some((key, incoming, size)) = decode(descriptor.Opcode, descriptor.Version, bytes) else {
        return;
    };
    let shared = unsafe { &*record.UserContext.cast::<Shared>() };
    let Ok(mut data) = shared.trace.lock() else {
        return;
    };
    let now = Instant::now();
    if data.flows.len() >= MAX_FLOWS && !data.flows.contains_key(&key) {
        data.flows
            .retain(|_, flow| now.duration_since(flow.last_seen) <= TTL);
        if data.flows.len() >= MAX_FLOWS {
            data.limited = true;
            return;
        }
    }
    let flow = data.flows.entry(key).or_insert_with(|| Flow {
        key,
        process: process_info(key.pid),
        bytes: Traffic::default(),
        last_seen: now,
    });
    let total = if incoming {
        &mut flow.bytes.down
    } else {
        &mut flow.bytes.up
    };
    *total = total.saturating_add(size);
    flow.last_seen = now;
}

unsafe extern "system" fn buffer(log: *mut EVENT_TRACE_LOGFILEW) -> u32 {
    let log = unsafe { &*log };
    let shared = unsafe { &*log.Context.cast::<Shared>() };
    shared.lost.store(log.EventsLost, Ordering::Relaxed);
    1
}

#[cfg(test)]
mod tests {
    use super::decode;

    #[test]
    fn udp_records_decode_addresses_ports_and_direction() {
        let v4 = [
            42, 0, 0, 0, 64, 0, 0, 0, 8, 8, 8, 8, 192, 0, 2, 1, 0, 53, 0xc0, 0x01,
        ];
        let (sent, incoming, size) = decode(10, 2, &v4).unwrap();
        assert!(!incoming);
        assert_eq!(size, 64);
        assert_eq!(sent.local.to_string(), "192.0.2.1:49153");
        assert_eq!(sent.remote.to_string(), "8.8.8.8:53");
        let (received, incoming, _) = decode(11, 2, &v4).unwrap();
        assert!(incoming);
        assert_eq!(received.local, sent.remote);
        assert_eq!(received.remote, sent.local);
        assert!(decode(26, 2, &v4).is_none());
        let mut v6 = [0; 44];
        v6[23] = 1;
        v6[39] = 2;
        v6[41] = 53;
        v6[42..].copy_from_slice(&443u16.to_be_bytes());
        let (sent, _, _) = decode(26, 2, &v6).unwrap();
        assert_eq!(sent.local.to_string(), "[::2]:443");
        assert_eq!(sent.remote.to_string(), "[::1]:53");
    }
}
