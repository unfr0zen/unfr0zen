import Foundation

@main @MainActor struct RoutingTests {
  static func main() async throws {
    let host = "192.168.1.42"
    let pin = String(repeating: "a", count: 64)
    let qr = "unfr0zen://pair?host=\(host)&pin=\(pin)&token=\(pin)"
    var device = try Connection(qr: qr + "&device=nest")
    let bridge = try Connection(qr: qr)
    precondition(device.direct == true && bridge.direct == false)
    let legacy = Data(
      """
      {"host":"\(host)","fingerprint":"\(pin)","token":"\(pin)","cellular":true,"publicIP":"1.1.1.1"}
      """.utf8)
    let old = try JSONDecoder().decode(Connection.self, from: legacy)
    let saved = String(decoding: try JSONEncoder().encode(old), as: UTF8.self)
    precondition(
      old.host == host && old.wireGuard == nil && !saved.contains("publicIP")
        && !saved.contains("cellular"))
    let key = Data(repeating: 1, count: 32).base64EncodedString()
    let profile = """
      [Interface]
      Address = 10.1.1.2/32
      PrivateKey = \(key)
      [Peer]
      PublicKey = \(Data(repeating: 2, count: 32).base64EncodedString())
      AllowedIPs = 192.168.1.0/24
      Endpoint = example.org:51820
      """
    try WireGuard.validate(profile, host: host)
    for bad in [qr, profile + "\n[Peer]", profile + "\0"] {
      do {
        try WireGuard.validate(bad, host: host)
        fatalError("accepted invalid configuration")
      } catch Problem.profile {}
    }

    for link in [Link.cellular, .wifi, .other] {
      let direct = Home(connection: old, link: link) { connection, route, _ in
        precondition(route == .direct && connection.host == host)
        return .sample
      }
      await direct.refresh()
      precondition(direct.canControl && direct.connectionLabel == "Direct")
    }
    device.wireGuard = profile
    var calls: [Route] = []
    var local = false
    let home = Home(connection: device, link: .cellular) { _, route, body in
      calls.append(route)
      if route == .direct && !local { throw URLError(.timedOut) }
      if body != nil { throw URLError(.networkConnectionLost) }
      return .sample
    }
    await home.refresh()
    await home.refresh()
    precondition(calls == [.direct, .wireGuard, .wireGuard] && home.connectionLabel == "WireGuard")
    home.change("preset", "eco")
    while home.busy { await Task.yield() }
    precondition(calls.count == 4 && calls.last == .wireGuard)
    local = true
    home.restart()
    await home.refresh()
    precondition(calls.last == .direct && home.canControl)
    for failure: Error in [
      Problem.access, Problem.certificate, URLError(.serverCertificateUntrusted),
      URLError(.cancelled),
    ] {
      let blocked = Home(connection: device, link: .wifi) { _, route, _ in
        precondition(route == .direct)
        throw failure
      }
      await blocked.refresh()
      precondition(blocked.offline)
    }
    print("Routing checks passed")
  }
}
