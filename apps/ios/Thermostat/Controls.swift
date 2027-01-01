import SwiftUI

struct Controls: View {
  let home: Home
  let state: Reading
  let water: Bool
  @Environment(\.colorScheme) private var scheme
  @Environment(\.accessibilityReduceMotion) private var reduceMotion
  private var heating: Bool {
    !water && !home.offline && state.mode != "off" && state.action == "heating"
  }
  private func glow(_ size: CGFloat) -> some View {
    let dark = scheme == .dark
    return RadialGradient(
      stops: [
        .init(
          color: dark
            ? Color(red: 0.30, green: 0.09, blue: 0.02) : Color(red: 1, green: 0.95, blue: 0.82),
          location: 0),
        .init(
          color: dark
            ? Color(red: 0.24, green: 0.08, blue: 0.04) : Color(red: 1, green: 0.86, blue: 0.72),
          location: 0.48),
        .init(
          color: Color(red: 1, green: 0.38, blue: 0.02).opacity(dark ? 0.56 : 0.32), location: 0.69),
        .init(color: .orange.opacity(0.10), location: 0.86),
        .init(color: .orange.opacity(0), location: 1),
      ], center: .center, startRadius: 0, endRadius: size * 0.64
    )
    .padding(-size * 0.15).opacity(heating ? 1 : 0)
    .animation(reduceMotion ? nil : .easeInOut(duration: 0.45), value: heating)
    .allowsHitTesting(false)
  }
  @State private var draft: Double?
  var range: ClosedRange<Double> { water ? state.waterRange ?? 40...65 : 4.5...35 }
  var target: Double? { water ? home.reading?.openthermHotWaterTarget : home.reading?.target }
  var step: Double { water ? 1 : 0.5 }
  var accent: Color { water || state.mode == "cool" ? waterBlue : flame }
  var enabled: Bool {
    target != nil && (water || (!state.eco && ["heat", "cool"].contains(state.mode)))
  }
  var title: String {
    if water { return "Heat to" }
    if state.mode == "off" { return "Off" }
    if state.mode == "heat_cool" { return "Auto" }
    if state.eco { return "Eco" }
    return state.mode == "cool" ? "Cool to" : "Heat to"
  }
  func clamp(_ value: Double) -> Double {
    min(range.upperBound, max(range.lowerBound, (value / step).rounded() * step))
  }
  func send(_ value: Double) {
    home.adjust(water ? .water : .room, to: clamp(value))
  }
  var body: some View {
    ScrollView {
      VStack(spacing: 22) {
        GeometryReader { geo in
          let size = geo.size.width
          let radius = size / 2 - 20
          let fraction =
            (clamp(draft ?? target ?? range.lowerBound) - range.lowerBound)
            / (range.upperBound - range.lowerBound)
          let angle = -174 + 348 * fraction
          ZStack {
            Circle().stroke(accent.opacity(0.21), lineWidth: 24).padding(20)
            Circle().trim(from: 0, to: 348 / 360 * fraction).stroke(accent, lineWidth: 24)
              .rotationEffect(.degrees(96)).padding(20).shadow(
                color: accent.opacity(heating || water ? (scheme == .dark ? 0.9 : 0.45) : 0),
                radius: 15
              )
              .animation(reduceMotion ? nil : .easeInOut(duration: 0.45), value: heating)
            ForEach(0...119, id: \.self) { i in
              Rectangle().fill(i <= Int(fraction * 116) ? Color.white : ink.opacity(0.5)).frame(
                width: 1, height: i % 5 == 0 ? 20 : 12
              ).offset(y: -radius).rotationEffect(.degrees(Double(i) * 3 - 174))
            }
            Circle().fill(.white).frame(width: 36, height: 36).shadow(
              color: .black.opacity(0.25), radius: 4, y: 3
            ).offset(y: -radius).rotationEffect(.degrees(angle))
            VStack {
              if heating {
                Label(
                  state.mode == "heat_cool" ? "Heating" : state.eco ? "Eco heating" : "Heating to",
                  systemImage: "flame"
                )
                .font(.title2.bold()).lineLimit(1).minimumScaleFactor(0.75)
              } else {
                Text(title).font(.title2.bold())
              }
              Text(
                !water && ["off", "heat_cool"].contains(state.mode) ? "—" : degrees(draft ?? target)
              ).font(.system(size: size * 0.30, weight: .bold)).minimumScaleFactor(0.6).lineLimit(1)
              Text(
                "Now " + degrees(water ? state.hotWaterTemperature : state.currentTemperature)
              ).font(.title2.bold()).foregroundStyle(ink.opacity(0.78))
            }.frame(width: size * 0.72).overlay(alignment: .bottom) {
              if home.syncing {
                ProgressView().controlSize(.small).offset(y: 23).accessibilityLabel(
                  "Saving temperature")
              }
            }
          }.background { glow(size) }.contentShape(Circle()).gesture(
            DragGesture(minimumDistance: 5).onChanged { gesture in
              let x = gesture.location.x - size / 2
              let y = gesture.location.y - size / 2
              let start = gesture.startLocation
              let radians = angle * Double.pi / 180
              let dx = start.x - size / 2 - radius * sin(radians)
              let dy = start.y - size / 2 + radius * cos(radians)
              guard draft != nil || hypot(dx, dy) < 32, enabled, hypot(x, y) > radius * 0.6 else {
                return
              }
              let a = atan2(x, -y) * 180 / Double.pi
              // The two ends meet at the bottom. Crossing that gap must not
              // jump from the lowest setpoint to the highest in one drag.
              guard abs(a) <= 174, abs(a - angle) < 180 else { return }
              draft = clamp(
                range.lowerBound + (a + 174) / 348 * (range.upperBound - range.lowerBound))
            }.onEnded { _ in
              if enabled, let draft { send(draft) }
              draft = nil
            })
        }.aspectRatio(1, contentMode: .fit)
        HStack(spacing: 72) {
          ForEach([-1, 1], id: \.self) { direction in
            Button {
              send((target ?? 0) + Double(direction) * step)
            } label: {
              Image(systemName: direction < 0 ? "minus" : "plus").font(.title.bold()).frame(
                width: 74, height: 74
              ).winterPanel(Circle())
            }.accessibilityLabel(direction < 0 ? "Decrease temperature" : "Increase temperature")
              .disabled(
                !enabled
                  || (direction < 0
                    ? (target ?? 0) <= range.lowerBound : (target ?? 0) >= range.upperBound)
              )
          }
        }
        HStack {
          Label(water ? "Hot Water" : "Humidity", systemImage: "drop")
          Spacer()
          Text(water ? degrees(target) : state.humidity).bold()
        }.font(.title3.weight(.medium)).padding().winterPanel(RoundedRectangle(cornerRadius: 16))
        if !water {
          HStack {
            Menu {
              Button("Heat") { home.change("mode", "heat") }
              Button("Cool") { home.change("mode", "cool") }
              Button("Off") { home.change("mode", "off") }
            } label: {
              tile("Mode", "heat.waves")
            }
            Button {
              home.change("preset", state.eco ? "none" : "eco")
            } label: {
              tile("Eco", state.eco ? "leaf.fill" : "leaf").foregroundStyle(
                state.eco ? waterBlue : ink)
            }
          }.disabled(home.busy)
        }
      }.disabled(home.blocking || home.offline).padding(14)
    }
  }
  func tile(_ label: String, _ icon: String) -> some View {
    VStack {
      Image(systemName: icon).font(.title)
      Text(label).font(.headline)
    }.frame(maxWidth: .infinity).padding(.vertical, 12).winterPanel(
      RoundedRectangle(cornerRadius: 20))
  }
}

struct SettingsView: View {
  let home: Home
  let forget: () -> Void
  @Environment(\.dismiss) var dismiss
  @State private var confirm = false
  @State private var forwarding = false
  var body: some View {
    NavigationStack {
      List {
        if let state = home.reading {
          Section(state.name) {
            info("Thermostat unit", "thermometer.medium", state.temperatureScale.map { "°" + $0 })
            info("Humidity", "drop", state.humidity)
            info(
              "Battery voltage", "battery.75percent",
              state.batteryLevel.map { String(format: "%.2f V", $0) })
            info("Firmware", "cpu", state.currentVersion)
          }
          Section("Network") {
            info("Local IP", "desktopcomputer", state.localIp)
            info("Wi-Fi signal", "wifi", state.rssi.map { String(format: "%.0f dBm", $0) })
          }
        }
        if let device = home.connection {
          Section {
            info("Paired with", "network", device.direct == true ? "Thermostat" : "Bridge")
            info(
              "Connection",
              home.route?.remote == true ? "antenna.radiowaves.left.and.right" : "wifi",
              home.offline ? "Offline" : home.route?.remote == true ? "Cellular" : "Local")
            Toggle(
              "Cellular access",
              isOn: Binding(
                get: { device.cellular == true },
                set: { enabled in
                  if enabled { forwarding = true } else { home.enableCellular(false) }
                })
            ).disabled(home.busy)
            if device.cellular == true {
              info("Public IPv4", "globe", device.publicIP ?? "Pending")
              if home.lookupFailed {
                Text(
                  device.publicIP == nil
                    ? "IP lookup failed. Retrying on home Wi-Fi."
                    : "IP lookup failed. Keeping the last saved address."
                ).font(.footnote)
              }
              if home.offline { Text(home.status).font(.footnote) }
            }
            Button("Port forwarding instructions") { forwarding = true }
          } header: {
            Text("Remote access")
          } footer: {
            Text(
              "Cellular access requires port forwarding. Forward TCP 8443 to \(device.host):8443.")
          }
        }
        if home.connection == nil && !home.demo {
          Section("Getting started") {
            Text(
              "Connect to your home Wi-Fi and scan the QR code on the thermostat. Allow camera and local network access when prompted."
            )
            Button("Open iPhone settings") {
              if let url = URL(string: UIApplication.openSettingsURLString) {
                UIApplication.shared.open(url)
              }
            }
          }
        } else {
          Button(home.demo ? "Exit demo" : "Forget thermostat", role: .destructive) {
            if home.demo { forget() } else { confirm = true }
          }.disabled(home.busy).confirmationDialog(
            "Remove this connection from this phone?", isPresented: $confirm,
            titleVisibility: .visible
          ) {
            Button("Forget thermostat", role: .destructive, action: forget)
          }
        }
      }.scrollContentBackground(.hidden).background(sky).navigationTitle("Settings")
        .toolbar { ToolbarItem(placement: .confirmationAction) { Button("Done") { dismiss() } } }
    }.tint(linkBlue).presentationDetents([.fraction(0.8), .large]).presentationDragIndicator(
      .visible
    )
    // List sections can be recycled while presenting. Keep a single presenter
    // on the settings stack for both the switch and the instructions button.
    .sheet(isPresented: $forwarding) {
      if let device = home.connection {
        NavigationStack {
          List {
            Section("Router setup") {
              Text(
                "Reserve \(device.host) for your \(device.direct == true ? "thermostat":"bridge") in the router’s DHCP settings."
              )
              Text(
                "Forward external TCP port 8443 to \(device.host) on TCP port 8443. This makes the paired HTTPS API reachable from the internet. Never forward the internal Nest service, MQTT or SSH."
              )
              Text(
                "You need a reachable public IPv4 address. If your ISP uses carrier-grade NAT, ask about a public IPv4 address."
              )
            }
            Section("How it works") {
              Text(
                "On home Wi-Fi, the app checks your public IPv4 with api.ipify.org and saves it in Keychain. Disable VPN during setup. Open the app at home after your IP changes."
              )
              Text(
                "Turn Wi-Fi off to test cellular access. Enabling this feature does not configure your router. Remove the forwarding rule when you turn it off."
              )
            }
            if device.cellular != true {
              Button("Enable cellular access") {
                forwarding = false
                home.enableCellular(true)
              }
            }
          }.navigationTitle("Port forwarding").navigationBarTitleDisplayMode(.inline).toolbar {
            Button("Close") { forwarding = false }
          }
        }
      }
    }
  }
  func info(_ label: String, _ icon: String, _ value: String?) -> some View {
    LabeledContent {
      Text(value ?? "—")
    } label: {
      Label(label, systemImage: icon).foregroundStyle(.primary)
    }
  }
}
