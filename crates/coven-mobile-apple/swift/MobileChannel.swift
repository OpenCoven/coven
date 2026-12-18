import CovenMobile
import Foundation

/// Bind this to one connected, message-oriented stream. Abort I/O when
/// cancelled and enforce the supplied budget across the entire record.
public protocol RecordStream: AnyObject, Sendable {
    func send(_ bytes: Data, milliseconds: UInt32) throws
    func receive(maximum: Int, milliseconds: UInt32) throws -> Data
    func cancel()
}

/// Hold the device's exclusive routing lease through open. A failed or
/// uncertain commit must throw. Reload durable state before reconnecting.
public protocol DeviceLease: AnyObject, Sendable {
    func sign(_ preimage: Data) throws -> Data
    func commit(generation: UInt64, expected: UInt64, next: UInt64, floor: UInt64) throws
}

public struct TransportFailure: Error {
    public let code: Int32
    init(_ code: Int32) { self.code = code }
}

private struct Bindings: Sendable {
    let stream: any RecordStream
    let lease: any DeviceLease
}

private final class Registry: @unchecked Sendable {
    static let shared = Registry()
    private let lock = NSLock()
    private var entries = [UInt64: Bindings]()

    subscript(id: UInt64) -> Bindings? {
        get { lock.withLock { entries[id] } }
        set {
            // Release user-owned objects only after unlocking. Their destructors
            // may close another channel.
            let old = lock.withLock {
                let previous = entries[id]
                entries[id] = newValue
                return previous
            }
            withExtendedLifetime(old) {}
        }
    }
}

private func callbacks() -> CovenCallbacks {
    CovenCallbacks(
        send: { id, p, n, ms in
            guard let entry = Registry.shared[id], let p else { return -1 }
            do {
                try entry.stream.send(Data(bytes: p, count: n), milliseconds: ms)
                return 0
            } catch { return -1 }
        },
        receive: { id, p, capacity, ms in
            guard let entry = Registry.shared[id], let p else { return -1 }
            do {
                let data = try entry.stream.receive(maximum: capacity, milliseconds: ms)
                guard !data.isEmpty, data.count <= capacity else { return -1 }
                data.copyBytes(to: p, count: data.count)
                return Int32(data.count)
            } catch { return -1 }
        },
        sign: { id, p, n, output in
            guard let entry = Registry.shared[id], let p, let output else { return -1 }
            do {
                let signature = try entry.lease.sign(Data(bytes: p, count: n))
                guard signature.count == 64 else { return -1 }
                signature.copyBytes(to: output, count: 64)
                return 0
            } catch { return -1 }
        },
        commit: { id, generation, old, next, floor in
            guard let entry = Registry.shared[id] else { return -1 }
            do {
                try entry.lease.commit(generation: generation, expected: old, next: next, floor: floor)
                return 0
            } catch { return -1 }
        })
}

/// One connection attempt. Call on a worker, keeping the signed operation
/// unchanged across uncertain outcomes. Cancellation may run on another thread.
public final class MobileChannel: Sendable {
    private let handle: UInt64

    public init(stream: any RecordStream, lease: any DeviceLease) throws {
        let id = coven_mobile_new()
        guard id != 0 else { throw TransportFailure(COVEN_BUSY) }
        handle = id
        Registry.shared[id] = Bindings(stream: stream, lease: lease)
    }

    public var status: Int32 { coven_mobile_status(handle) }

    public func open(_ pairing: inout CovenPairing) throws {
        defer { withExtendedLifetime(self) {} }
        let result = coven_mobile_open(handle, &pairing, callbacks())
        guard result == COVEN_OK else { throw TransportFailure(result) }
    }

    public func exchange(_ operation: Data) throws -> Data {
        defer { withExtendedLifetime(self) {} }
        guard !operation.isEmpty, operation.count <= COVEN_REQUEST_LIMIT else {
            throw TransportFailure(COVEN_INVALID)
        }
        var data = Data(count: Int(COVEN_RESPONSE_LIMIT))
        var count = 0
        let result = operation.withUnsafeBytes { input in
            data.withUnsafeMutableBytes { output in
                coven_mobile_exchange(handle, input.bindMemory(to: UInt8.self).baseAddress,
                    input.count, output.bindMemory(to: UInt8.self).baseAddress, output.count, &count)
            }
        }
        guard result == COVEN_OK else { throw TransportFailure(result) }
        data.count = count
        return data
    }

    public func cancel() {
        _ = coven_mobile_cancel(handle)
        Registry.shared[handle]?.stream.cancel()
    }

    /// Retry after the worker returns if a concurrent operation was busy.
    @discardableResult public func close() -> Int32 {
        cancel()
        let result = coven_mobile_close(handle)
        if result == COVEN_OK { Registry.shared[handle] = nil }
        return result
    }

    deinit { close() }
}
