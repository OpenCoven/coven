//! Synchronous, single-flight device endpoint. Transport callbacks carry
//! records over an already selected connection. No application routes here.
#![deny(unsafe_op_in_unsafe_fn)]

use anyhow::{ensure, Result};
use coven_mobile_transport::{
    routing::{
        self,
        channel::{self, DeviceAdmission},
        DeviceState, Transport,
    },
    Channel, DeviceSigner, Pairing, Records, MAX_RECORD_BYTES,
};
use p256::ecdsa::VerifyingKey;
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, LazyLock, Mutex,
    },
    time::{Duration, Instant},
};
use uuid::Uuid;

pub const COVEN_OK: i32 = 0;
pub const COVEN_INVALID: i32 = 1;
pub const COVEN_BUSY: i32 = 2;
pub const COVEN_REFUSED: i32 = 3;
pub const COVEN_CANCELLED: i32 = 4;
pub const COVEN_UNCERTAIN: i32 = 5;
pub const COVEN_INTERNAL: i32 = 6;
pub const COVEN_READY: i32 = 7;
pub const COVEN_OFFLINE: i32 = 8;
pub const COVEN_REQUEST_LIMIT: usize = 80 * 1024;
pub const COVEN_RESPONSE_LIMIT: usize = 4112 * 1024;

/// Trusted provisioning snapshot. Never populate from discovery or a relay.
/// Keys use uncompressed SEC1. The binding is the host's raw P-256 signature.
#[repr(C)]
pub struct CovenPairing {
    pub device_id: [u8; 16],
    pub grant_id: [u8; 16],
    pub epoch: u64,
    pub host_key: [u8; 65],
    pub device_key: [u8; 65],
    pub noise_key: [u8; 32],
    pub binding: [u8; 64],
    pub seed: [u8; 32],
    pub generation: u64,
    pub next: u64,
    pub floor: u64,
    /// Zero for direct, one for relay.
    pub relay: u8,
}

/// Each synchronous callback receives the opaque handle. No pointers may be
/// retained. Send returns zero and receive returns the exact record length.
/// I/O must respect the remaining milliseconds and wake on cancellation.
/// Sign returns zero after writing 64 bytes. Commit returns zero only after
/// durable compare-and-swap of the pinned device, route and counter state.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct CovenCallbacks {
    pub send: Option<extern "C" fn(u64, *const u8, usize, u32) -> i32>,
    pub receive: Option<extern "C" fn(u64, *mut u8, usize, u32) -> i32>,
    pub sign: Option<extern "C" fn(u64, *const u8, usize, *mut u8) -> i32>,
    pub commit: Option<extern "C" fn(u64, u64, u64, u64, u64) -> i32>,
}

struct Wire {
    id: u64,
    callbacks: CovenCallbacks,
    cancelled: Arc<AtomicBool>,
}
impl Wire {
    fn remaining(&self, deadline: Instant) -> Result<u32> {
        ensure!(!self.cancelled.load(Ordering::Acquire), "cancelled");
        let ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis();
        ensure!(ms > 0, "deadline");
        Ok(ms.min(u32::MAX as u128) as u32)
    }
}
impl Records for Wire {
    fn send(&mut self, bytes: &[u8], deadline: Instant) -> Result<()> {
        ensure!(bytes.len() <= MAX_RECORD_BYTES, "record limit");
        let send = self
            .callbacks
            .send
            .ok_or_else(|| anyhow::anyhow!("missing sender"))?;
        ensure!(
            send(
                self.id,
                bytes.as_ptr(),
                bytes.len(),
                self.remaining(deadline)?
            ) == 0,
            "send failed"
        );
        self.remaining(deadline)?;
        Ok(())
    }
    fn receive(&mut self, deadline: Instant) -> Result<Vec<u8>> {
        let recv = self
            .callbacks
            .receive
            .ok_or_else(|| anyhow::anyhow!("missing receiver"))?;
        let mut bytes = vec![0; MAX_RECORD_BYTES];
        let n = usize::try_from(recv(
            self.id,
            bytes.as_mut_ptr(),
            bytes.len(),
            self.remaining(deadline)?,
        ))?;
        self.remaining(deadline)?;
        ensure!(n > 0 && n <= bytes.len(), "invalid record");
        bytes.truncate(n);
        Ok(bytes)
    }
    fn receive_idle(&mut self) -> Result<Vec<u8>> {
        anyhow::bail!("unsolicited records unsupported")
    }
}

struct Signer {
    cancelled: Arc<AtomicBool>,
    id: u64,
    key: VerifyingKey,
    callback: extern "C" fn(u64, *const u8, usize, *mut u8) -> i32,
}
impl DeviceSigner for Signer {
    fn public_key(&self) -> &VerifyingKey {
        &self.key
    }
    fn sign_bytes(&self, bytes: &[u8]) -> Result<[u8; 64]> {
        ensure!(!self.cancelled.load(Ordering::Acquire), "cancelled");
        let mut sig = [0; 64];
        ensure!(
            (self.callback)(self.id, bytes.as_ptr(), bytes.len(), sig.as_mut_ptr()) == 0,
            "signing failed"
        );
        Ok(sig)
    }
}

#[derive(Default)]
struct Session {
    cancelled: Arc<AtomicBool>,
    channel: Mutex<Option<Channel<Wire>>>,
}

static SESSIONS: LazyLock<Mutex<HashMap<u64, Arc<Session>>>> = LazyLock::new(Default::default);
static NEXT: AtomicU64 = AtomicU64::new(1);
const CAPACITY: usize = 32;

fn guarded(f: impl FnOnce() -> i32 + std::panic::UnwindSafe) -> i32 {
    std::panic::catch_unwind(f).unwrap_or(COVEN_INTERNAL)
}
fn session(id: u64) -> Option<Arc<Session>> {
    SESSIONS.lock().ok()?.get(&id).cloned()
}

/// Reserve one slot before opening, so another thread can cancel during open.
/// Zero means no capacity. One handle is for one connection attempt.
#[no_mangle]
pub extern "C" fn coven_mobile_new() -> u64 {
    std::panic::catch_unwind(|| {
        let mut all = SESSIONS.lock().ok()?;
        if all.len() >= CAPACITY {
            return None;
        }
        let id = NEXT
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |v| v.checked_add(1))
            .ok()?;
        all.insert(id, Arc::new(Session::default()));
        Some(id)
    })
    .ok()
    .flatten()
    .unwrap_or(0)
}

/// Reports link status only. A busy operation can still be cancelled.
#[no_mangle]
pub extern "C" fn coven_mobile_status(id: u64) -> i32 {
    guarded(|| {
        let Some(s) = session(id) else {
            return COVEN_INVALID;
        };
        if s.cancelled.load(Ordering::Acquire) {
            return COVEN_CANCELLED;
        }
        let Ok(slot) = s.channel.try_lock() else {
            return COVEN_BUSY;
        };
        if slot.as_ref().is_some_and(Channel::is_open) {
            COVEN_READY
        } else {
            COVEN_OFFLINE
        }
    })
}

#[no_mangle]
pub extern "C" fn coven_mobile_cancel(id: u64) -> i32 {
    guarded(|| {
        let Some(s) = session(id) else {
            return COVEN_INVALID;
        };
        s.cancelled.store(true, Ordering::Release);
        COVEN_OK
    })
}

/// Cancel first. If busy, retain callback state and call close again after
/// the active call returns. A successful close releases the handle.
#[no_mangle]
pub extern "C" fn coven_mobile_close(id: u64) -> i32 {
    guarded(|| {
        let Ok(mut all) = SESSIONS.lock() else {
            return COVEN_INTERNAL;
        };
        let Some(s) = all.get(&id).cloned() else {
            return COVEN_INVALID;
        };
        s.cancelled.store(true, Ordering::Release);
        match s.channel.try_lock() {
            Err(std::sync::TryLockError::WouldBlock) => return COVEN_BUSY,
            Ok(mut slot) => {
                slot.take();
            }
            Err(std::sync::TryLockError::Poisoned(e)) => {
                e.into_inner().take();
            }
        }
        all.remove(&id);
        COVEN_OK
    })
}

fn open(s: &Session, id: u64, p: &CovenPairing, cb: CovenCallbacks) -> Result<Channel<Wire>> {
    let transport = match p.relay {
        0 => Transport::Direct,
        1 => Transport::Relay,
        _ => anyhow::bail!("invalid route"),
    };
    let pairing = Pairing {
        device_id: Uuid::from_bytes(p.device_id),
        grant_id: Uuid::from_bytes(p.grant_id),
        revocation_epoch: p.epoch,
        host_key: VerifyingKey::from_sec1_bytes(&p.host_key)?,
        device_key: VerifyingKey::from_sec1_bytes(&p.device_key)?,
        noise_key: p.noise_key,
    };
    let state = DeviceState {
        generation: p.generation,
        next: p.next,
        floor: p.floor,
    };
    let (room, _) = routing::derive(&p.seed, transport, p.generation, state.room()?)?;
    let signer = Signer {
        cancelled: s.cancelled.clone(),
        id,
        key: pairing.device_key,
        callback: cb.sign.ok_or_else(|| anyhow::anyhow!("no signer"))?,
    };
    let commit = cb.commit.ok_or_else(|| anyhow::anyhow!("no persistence"))?;
    let wire = Wire {
        id,
        callbacks: cb,
        cancelled: s.cancelled.clone(),
    };
    channel::connect(
        wire,
        DeviceAdmission {
            pairing: &pairing,
            binding: &p.binding,
            device: &signer,
            context: &room,
            direct: p.relay == 0,
            state,
        },
        |next| {
            ensure!(!s.cancelled.load(Ordering::Acquire), "cancelled");
            ensure!(
                commit(id, next.generation, state.next, next.next, next.floor) == 0,
                "persistence failed"
            );
            Ok(())
        },
    )
}

/// Run on a worker with a pinned, locked device snapshot. Close after any failure.
/// # Safety
/// The pairing must be valid and immutable through return. Keep callback functions
/// and their associated state alive through successful close. Never unwind into Rust.
#[no_mangle]
pub unsafe extern "C" fn coven_mobile_open(
    id: u64,
    p: *const CovenPairing,
    cb: CovenCallbacks,
) -> i32 {
    guarded(|| {
        if p.is_null()
            || cb.send.is_none()
            || cb.receive.is_none()
            || cb.sign.is_none()
            || cb.commit.is_none()
        {
            return COVEN_INVALID;
        }
        let Some(s) = session(id) else {
            return COVEN_INVALID;
        };
        let Ok(mut slot) = s.channel.try_lock() else {
            return COVEN_BUSY;
        };
        if s.cancelled.load(Ordering::Acquire) {
            return COVEN_CANCELLED;
        }
        if slot.is_some() {
            return COVEN_BUSY;
        }
        // SAFETY: the caller lends a live, aligned pairing until return.
        let result = open(&s, id, unsafe { &*p }, cb);
        if s.cancelled.load(Ordering::Acquire) {
            return COVEN_CANCELLED;
        }
        match result {
            Ok(ch) => {
                *slot = Some(ch);
                COVEN_OK
            }
            Err(_) => {
                s.cancelled.store(true, Ordering::Release);
                COVEN_REFUSED
            }
        }
    })
}

/// Send exact application bytes once. On uncertain outcome retain the original
/// signed request and identity. No automatic retry. The response size is zero
/// on error. This call never authorizes the application operation.
/// # Safety
/// All buffers must be disjoint, valid for their stated lengths and lent through
/// return. The output length must be writable and aligned. Input is immutable.
#[no_mangle]
pub unsafe extern "C" fn coven_mobile_exchange(
    id: u64,
    input: *const u8,
    len: usize,
    out: *mut u8,
    capacity: usize,
    written: *mut usize,
) -> i32 {
    guarded(|| {
        if written.is_null() {
            return COVEN_INVALID;
        }
        // SAFETY: output length is writable by contract.
        unsafe { written.write(0) };
        if input.is_null()
            || len == 0
            || len > COVEN_REQUEST_LIMIT
            || out.is_null()
            || capacity == 0
            || capacity > COVEN_RESPONSE_LIMIT
        {
            return COVEN_INVALID;
        }
        let Some(s) = session(id) else {
            return COVEN_INVALID;
        };
        let Ok(mut slot) = s.channel.try_lock() else {
            return COVEN_BUSY;
        };
        if s.cancelled.load(Ordering::Acquire) {
            return COVEN_CANCELLED;
        }
        let Some(ch) = slot.as_mut() else {
            return COVEN_OFFLINE;
        };
        // SAFETY: input is borrowed and bounded by the request limit.
        let bytes = unsafe { std::slice::from_raw_parts(input, len) };
        let deadline = Instant::now() + Duration::from_secs(15);
        let result = ch
            .send_message(bytes, COVEN_REQUEST_LIMIT, deadline)
            .and_then(|()| ch.receive_message(capacity, deadline));
        match result {
            Ok(response) if !s.cancelled.load(Ordering::Acquire) => {
                // SAFETY: receive_message bounds the result by capacity.
                unsafe {
                    std::ptr::copy_nonoverlapping(response.as_ptr(), out, response.len());
                    written.write(response.len());
                }
                COVEN_OK
            }
            _ => {
                slot.take();
                s.cancelled.store(true, Ordering::Release);
                COVEN_UNCERTAIN
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ptr;

    #[test]
    fn bounded_handles_and_borrowed_buffers() {
        let ids: Vec<_> = (0..CAPACITY).map(|_| coven_mobile_new()).collect();
        assert!(ids.iter().all(|id| *id != 0));
        assert_eq!(coven_mobile_new(), 0);
        let id = ids[0];
        assert_eq!(coven_mobile_status(id), COVEN_OFFLINE);
        let input = [1u8];
        let mut output = [0xaa];
        let mut written = 42;
        // SAFETY: invalid pointers and lengths are rejected before buffer access.
        unsafe {
            assert_eq!(
                coven_mobile_open(
                    id,
                    ptr::null(),
                    CovenCallbacks {
                        sign: None,
                        commit: None,
                        send: None,
                        receive: None
                    }
                ),
                COVEN_INVALID
            );
            for (p, n, cap, expected) in [
                (ptr::null(), 1, 1, COVEN_INVALID),
                (input.as_ptr(), 0, 1, COVEN_INVALID),
                (input.as_ptr(), COVEN_REQUEST_LIMIT + 1, 1, COVEN_INVALID),
                (input.as_ptr(), 1, COVEN_RESPONSE_LIMIT + 1, COVEN_INVALID),
                (input.as_ptr(), 1, 1, COVEN_OFFLINE),
            ] {
                assert_eq!(
                    coven_mobile_exchange(id, p, n, output.as_mut_ptr(), cap, &mut written),
                    expected
                );
                assert_eq!(written, 0);
                assert_eq!(output, [0xaa]);
            }
        }
        let active = session(id).unwrap();
        let guard = active.channel.lock().unwrap();
        assert_eq!(coven_mobile_status(id), COVEN_BUSY);
        assert_eq!(
            std::thread::spawn(move || coven_mobile_close(id))
                .join()
                .unwrap(),
            COVEN_BUSY
        );
        assert_eq!(coven_mobile_status(id), COVEN_CANCELLED);
        drop(guard);
        for old in ids {
            assert_eq!(coven_mobile_close(old), COVEN_OK);
            assert_eq!(coven_mobile_status(old), COVEN_INVALID);
            assert_eq!(coven_mobile_close(old), COVEN_INVALID);
        }
        for _ in 0..1024 {
            let new = coven_mobile_new();
            assert!(new > id);
            assert_eq!(coven_mobile_cancel(id), COVEN_INVALID);
            assert_eq!(coven_mobile_cancel(new), COVEN_OK);
            assert_eq!(coven_mobile_close(new), COVEN_OK);
        }
        assert!(SESSIONS.lock().unwrap().is_empty());
    }

    #[test]
    fn reject_oversized_callback_record_and_expired_deadline() {
        extern "C" fn oversize(_: u64, _: *mut u8, size: usize, _: u32) -> i32 {
            size as i32 + 1
        }
        let mut wire = Wire {
            id: 0,
            callbacks: CovenCallbacks {
                sign: None,
                send: None,
                receive: Some(oversize),
                commit: None,
            },
            cancelled: Arc::default(),
        };
        assert!(wire
            .receive(Instant::now() + Duration::from_secs(1))
            .is_err());
        assert!(wire.remaining(Instant::now()).is_err());
        wire.cancelled.store(true, Ordering::Release);
        assert!(wire
            .remaining(Instant::now() + Duration::from_secs(1))
            .is_err());
    }
}
