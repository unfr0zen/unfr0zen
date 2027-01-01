import Foundation

@main @MainActor struct ConnectionTests {
  static func main() async throws {
    let pin = String(repeating: "a", count: 64)
    let device = try Connection(qr: "unfr0zen://pair?host=192.168.1.42&pin=\(pin)&token=\(pin)")
    var attempts = 0
    var reachable = true
    let home = Home(connection: device, link: .wifi) { _, _, body in
      precondition(body == nil)
      attempts += 1
      if attempts == 1 || !reachable { throw Problem.offline }
      return .sample
    }
    precondition(home.connecting && !home.offline)
    let first = Task { await home.refresh() }
    while attempts == 0 { await Task.yield() }
    precondition(home.connecting && !home.offline)
    await first.value
    precondition(attempts == 2 && home.canControl && home.connectionLabel == "Direct")

    home.restart()
    precondition(home.connecting && !home.offline && home.reading != nil)
    home.adjust(.room, to: 24)
    precondition(!home.syncing)
    reachable = false
    await home.refresh()
    precondition(attempts == 4 && home.offline && !home.connecting && home.reading != nil)
    reachable = true
    await home.refresh()
    precondition(home.canControl && !home.offline)

    let noPath = Home(connection: device, link: .unavailable) { _, _, _ in
      fatalError("A missing route must not issue a request")
    }
    let pending = Task { await noPath.refresh() }
    try await Task.sleep(for: .milliseconds(50))
    precondition(noPath.connecting && !noPath.offline)
    pending.cancel()
    await pending.value
    precondition(!noPath.offline)
    await noPath.refresh()
    precondition(noPath.offline && noPath.reading == nil)
    print("Connection checks passed")
  }
}
