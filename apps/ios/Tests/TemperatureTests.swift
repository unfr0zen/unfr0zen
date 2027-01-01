import Foundation

@main @MainActor struct TemperatureTests {
  static func waitFor(_ condition: () -> Bool) async throws {
    for _ in 0..<300 {
      if condition() { return }
      try await Task.sleep(for: .milliseconds(10))
    }
    fatalError("Timed out waiting for a temperature update")
  }

  static func main() async throws {
    let pin = String(repeating: "a", count: 64)
    let device = try Connection(qr: "unfr0zen://pair?host=192.168.1.42&pin=\(pin)&token=\(pin)")
    var server = Reading.sample
    server.action = "idle"
    var writes: [[String: String]] = []
    var pending: CheckedContinuation<Reading, Error>?
    var reads = 0
    let home = Home(connection: device, link: .wifi) { _, _, body in
      guard let body else {
        reads += 1
        return server
      }
      precondition(pending == nil, "Overlapping writes")
      writes.append(body)
      return try await withCheckedThrowingContinuation { pending = $0 }
    }
    func confirm(_ value: Double) {
      server.target = value
      let reply = pending!
      pending = nil
      reply.resume(returning: server)
    }
    await home.refresh()
    for _ in 0..<4 {
      home.adjust(.room, to: home.reading!.target! + 0.5)
    }
    precondition(home.reading?.target == 22 && home.reading?.action == "idle")
    precondition(home.syncing && !home.blocking && writes.isEmpty)
    try await waitFor { pending != nil }
    precondition(writes == [["target": "22.0"]])
    home.adjust(.room, to: 21.5)
    home.adjust(.room, to: 21)
    await home.refresh()
    precondition(reads == 1 && home.reading?.target == 21)
    try await Task.sleep(for: .milliseconds(350))
    confirm(22)
    try await waitFor { pending != nil }
    precondition(writes.last == ["target": "21.0"] && home.reading?.target == 21)
    confirm(21)
    try await waitFor { !home.busy }
    home.adjust(.water, to: 59)
    home.adjust(.water, to: 58)
    precondition(home.reading?.openthermHotWaterTarget == 58)
    try await waitFor { pending != nil }
    precondition(writes.last == ["opentherm_hot_water_target": "58.0"])
    pending!.resume(throwing: Problem.rejected)
    pending = nil
    try await waitFor { !home.busy && reads == 2 }
    precondition(home.message != nil && home.reading?.openthermHotWaterTarget == 60)
    home.adjust(.room, to: 20)
    home.adjust(.room, to: 21)
    try await waitFor { !home.busy }
    precondition(writes.count == 3)
    home.adjust(.room, to: 23)
    try await waitFor { pending != nil }
    home.restart()
    confirm(23)
    await Task.yield()
    precondition(home.connecting && !home.syncing && home.reading?.target == 21)
    print("Temperature checks passed")
  }
}
