import CryptoKit
import Foundation
import Network
import Security

enum Problem: String, LocalizedError {
  case qr = "Scan the unfr0zen pairing QR code. Matter codes are not supported."
  case access = "Pairing expired or access revoked. Scan a new code."
  case storage = "Could not save your connection in Keychain."
  case offline = "Thermostat unavailable. Check the bridge and Wi-Fi."
  case rejected = "The thermostat didn’t confirm the change. Check the current setting."
  var errorDescription: String? { rawValue }
}

struct Connection: Codable {
  let host: String
  let fingerprint: String
  var token: String
  var cellular: Bool?
  var publicIP: String?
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
    return try? JSONDecoder().decode(Self.self, from: data)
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
    let config = URLSessionConfiguration.ephemeral
    config.allowsCellularAccess = route?.remote == true
    let session = URLSession(
      configuration: config, delegate: Pin(fingerprint), delegateQueue: nil)
    defer { session.invalidateAndCancel() }
    var request = URLRequest(
      url: URL(string: "https://\(route?.host ?? host):8443/api/v1/\(path)")!, timeoutInterval: 12)
    request.httpMethod = method
    request.setValue("Bearer " + token, forHTTPHeaderField: "Authorization")
    if let body {
      request.httpBody = try JSONEncoder().encode(body)
      request.setValue("application/json", forHTTPHeaderField: "Content-Type")
    }
    let (data, response) = try await session.data(for: request)
    switch (response as? HTTPURLResponse)?.statusCode {
    case 200: return data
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
