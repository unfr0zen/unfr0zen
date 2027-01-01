import Foundation

@main struct RoutingTests {
  static func main() throws {
    let local = "192.168.1.42"
    let pin = String(repeating: "a", count: 64)
    let qr = "unfr0zen://pair?host=\(local)&pin=\(pin)&token=\(pin)"
    var direct = try Connection(qr: qr + "&device=nest")
    precondition(direct.direct == true)
    let bridge = try Connection(qr: qr)
    precondition(bridge.direct == false)
    let old = try JSONDecoder().decode(
      Connection.self,
      from: Data(
        """
        {"host":"\(local)","fingerprint":"\(pin)","token":"\(pin)"}
        """.utf8))
    precondition(old.cellular != true && old.publicIP == nil)
    func route(_ link: Link) -> Route? {
      Route.select(
        link, local: direct.host, enabled: direct.cellular == true, cached: direct.publicIP)
    }
    precondition(route(.wifi) == Route(host: local, remote: false))
    precondition(route(.cellular) == nil)
    direct.cellular = true
    precondition(route(.cellular) == nil)
    for ip in [local, "127.0.0.1", "100.64.0.1", "172.16.0.1", "169.254.1.1", "::1", "bad"] {
      direct.publicIP = ip
      precondition(route(.cellular) == nil)
    }
    for ip in ["1.1.1.1", "8.8.8.8"] {
      direct.publicIP = ip
      direct = try JSONDecoder().decode(Connection.self, from: JSONEncoder().encode(direct))
      precondition(route(.wifi)?.host == local)
      precondition(route(.cellular) == Route(host: ip, remote: true))
      precondition(route(.unavailable) == nil)
    }
    direct.cellular = false
    precondition(route(.cellular) == nil)
    print("Routing checks passed")
  }
}
