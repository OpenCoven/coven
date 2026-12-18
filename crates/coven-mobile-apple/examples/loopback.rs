//! Disposable interop host. No broker, enrollment, network discovery or Chat operations.
//! The launcher gives both sides a private fixture and uses only localhost.
use anyhow::{ensure, Context, Result};
use coven_mobile_transport::{
    generate_noise_key, nonce,
    routing::{
        self,
        channel::{accept, HostAdmission},
        HostState, Transport,
    },
    Pairing, Records, MAX_RECORD_BYTES,
};
use p256::ecdsa::SigningKey;
use std::{
    env, fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    time::{Duration, Instant},
};
use uuid::Uuid;

struct Local(TcpStream);
impl Records for Local {
    fn send(&mut self, data: &[u8], deadline: Instant) -> Result<()> {
        self.0
            .set_write_timeout(Some(deadline.saturating_duration_since(Instant::now())))?;
        self.0
            .write_all(&u16::try_from(data.len())?.to_be_bytes())?;
        self.0.write_all(data)?;
        Ok(())
    }
    fn receive(&mut self, deadline: Instant) -> Result<Vec<u8>> {
        self.0
            .set_read_timeout(Some(deadline.saturating_duration_since(Instant::now())))?;
        let mut prefix = [0; 2];
        self.0.read_exact(&mut prefix)?;
        let n = u16::from_be_bytes(prefix) as usize;
        ensure!((1..=MAX_RECORD_BYTES).contains(&n), "record length");
        let mut record = vec![0; n];
        self.0.read_exact(&mut record)?;
        Ok(record)
    }
    fn receive_idle(&mut self) -> Result<Vec<u8>> {
        anyhow::bail!("idle")
    }
}

fn main() -> Result<()> {
    let path = std::path::PathBuf::from(env::args_os().nth(1).context("fixture destination")?);
    // Independent, ephemeral signing keys. Only the test device key goes to Swift.
    let host = SigningKey::from_slice(&nonce()?)?;
    let device = SigningKey::from_slice(&nonce()?)?;
    let (private, noise_key) = generate_noise_key()?;
    let pairing = Pairing {
        device_id: Uuid::from_u128(1),
        grant_id: Uuid::from_u128(2),
        revocation_epoch: 0,
        device_key: *device.verifying_key(),
        host_key: *host.verifying_key(),
        noise_key,
    };
    let seed = nonce()?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let info = serde_json::json!({
        "port":listener.local_addr()?.port(),
        "host":pairing.host_key.to_sec1_point(false).as_bytes(),
        "device":device.to_bytes().as_slice(),
        "noise":noise_key,
        "binding":pairing.sign_noise_binding(&host)?,
        "seed":seed,
    });
    let tmp = path.with_extension("partial");
    fs::write(&tmp, serde_json::to_vec(&info)?)?;
    fs::rename(tmp, path)?;
    let mut floors = [0u64; 2];
    let mut pending = None;
    for case in [
        "wrong-pin",
        "wrong-device",
        "wrong-grant",
        "stale",
        "revoked",
        "malformed",
        "persist",
        "cancel",
        "direct",
        "lost",
        "relay",
        "bad-reply",
    ]
    .into_iter()
    .chain(std::iter::repeat_n("reconnect", 40))
    {
        let (socket, _) = listener.accept()?;
        socket.set_nodelay(true)?;
        if case == "malformed" {
            let mut wire = Local(socket);
            let deadline = Instant::now() + Duration::from_secs(5);
            wire.receive(deadline)?;
            wire.send(b"bad", deadline)?;
            continue;
        }
        if case == "cancel" {
            let mut wire = Local(socket);
            wire.receive(Instant::now() + Duration::from_secs(5))?;
            ensure!(
                wire.receive(Instant::now() + Duration::from_secs(5))
                    .is_err(),
                "expected cancellation"
            );
            continue;
        }
        let relay = case == "relay";
        let transport = if relay {
            Transport::Relay
        } else {
            Transport::Direct
        };
        let floor = &mut floors[usize::from(relay)];
        let state = HostState {
            generation: 1,
            floor: *floor,
        };
        let (context, _) = routing::derive(&seed, transport, 1, *floor)?;
        let result = accept(
            Local(socket),
            HostAdmission {
                pairing: &pairing,
                private: &private,
                host: &host,
                context: &context,
                direct: !relay,
                proof: state.proof(*floor)?,
            },
            |_, _| {
                ensure!(case != "revoked", "revoked");
                Ok(())
            },
            |proof, _| Ok(proof),
            |verified| {
                *floor = state.consume(verified.route())?.floor;
                Ok(())
            },
        );
        if matches!(
            case,
            "wrong-pin" | "wrong-device" | "wrong-grant" | "stale" | "revoked" | "persist"
        ) {
            ensure!(
                result.is_err() && *floor == 0,
                "unexpected admission: {case}"
            );
            continue;
        }
        let mut live = result.context(case)?;
        let deadline = Instant::now() + Duration::from_secs(10);
        let request = live.receive_message(81920, deadline)?;
        ensure!(request.len() == 70000, "expected multi-record operation");
        if case == "bad-reply" {
            live.send(b"bad", deadline)?;
            continue;
        }
        if case == "lost" {
            pending = Some(request);
            continue;
        }
        if case == "relay" {
            ensure!(
                pending.take().as_deref() == Some(&*request),
                "operation changed"
            );
        }
        live.send_message(&request, 81920, deadline)?;
    }
    ensure!(floors == [43, 1], "unexpected counter progression");
    println!("Rust host verified direct and relay profiles, immutable retry and reconnect");
    Ok(())
}
