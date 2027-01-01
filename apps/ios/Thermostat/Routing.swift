import Foundation
import Network

enum Link: Equatable {
  case wifi, cellular, unavailable

  init(_ path: NWPath) {
    if path.status != .satisfied {
      self = .unavailable
    } else if path.usesInterfaceType(.wifi) || path.usesInterfaceType(.wiredEthernet) {
      self = .wifi
    } else if path.usesInterfaceType(.cellular) {
      self = .cellular
    } else {
      self = .unavailable
    }
  }
}

struct Route: Equatable {
  let host: String
  let remote: Bool

  // Wi-Fi always tries the paired LAN address. A failed local request
  // must not silently switch to the cached cellular endpoint.
  static func select(_ link: Link, local: String, enabled: Bool, cached: String?) -> Route? {
    switch link {
    case .wifi: return Route(host: local, remote: false)
    case .cellular:
      guard enabled, let cached, publicAddress(cached) else { return nil }
      return Route(host: cached, remote: true)
    case .unavailable: return nil
    }
  }

  static func publicAddress(_ text: String) -> Bool {
    guard let ip = IPv4Address(text), ip.debugDescription == text else { return false }
    let b = ip.rawValue
    switch (b[0], b[1], b[2]) {
    case (0, _, _), (10, _, _), (100, 64...127, _), (127, _, _), (169, 254, _),
      (172, 16...31, _), (192, 0, 0), (192, 0, 2), (192, 88, 99), (192, 168, _),
      (198, 18...19, _), (198, 51, 100), (203, 0, 113), (224...255, _, _):
      return false
    default: return true
    }
  }

  // Only called after a successful authenticated read over the local connection.
  static func discover() async throws -> String {
    let config = URLSessionConfiguration.ephemeral
    config.allowsCellularAccess = false
    config.timeoutIntervalForRequest = 5
    config.urlCache = nil
    let session = URLSession(configuration: config)
    defer { session.invalidateAndCancel() }
    let (data, response) = try await session.data(from: URL(string: "https://api.ipify.org")!)
    let address = String(decoding: data, as: UTF8.self).trimmingCharacters(
      in: .whitespacesAndNewlines)
    guard (response as? HTTPURLResponse)?.statusCode == 200, publicAddress(address) else {
      throw URLError(.badServerResponse)
    }
    return address
  }
}
