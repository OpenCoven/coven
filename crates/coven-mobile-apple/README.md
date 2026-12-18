---
source_adjacent_reason: "Defines the mobile ABI, callback lifetimes, compatibility fixtures and Apple build contract beside the implementation."
---

# Connect a Swift device to a Rust host

Use this package to exchange bounded messages between an enrolled device and a running host. Start with the local example. It generates a disposable identity and needs no account, running daemon, phone or relay service.

## Where the channel fits

```mermaid
flowchart TB
    App[Swift companion] --> API[MobileChannel]
    API --> Device[Rust device]
    Device --> Direct[Direct link]
    Device --> Relay[Opaque relay]
    Direct --> Host[Rust host endpoint]
    Relay --> Host
    Host --> Memory[Memory gateway]
    Host -.-> Chat[Chat proposal]
    Chat -.-> Sessions[Coven sessions]
```

Both endpoints use [the same Rust implementation](../coven-mobile-transport/src/lib.rs). The device supplies a connected record stream. The existing gateway serves memory operations. The dotted path needs a separate Chat enrollment and an awake Mac running the Chat host. This package adds no application operations, shell access, relay deployment or push service.

### Decision for [#1744](https://github.com/OpenCoven/coven/issues/1744)

Move the channel, message framing, V2 routing, connection state, cancellation and WebSocket adapters together. Keep the blanket boxed stream implementation beside the trait. This preserves the [CLI module path](../coven-cli/src/mobile_memory/transport/mod.rs) and lets the Apple package use the same possession protocol with a platform signer. Rust hosts can depend on `coven-mobile-transport` alone. The separate static library owns the C ABI.

The core uses the existing locked dependencies. Snow and ring supply Noise, randomness and derivation. P-256 and Ciborium implement signatures over the existing encoded fields. Serde, UUID, base64 and zeroize support identifiers and state. The network adapter uses mio, Unix libc, URL, rustls, Tungstenite and log. Its process-wide log filter refuses startup if a different logger already owns the facade. A custom `Records` implementation must keep dependency tracing and payloads private. The Apple adapter adds no runtime or key store.

The [CLI](../coven-cli/src/mobile_memory/transport/README.md) keeps its current registry, policy clock, storage locks, handover, restore and signed memory request migration. CLI tests enable the core's `test-fixtures` feature for local relay helpers and wire data. The standalone tests use rcgen and serde_json. Run CLI gateway tests for the production relay router and durable registry behavior.

## Build and run the example

On an Apple Silicon Mac, select Xcode with both iOS SDKs installed. Use the [pinned Rust toolchain](../../rust-toolchain.toml), Swift 6, Python 3 and a recent Node.js for the independent vector checks. Install missing targets into your build toolchain. The following commands run from a clean repository root and keep products outside the checkout.

```sh
work=$(mktemp -d)
rustup target add aarch64-apple-darwin aarch64-apple-ios aarch64-apple-ios-sim x86_64-apple-ios
CARGO_TARGET_DIR="$work/tools-target" cargo install --locked --root "$work/tools" cbindgen --version 0.29.4
export PATH="$work/tools/bin:$PATH"
apple=crates/coven-mobile-apple
bash "$apple/build.sh" "$work/product"
(cd "$work/product" && shasum -a 256 -c SHA256SUMS)
python3 "$apple/verify.py" "$work/product"
```

```mermaid
flowchart TB
    Source[Rust workspace] --> ABI[Apple crate]
    ABI --> Header[Header + module map]
    ABI --> Libraries[Static libraries]
    Libraries --> Slices[Platform slices]
    Slices --> Package[XCFramework]
    Header --> Package
    Package --> Client[Swift consumer]
```

[The build](build.sh) generates the C header, copies the module map and combines only the simulator architectures. It links the Swift example against each packaged slice. The deployment targets are macOS 13 on ARM64 and iOS 16 on ARM64 with ARM64 and Intel simulator builds. Check `source.txt` for the commit, tree, SDKs, targets and compiler versions. `SHA256SUMS` identifies this build. Signing, distribution and identical bytes across build paths are separate concerns.

Use a disposable booted ARM64 simulator for a second execution. Substitute its UDID for `$udid`. The launcher runs a simulator process using `simctl spawn`. This checks simulator execution and linking. App sandbox behavior, background execution, device key storage and physical network acceptance require separate tests.

```sh
python3 "$apple/verify.py" "$work/product" --simulator "$udid"
```

## Open a connection

Link `CovenMobile.xcframework` and add [MobileChannel.swift](swift/MobileChannel.swift) to your target. Implement `RecordStream` for one connected stream and `DeviceLease` for one locked device and route. Populate `CovenPairing` from trusted enrollment and current durable state. Call this synchronous code on a worker.

```swift
import CovenMobile
import Foundation

func perform(_ signedRequest: Data, pairing: inout CovenPairing,
             stream: any RecordStream, lease: any DeviceLease) throws -> Data {
    let channel = try MobileChannel(stream: stream, lease: lease)
    defer { channel.close() }
    try channel.open(&pairing)
    return try channel.exchange(signedRequest)
}
```

```mermaid
flowchart TB
    New[Reserve handle] --> Open[Open and verify]
    Open -->|Cancel| Close[Close and release]
    Open --> Ready[Ready]
    Ready --> Send[Exchange]
    Send -->|Reply| Ready
    Send -->|Loss or cancel| Unknown[Outcome uncertain]
    Unknown --> Close
    Ready -->|Shutdown| Close
    Close -->|Reconnect| Reload[Reload durable state]
    Reload --> New
```

Keep the handle available to a cancellation task. Cancel wakes the stream and stops further work. Wait for the worker to return before releasing callbacks. Reconnect with a new handle and freshly loaded state. After an interrupted exchange, preserve the original signed bytes and operation identity. Reconcile the result with the application before retrying across routes. Cancellation cannot undo a remote effect.

### Callback contract

- Hold exclusive access through admission. Pin the device and grant UUIDs in network byte order, epoch, uncompressed SEC1 public keys, host Noise key and its signed binding. Select direct (0) or relay (1) and its own seed, generation, next counter and known host floor. Use only V2 state for this interface.
- Return the raw 64-byte P-256 signature over the supplied preimage using SHA-256. Persist the authenticated next counter and floor under the same lease before the device proof leaves. Compare the prior counter, generation and pinned enrollment under lock. On uncertain persistence fail the call and reload. Never roll back a consumed counter.
- Transfer one complete record per callback, up to 65,535 bytes. Bound I/O by the remaining milliseconds. Interrupt blocked reads and writes on cancellation. Signing and durable writes must also finish promptly. The library cannot preempt a foreign callback.
- Borrow pointers only for each call. Keep buffers disjoint and callbacks alive until close succeeds. Never throw through C. Supply nonempty requests up to 80 KiB and at most 4,112 KiB of response capacity. Only read the returned length on success. Treat pairing, routing material and request buffers as private.
- Reserve at most 32 handles per linked instance. Each allows one active operation. The handshake has a 30-second budget and exchange shares 15 seconds across send and receive. Grant checks still belong to the host.

| Result | Next step |
| --- | --- |
| OK (0), READY (7) | Continue after a successful call. Ready reports link state only. |
| INVALID (1) | Check handle lifetime, lengths and pointers. |
| BUSY (2) | Wait for the outstanding call or release an unused slot. Retry a busy close. |
| REFUSED (3) | Check the route, stream, current grant, pins and persistence. Close the failed attempt. |
| CANCELLED (4) | Finish teardown. |
| UNCERTAIN (5) | Reconcile the original operation before retry. |
| INTERNAL (6) | Stop using this handle and close it. |
| OFFLINE (8) | Open before exchange. |

## Admit a device on the Rust host

```mermaid
flowchart TB
    Lease[Device signer and store] --> Proof[Channel verifies proofs]
    Proof --> Commit[Host locks registry]
    Commit --> Policy{Current grant?}
    Policy -->|No| Refuse[Refuse]
    Policy -->|Yes| Floor[Persist host floor]
    Floor --> Scope{Operation allowed?}
    Scope -->|No| Refuse
    Scope -->|Yes| App[Run and recheck policy]
```

Use [channel::accept](../coven-mobile-transport/src/routing/channel.rs) with a trusted pairing and route context. Refresh the proof under the original deadline. In the commit callback, lock consumption, reload the registry and generation, check current policy and persist the floor from the verified proof. Check the signed request against the same identity and current operation allowlist before execution and recheck before replying. A memory grant never authorizes Chat execution. Chat owners must define and review separate capabilities, enrollment and replay handling before connecting a live session.

### Before connecting Chat

Follow the [Chat enrollment decision](https://github.com/OpenCoven/chat/blob/2c9dcfb9/docs/superpowers/specs/2026-11-12-mobile-first-release-design.md#transport-and-pairing). Keep LAN V1 local. Require explicit Mac confirmation over a pinned local connection for V2. Give each phone a distinct key, Chat grant and revocation identity. Rotate the legacy shared token at first enrollment. Enforce each device’s current permissions on both routes and terminate active and idle channels on revocation. The host must use existing send and Stop paths. A new grant needs an authenticated binding before use. Track that provisioning dependency in [#1732](https://github.com/OpenCoven/coven/issues/1732).

The Chat owner can pin a reviewed, reachable Coven revision after the [transport review](https://github.com/OpenCoven/coven/issues/1744). Keep [discovery and fallback](https://github.com/OpenCoven/coven/issues/1529), [physical acceptance](https://github.com/OpenCoven/coven/issues/1682) and [Chat integration](https://github.com/OpenCoven/chat/issues/612) separate from the loopback results. Confirm supported device and host versions before shipping.

## Check compatibility

```sh
cargo test --locked -p coven-mobile-transport -p coven-mobile-apple --all-targets
cargo test --locked -p coven-cli --bin coven -- mobile_memory::transport:: mobile_memory::gateway::transport_tests::
(cd crates/coven-mobile-transport/src/vectors && python3 generate.py --check && python3 generate-v2.py --check && node generate-channel-v2.mjs --check)
```

[The Swift client](swift/Loopback.swift) and [Rust example host](examples/loopback.rs) use disposable localhost framing and synthetic credentials. The host checks byte identity after a lost response and route change. It uses in-memory floors for one process. The Swift store illustrates a single-process lease. Use the gateway regression suite for real WebSocket routing, current authority and recovery. Keep the existing V1 and V2 fixtures unchanged when updating the interface.
