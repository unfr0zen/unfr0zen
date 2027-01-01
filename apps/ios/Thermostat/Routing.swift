import Foundation
import Network

enum Link: Equatable {
  case wifi, cellular, other, unavailable

  init(_ path: NWPath) {
    if path.status != .satisfied {
      self = .unavailable
    } else if path.usesInterfaceType(.wifi) || path.usesInterfaceType(.wiredEthernet) {
      self = .wifi
    } else if path.usesInterfaceType(.cellular) {
      self = .cellular
    } else {
      // A VPN can present a usable path without identifying its underlying radio.
      self = .other
    }
  }
}

enum Route {
  case direct, wireGuard

  // Only an unreachable address can trigger a fallback. A TLS failure, HTTP
  // rejection or malformed response must never select a different transport.
  static func unreachable(_ error: Error) -> Bool {
    guard let error = error as? URLError else { return false }
    switch error.code {
    case .cannotConnectToHost, .timedOut, .notConnectedToInternet, .networkConnectionLost:
      return true
    default: return false
    }
  }
}

enum WireGuard {
  // The Go client owns one in-memory network stack. Serialize its operations
  // off the main thread, including disposal on a route change or backgrounding.
  private static let queue = DispatchQueue(label: "com.unfr0zen.wireguard")

  static func validate(_ profile: String, host: String) throws {
    guard profile.utf8.count <= 32768, !profile.utf8.contains(0),
      NestValidate(profile, host) == 1
    else { throw Problem.profile }
  }

  static func close() {
    queue.async { NestClose() }
  }

  static func state(_ device: Connection, body: Data?) async throws -> Data {
    guard let profile = device.wireGuard else { throw Problem.profile }
    let payload = body.map { String(decoding: $0, as: UTF8.self) } ?? ""
    try Task.checkCancellation()
    return try await withCheckedThrowingContinuation { continuation in
      queue.async {
        var reply: UnsafeMutablePointer<CChar>?
        let status = NestState(
          profile, device.host, device.fingerprint, device.token, payload, &reply)
        defer { free(reply) }
        do {
          try Connection.check(Int(status))
          guard let reply else { throw Problem.offline }
          continuation.resume(returning: Data(bytes: reply, count: strlen(reply)))
        } catch { continuation.resume(throwing: error) }
      }
    }
  }
}
