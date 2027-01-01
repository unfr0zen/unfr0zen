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
    name: "Downstairs", mode: "heat", preset: "none", target: 20, currentTemperature: 19,
    currentHumidity: 52, temperatureScale: "C", batteryLevel: 3.89, currentVersion: "6.5-14",
    localIp: "192.168.1.42", rssi: -58, openthermHotWaterTarget: 60, hotWaterTemperature: 42)
}

func degrees(_ value: Double?) -> String {
  guard let value else { return "—" }
  return value.formatted(
    .number.locale(Locale(identifier: "en_US")).precision(.fractionLength(0...1))) + "°"
}

@MainActor @Observable final class Home {
  var connection = Connection.load()
  var reading: Reading?
  var demo = false
  var busy = false
  var message: String?
  var offline = false
  private var regularTarget: Double? = 20

  func preview() {
    demo = true
    regularTarget = 20
    reading = .sample
  }

  func reset() {
    do { try Connection.forget() } catch {
      message = error.localizedDescription
      return
    }
    connection = nil
    reading = nil
    demo = false
    offline = false
    message = nil
  }

  func pair(_ qr: String) async {
    guard !busy, connection == nil, !demo else { return }
    busy = true
    defer { busy = false }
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
    if link == .cellular {
      if connection?.cellular != true {
        return "Cellular access is off. Enable it at home in Settings."
      }
      if route == nil { return "Connect to home Wi-Fi to learn your public IP." }
      return "Cellular connection failed. Check port forwarding or refresh the IP on home Wi-Fi."
    }
    return "Couldn’t reach the paired device on Wi-Fi."
  }

  init() {
    monitor.pathUpdateHandler = { [weak self] path in
      Task { @MainActor in
        self?.link = Link(path)
        self?.restart()
      }
    }
    monitor.start(queue: DispatchQueue(label: "com.unfr0zen.network"))
  }

  func restart() {
    generation += 1
    nextLookup = .distantPast
    lookupFailed = false
    if connection != nil { offline = true }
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
    guard let route else {
      offline = true
      return
    }
    let before = revision
    let current = generation
    func valid() -> Bool {
      !Task.isCancelled && self.connection?.token == connection.token && generation == current
    }
    do {
      let data = try await connection.request("state", route: route)
      guard valid(), before == revision else { return }
      reading = try Reading.decode(data)
      offline = false
    } catch {
      if valid(), before == revision { offline = true }
      return
    }
    guard !route.remote, connection.cellular == true, Date() >= nextLookup else { return }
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

  private var revision = 0
  func change(_ key: String, _ value: String) {
    guard !busy, !offline, var state = reading else { return }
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
      reading = state
      return
    }
    guard let connection, let route else { return }
    let current = generation
    revision += 1
    busy = true
    Task {
      defer { busy = false }
      do {
        let data = try await connection.request(
          "state", route: route, method: "PUT", body: [key: value])
        guard generation == current else { return }
        reading = try Reading.decode(data)
      } catch { message = error.localizedDescription }
    }
  }
}
