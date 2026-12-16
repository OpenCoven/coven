// Swift consumer of the packaged C module. Only the test launcher supplies
// this disposable identity. Production pairing never comes from the wire.
import CovenMobile
import CryptoKit
import Darwin
import Foundation

private enum Failure: Error { case io, persistence, fixture }
private struct Fixture: Decodable {
    let port: UInt16
    let host, device, noise, binding, seed: [UInt8]
}

private func fill<T>(_ field: inout T, _ bytes: [UInt8]) throws {
    guard MemoryLayout<T>.size == bytes.count else { throw Failure.fixture }
    withUnsafeMutableBytes(of: &field) { $0.copyBytes(from: bytes) }
}

// Simple local framing for the example only. The installed client would
// supply WebSocket messages from its direct or relay connection.
private final class LocalStream: RecordStream {
    let fd: Int32
    let firstSend = DispatchSemaphore(value: 0)

    init(port: UInt16) throws {
        let socketFD = socket(AF_INET, SOCK_STREAM, 0)
        guard socketFD >= 0 else { throw Failure.io }
        var address = sockaddr_in()
        address.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
        address.sin_family = sa_family_t(AF_INET)
        address.sin_port = port.bigEndian
        address.sin_addr.s_addr = inet_addr("127.0.0.1")
        var enabled: Int32 = 1
        let result = withUnsafePointer(to: &address) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                Darwin.connect(socketFD, $0, socklen_t(MemoryLayout<sockaddr_in>.size))
            }
        }
        guard result == 0, setsockopt(socketFD, SOL_SOCKET, SO_NOSIGPIPE, &enabled, 4) == 0,
              fcntl(socketFD, F_SETFL, O_NONBLOCK) == 0 else {
            Darwin.close(socketFD)
            throw Failure.io
        }
        fd = socketFD
    }
    deinit { Darwin.close(fd) }
    func cancel() { shutdown(fd, SHUT_RDWR) }

    private func transfer(_ data: inout Data, writing: Bool, until end: DispatchTime) throws {
        var ready = pollfd(fd: fd, events: Int16(writing ? POLLOUT : POLLIN), revents: 0)
        try data.withUnsafeMutableBytes { raw in
            guard let base = raw.baseAddress else { throw Failure.io }
            var offset = 0
            while offset < raw.count {
                let now = DispatchTime.now().uptimeNanoseconds
                guard now < end.uptimeNanoseconds else { throw Failure.io }
                let ms = Int32((end.uptimeNanoseconds - now) / 1_000_000)
                guard poll(&ready, 1, ms) == 1 else { throw Failure.io }
                let n = writing
                    ? Darwin.send(fd, base + offset, raw.count - offset, 0)
                    : Darwin.recv(fd, base + offset, raw.count - offset, 0)
                guard n > 0 else { throw Failure.io }
                offset += n
            }
        }
    }

    func send(_ bytes: Data, milliseconds: UInt32) throws {
        var message = Data([UInt8(bytes.count >> 8), UInt8(truncatingIfNeeded: bytes.count)])
        message.append(bytes)
        try transfer(&message, writing: true, until: .now() + .milliseconds(Int(milliseconds)))
        firstSend.signal()
    }

    func receive(maximum: Int, milliseconds: UInt32) throws -> Data {
        let end = DispatchTime.now() + .milliseconds(Int(milliseconds))
        var prefix = Data(count: 2)
        try transfer(&prefix, writing: false, until: end)
        let n = Int(prefix[0]) * 256 + Int(prefix[1])
        guard n > 0, n <= maximum else { throw Failure.io }
        var data = Data(count: n)
        try transfer(&data, writing: false, until: end)
        return data
    }
}

// This private, single-process test store uses a separate file per transport.
// An application must also lock across processes and bind to its enrollment.
private final class Lease: DeviceLease {
    let key: P256.Signing.PrivateKey
    let directory: URL
    let failCommit: Bool
    let file: URL
    init(_ fixture: Fixture, _ directory: URL, _ test: String) throws {
        key = try P256.Signing.PrivateKey(rawRepresentation: fixture.device)
        self.directory = directory
        file = directory.appendingPathComponent(test == "relay" ? "relay" : "direct")
        failCommit = test == "persist"
    }

    func sign(_ preimage: Data) throws -> Data {
        try key.signature(for: preimage).rawRepresentation
    }

    func read() throws -> [UInt64] {
        if !FileManager.default.fileExists(atPath: file.path) { return [1, 0, 0] }
        let values = try JSONDecoder().decode([UInt64].self, from: Data(contentsOf: file))
        guard values.count == 3 else { throw Failure.persistence }
        return values
    }

    func commit(generation: UInt64, expected: UInt64, next: UInt64, floor: UInt64) throws {
        let old = try read()
        guard !failCommit, old[0] == generation, old[1] == expected,
            next == expected + 1, floor >= old[2] else { throw Failure.persistence }
        let temp = directory.appendingPathComponent(UUID().uuidString)
        try JSONEncoder().encode([generation, next, floor]).write(to: temp, options: .withoutOverwriting)
        let f = try FileHandle(forWritingTo: temp)
        try f.synchronize()
        try f.close()
        guard rename(temp.path, file.path) == 0 else { throw Failure.persistence }
        let dir = Darwin.open(directory.path, O_RDONLY | O_DIRECTORY)
        guard dir >= 0 else { throw Failure.persistence }
        defer { Darwin.close(dir) }
        guard fsync(dir) == 0 else { throw Failure.persistence }
    }
}

@main
struct Loopback {
    static func main() throws {
        let fixture = try JSONDecoder().decode(Fixture.self, from: Data(contentsOf: URL(fileURLWithPath: CommandLine.arguments[1])))
        let work = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: work, withIntermediateDirectories: false, attributes: [.posixPermissions: 0o700])
        defer { try? FileManager.default.removeItem(at: work) }
        var operation = Data(repeating: 77, count: 70_000)
        operation.replaceSubrange(0..<16, with: withUnsafeBytes(of: UUID().uuid) { Data($0) })
        for test in ["wrong-pin","wrong-device","wrong-grant","stale","revoked","malformed","persist","cancel","direct","lost","relay","bad-reply"] + Array(repeating: "reconnect", count: 40) {
            let stream = try LocalStream(port: fixture.port)
            let lease = try Lease(fixture, work, test)
            let before = try lease.read()
            let channel = try MobileChannel(stream: stream, lease: lease)
            defer { precondition(channel.close() == COVEN_OK) }
            var p = CovenPairing()
            p.device_id.15 = test == "wrong-device" ? 3 : 1
            p.grant_id.15 = test == "wrong-grant" ? 4 : 2
            p.generation = test == "stale" ? 0 : before[0]
            p.next = before[1]
            p.floor = before[2]
            p.relay = test == "relay" ? 1 : 0
            try fill(&p.device_key, Array(lease.key.publicKey.x963Representation))
            try fill(&p.host_key, test == "wrong-pin" ? Array(lease.key.publicKey.x963Representation) : fixture.host)
            try fill(&p.noise_key, fixture.noise)
            try fill(&p.seed, fixture.seed)
            try fill(&p.binding, fixture.binding)
            if test == "cancel" {
                DispatchQueue.global().async {
                    precondition(stream.firstSend.wait(timeout: .now()+5) == .success)
                    precondition(channel.status == COVEN_BUSY)
                    do {
                        _ = try channel.exchange(Data([1]))
                        preconditionFailure("concurrent exchange accepted")
                    } catch let failure as TransportFailure {
                        precondition(failure.code == COVEN_BUSY)
                    } catch { preconditionFailure("unexpected error") }
                    channel.cancel()
                }
            }
            do {
                try channel.open(&p)
                precondition(channel.status == COVEN_READY)
                let reply = try channel.exchange(operation)
                guard ["direct","relay","reconnect"].contains(test), reply == operation else { throw Failure.fixture }
            } catch let failure as TransportFailure {
                let expected: Int32
                switch test {
                case "cancel": expected = COVEN_CANCELLED
                case "lost", "bad-reply": expected = COVEN_UNCERTAIN
                case "direct", "relay", "reconnect": throw failure
                default: expected = COVEN_REFUSED
                }
                guard failure.code == expected else { throw failure }
            }
            let advanced = ["direct","lost","relay","bad-reply","reconnect"].contains(test)
            let after = try lease.read()
            guard after[1] == before[1] + (advanced ? 1 : 0) else { throw Failure.persistence }
            print("PASS",test)
        }
    }
}
