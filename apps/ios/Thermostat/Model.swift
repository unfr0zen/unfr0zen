import Network
import SwiftUI

struct Reading: Decodable {
  static func decode(_ data: Data) throws -> Reading {
    let decoder = JSONDecoder()
    decoder.keyDecodingStrategy = .convertFromSnakeCase
    return try decoder.decode(Self.self, from: data)
  }

  var name: String
  var mode: String
  var action: String?
  var preset: String
  var target: Double?
  var currentTemperature: Double?
  var currentHumidity: Double?
  var temperatureScale: String?
  var batteryLevel: Double?
  var currentVersion: String?
  var localIp: String?
  var rssi: Double?
  var openthermHotWaterTarget: Double?
  var hotWaterTemperature: Double?
  var hotWaterMinSetpoint: Double?
  var hotWaterMaxSetpoint: Double?
  var eco: Bool { preset == "eco" }
  var waterRange: ClosedRange<Double>? {
    let low = (hotWaterMinSetpoint ?? 40).rounded(.up)
    let high = (hotWaterMaxSetpoint ?? 65).rounded(.down)
    return low < high ? low...high : nil
  }
  var humidity: String { currentHumidity.map { String(format: "%.0f%%", $0) } ?? "—" }
  static let sample = Reading(
    name: "Downstairs", mode: "heat", action: "heating", preset: "none", target: 20,
    currentTemperature: 19,
    currentHumidity: 52, temperatureScale: "C", batteryLevel: 3.89, currentVersion: "6.5-14",
    localIp: "192.168.1.42", rssi: -58, openthermHotWaterTarget: 60, hotWaterTemperature: 42)
}

func degrees(_ value: Double?) -> String {
  guard let value else { return "—" }
  return value.formatted(
    .number.locale(Locale(identifier: "en_US")).precision(.fractionLength(0...1))) + "°"
}

@MainActor @Observable final class Home {
  var connection: Connection?
  private var confirmed: Reading?
  // Preview pending setpoints immediately. The heating glow still follows
  // the action reported by the thermostat, even while a write is pending.
  var reading: Reading? {
    guard var state = confirmed else { return nil }
    if let room = desired[.room] { state.target = room }
    if let water = desired[.water] { state.openthermHotWaterTarget = water }
    return state
  }
  var demo = false
  private(set) var blocking = false
  var busy: Bool { blocking || syncing }
  var syncing: Bool { !desired.isEmpty }
  var message: String?
  enum Reachability { case connecting, online, offline }
  private var reachability = Reachability.connecting
  var offline: Bool { reachability == .offline }
  var connecting: Bool { connection != nil && reachability == .connecting }
  var canControl: Bool { reachability == .online }
  var connectionLabel: String {
    switch reachability {
    case .connecting: return "Connecting…"
    case .offline: return "Offline"
    case .online: return route?.remote == true ? "Cellular" : "Local"
    }
  }
  private var regularTarget: Double? = 20

  func preview() {
    demo = true
    reachability = .online
    regularTarget = 20
    confirmed = .sample
  }

  func reset() {
    do { try Connection.forget() } catch {
      message = error.localizedDescription
      return
    }
    restart()
    connection = nil
    confirmed = nil
    demo = false
    reachability = .connecting
    message = nil
  }

  func pair(_ qr: String) async {
    guard !busy, connection == nil, !demo else { return }
    blocking = true
    defer { blocking = false }
    do {
      var device = try Connection(qr: qr)
      let data = try await device.request("pair", method: "POST")
      struct Response: Decodable { let token: String }
      device.token = try JSONDecoder().decode(Response.self, from: data).token
      try device.save()
      connection = device
    } catch { message = error.localizedDescription }
  }

  private let monitor = NWPathMonitor()
  private(set) var link = Link.unavailable
  private(set) var generation = 0
  private var nextLookup = Date.distantPast
  private(set) var lookupFailed = false
  var route: Route? {
    guard let connection else { return nil }
    return Route.select(
      link, local: connection.host, enabled: connection.cellular == true,
      cached: connection.publicIP)
  }
  var status: String {
    if link == .unavailable { return "No network connection. Check your Wi-Fi and try again." }
    if link == .cellular {
      if connection?.cellular != true {
        return "Cellular access is off. Enable it at home in Settings."
      }
      if route == nil { return "Connect to home Wi-Fi to learn your public IP." }
      return "Cellular connection failed. Check port forwarding or refresh the IP on home Wi-Fi."
    }
    return "Couldn’t reach the paired device on Wi-Fi."
  }

  typealias StateRequest = @MainActor (Connection, Route, [String: String]?) async throws -> Reading
  private let request: StateRequest

  init(
    connection: Connection? = Connection.load(), link: Link? = nil,
    request: @escaping StateRequest = { device, route, body in
      let data = try await device.request(
        "state", route: route, method: body == nil ? "GET" : "PUT", body: body)
      return try Reading.decode(data)
    }
  ) {
    self.connection = connection
    self.request = request
    if let link {
      self.link = link
      return
    }
    monitor.pathUpdateHandler = { [weak self] path in
      Task { @MainActor in
        self?.link = Link(path)
        self?.restart()
      }
    }
    monitor.start(queue: DispatchQueue(label: "com.unfr0zen.network"))
  }

  func restart() {
    // A cancelled request may already have reached the thermostat. Ignore
    // late replies and let a fresh read settle the dial on the new route.
    generation += 1
    if syncing {
      writer?.cancel()
      writer = nil
      desired.removeAll()
      message = "Connection changed. Check the temperature after reconnecting."
    }
    nextLookup = .distantPast
    lookupFailed = false
    if connection != nil { reachability = .connecting }
  }

  func enableCellular(_ enabled: Bool) {
    guard var device = connection else { return }
    device.cellular = enabled
    if !enabled { device.publicIP = nil }
    do {
      try device.save()
      connection = device
      restart()
    } catch { message = error.localizedDescription }
  }

  func refresh() async {
    guard let connection, !busy else { return }
    // A poll can finish after a write on the same connection. The revision
    // catches that race even when the network generation hasn't changed.
    let before = revision
    let current = generation
    func valid() -> Bool {
      !Task.isCancelled && self.connection?.token == connection.token && generation == current
    }
    // The path monitor can still be starting, or the thermostat waking up.
    // Retry a fast initial failure once. A slow timeout already gave it time.
    let retryAt = ContinuousClock.now + .milliseconds(1500)
    func read() async throws -> Reading {
      guard let route else { throw Problem.offline }
      return try await request(connection, route, nil)
    }
    do {
      let state: Reading
      do {
        state = try await read()
      } catch {
        guard valid(), before == revision, connecting, ContinuousClock.now < retryAt,
          (error as? Problem) != .access
        else { throw error }
        try await Task.sleep(until: retryAt, clock: .continuous)
        guard valid(), before == revision else { return }
        state = try await read()
      }
      guard valid(), before == revision else { return }
      confirmed = state
      reachability = .online
    } catch {
      if valid(), before == revision { reachability = .offline }
      return
    }
    guard let route, !route.remote, connection.cellular == true, Date() >= nextLookup else {
      return
    }
    do {
      let address = try await Route.discover()
      guard valid() else { return }
      if address != connection.publicIP {
        var updated = connection
        updated.publicIP = address
        try updated.save()
        self.connection = updated
      }
      nextLookup = Date().addingTimeInterval(900)
      lookupFailed = false
    } catch {
      if valid() {
        lookupFailed = true
        nextLookup = Date().addingTimeInterval(60)
      }
    }
  }

  enum Temperature: String {
    case room = "target"
    case water = "opentherm_hot_water_target"
  }
  private var desired: [Temperature: Double] = [:]
  private var writer: Task<Void, Never>?
  private var deadline = ContinuousClock.now

  func adjust(_ control: Temperature, to value: Double) {
    guard !blocking, canControl, let state = reading else { return }
    if control == .room {
      guard !state.eco, ["heat", "cool"].contains(state.mode), state.target != nil else { return }
    } else {
      guard state.openthermHotWaterTarget != nil else { return }
    }
    if demo {
      change(control.rawValue, String(value))
      return
    }
    guard let connection, let route else { return }
    revision += 1
    desired[control] = value
    // Each tap extends the same quiet period. The writer rechecks this
    // deadline after waking, so a burst of taps needs only one request.
    deadline = .now + .milliseconds(220)
    guard writer == nil else { return }
    let current = generation
    writer = Task { await flush(connection, route, current) }
  }

  // Keep the latest intent visible while sending at most one PUT at a time.
  private func flush(_ device: Connection, _ route: Route, _ current: Int) async {

    while generation == current, !desired.isEmpty {
      if ContinuousClock.now < deadline {
        try? await Task.sleep(until: deadline, clock: .continuous)
        continue
      }
      guard let (control, value) = desired.first, let state = confirmed else { break }
      let previous = control == .room ? state.target : state.openthermHotWaterTarget
      if previous == value {
        desired[control] = nil
        continue
      }
      do {
        let reply = try await request(device, route, [control.rawValue: String(value)])
        guard generation == current else { return }
        confirmed = reply
        // A newer tap during the await still needs its own PUT.
        if desired[control] == value { desired[control] = nil }
      } catch {
        guard generation == current else { return }
        desired.removeAll()
        writer = nil
        message = "Temperature change unconfirmed. " + error.localizedDescription
        await refresh()
        return
      }
    }
    if generation == current { writer = nil }
  }

  private var revision = 0
  func change(_ key: String, _ value: String) {
    guard !busy, canControl, var state = reading else { return }
    if demo {
      switch key {
      case "target":
        regularTarget = Double(value)
        state.target = regularTarget
      case "preset":
        state.preset = value
        state.target = state.eco ? 16 : regularTarget
      case "mode": state.mode = value
      case "opentherm_hot_water_target": state.openthermHotWaterTarget = Double(value)
      default: return
      }
      state.action =
        state.mode == "heat" && (state.target ?? 0) > (state.currentTemperature ?? 0)
        ? "heating" : "idle"
      confirmed = state
      return
    }
    guard let connection, let route else { return }
    let current = generation
    revision += 1
    blocking = true
    Task {
      defer { blocking = false }
      do {
        let reply = try await request(connection, route, [key: value])
        guard generation == current else { return }
        confirmed = reply
      } catch { message = error.localizedDescription }
    }
  }
}
