import CryptoKit
import Foundation
import Network
import Security

enum Problem: String, LocalizedError {
  case qr = "Scan the unfr0zen pairing QR code. Matter codes are not supported."
  case access = "Pairing expired or access revoked. Scan a new code."
  case storage = "Could not save your connection in Keychain."
  case offline = "Thermostat unavailable. Check your network or home VPN."
  case profile =
    "Use a WireGuard configuration with one peer, an IPv4 address and AllowedIPs covering this thermostat."
  case certificate = "The thermostat certificate did not match the paired device."
  case rejected = "The thermostat didn’t confirm the change. Check the current setting."
  var errorDescription: String? { rawValue }
}

struct Connection: Codable {
  let host: String
  let fingerprint: String
  var token: String
  var wireGuard: String?
  var direct: Bool?

  init(qr: String) throws {
    guard let url = URLComponents(string: qr), url.scheme == "unfr0zen", url.host == "pair",
      let items = url.queryItems
    else { throw Problem.qr }
    func field(_ key: String) throws -> String {
      guard let value = items.first(where: { $0.name == key })?.value else { throw Problem.qr }
      return value
    }
    direct = items.contains { $0.name == "device" && $0.value == "nest" }
    host = try field("host")
    fingerprint = try field("pin")
    token = try field("token")
    guard let ip = IPv4Address(host), ip.debugDescription == host,
      host.hasPrefix("10.") || host.hasPrefix("192.168.")
        || (ip.rawValue[0] == 172 && (16...31).contains(ip.rawValue[1])),
      [fingerprint, token].allSatisfy({ $0.count == 64 && $0.allSatisfy(\.isHexDigit) })
    else { throw Problem.qr }
  }

  private static let query: [String: Any] = [
    kSecClass as String: kSecClassGenericPassword,
    kSecAttrService as String: "com.unfr0zen.thermostat",
    kSecAttrAccount as String: "bridge",
  ]

  static func load() -> Connection? {
    var query = query
    query[kSecReturnData as String] = true
    var item: CFTypeRef?
    guard SecItemCopyMatching(query as CFDictionary, &item) == errSecSuccess,
      let data = item as? Data
    else { return nil }
    guard let device = try? JSONDecoder().decode(Self.self, from: data) else { return nil }
    // Rewrite old records without the cached public IP and cellular preference.
    if let old = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
      old["publicIP"] != nil || old["cellular"] != nil
    {
      try? device.save()
    }
    return device
  }

  func save() throws {
    var query = Self.query
    query[kSecValueData as String] = try JSONEncoder().encode(self)
    query[kSecAttrAccessible as String] = kSecAttrAccessibleWhenUnlockedThisDeviceOnly
    let result = SecItemAdd(query as CFDictionary, nil)
    if result == errSecDuplicateItem {
      let values = [kSecValueData as String: try JSONEncoder().encode(self)]
      guard SecItemUpdate(Self.query as CFDictionary, values as CFDictionary) == errSecSuccess
      else { throw Problem.storage }
    } else if result != errSecSuccess {
      throw Problem.storage
    }
  }

  static func forget() throws {
    let status = SecItemDelete(query as CFDictionary)
    if status != errSecSuccess && status != errSecItemNotFound { throw Problem.storage }
  }

  func request(
    _ path: String, route: Route? = nil, method: String = "GET", body: [String: String]? = nil
  ) async throws
    -> Data
  {
    let payload = try body.map { try JSONEncoder().encode($0) }
    if route == .wireGuard {
      guard path == "state" else { throw Problem.access }
      return try await WireGuard.state(self, body: payload)
    }
    let config = URLSessionConfiguration.ephemeral
    // Cellular is needed for an external VPN route to the private address.
    // The initial QR exchange stays on Wi-Fi.
    config.allowsCellularAccess = path == "state"
    let session = URLSession(
      configuration: config, delegate: Pin(fingerprint), delegateQueue: nil)
    defer { session.invalidateAndCancel() }
    var request = URLRequest(
      url: URL(string: "https://\(host):8443/api/v1/\(path)")!,
      timeoutInterval: wireGuard != nil && method == "GET" ? 3 : 12)
    request.httpMethod = method
    request.setValue("Bearer " + token, forHTTPHeaderField: "Authorization")
    if let payload {
      request.httpBody = payload
      request.setValue("application/json", forHTTPHeaderField: "Content-Type")
    }
    let (data, response) = try await session.data(for: request)
    try Self.check((response as? HTTPURLResponse)?.statusCode ?? 0)
    return data
  }

  static func check(_ status: Int) throws {
    switch status {
    case 200: return
    case -1: throw Problem.certificate
    case 401: throw Problem.access
    case 409: throw Problem.rejected
    default: throw Problem.offline
    }
  }
}

// The QR authenticates the exact local, self-signed leaf certificate.
private final class Pin: NSObject, URLSessionTaskDelegate {
  let expected: String
  init(_ expected: String) { self.expected = expected }
  func urlSession(_ session: URLSession, didReceive challenge: URLAuthenticationChallenge) async
    -> (URLSession.AuthChallengeDisposition, URLCredential?)
  {
    guard let trust = challenge.protectionSpace.serverTrust,
      let leaf = (SecTrustCopyCertificateChain(trust) as? [SecCertificate])?.first,
      SHA256.hash(data: SecCertificateCopyData(leaf) as Data).map({ String(format: "%02x", $0) })
        .joined() == expected
    else { return (.cancelAuthenticationChallenge, nil) }
    return (.useCredential, URLCredential(trust: trust))
  }
  func urlSession(
    _ session: URLSession, task: URLSessionTask,
    willPerformHTTPRedirection response: HTTPURLResponse, newRequest request: URLRequest
  ) async -> URLRequest? { nil }
}
