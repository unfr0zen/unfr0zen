import SwiftUI
import UniformTypeIdentifiers
import VisionKit

struct WireGuardSettings: View {
  let home: Home
  @State private var importing = false
  @State private var scanning = false
  @State private var scanned: String?
  @State private var removing = false
  @State private var testing = false
  @State private var message: String?

  var body: some View {
    List {
      Section {
        Label(
          home.connection?.wireGuard == nil ? "Not configured" : "Fallback enabled",
          systemImage: "lock.shield")
        LabeledContent("Connection", value: home.connectionLabel)
        if let host = home.connection?.host {
          LabeledContent("Private address", value: host)
        }
      } footer: {
        Text(
          "On Wi-Fi or cellular, the app tries your thermostat directly first. If it can’t reach that address, it can use a private WireGuard tunnel for this app alone."
        )
      }
      Section {
        Button {
          importing = true
        } label: {
          Label("Import configuration file", systemImage: "doc")
        }
        Button {
          if DataScannerViewController.isSupported && DataScannerViewController.isAvailable {
            scanning = true
          } else {
            message = "Allow camera access in iPhone Settings or import a configuration file."
          }
        } label: {
          Label("Scan WireGuard QR code", systemImage: "qrcode.viewfinder")
        }
      } header: {
        Text(home.connection?.wireGuard == nil ? "Set up" : "Replace configuration")
      } footer: {
        Text(
          "Use a dedicated WireGuard .conf file or QR code from your home router. For MikroTik Back To Home, export a new share with home network access. The configuration contains your private key. Keep it secret."
        )
      }
      if home.connection?.wireGuard != nil {
        Section {
          Button {
            Task { await test() }
          } label: {
            HStack {
              Label("Test WireGuard", systemImage: "checkmark.shield")
              if testing {
                Spacer()
                ProgressView()
              }
            }
          }
          Button("Remove configuration", role: .destructive) { removing = true }
        } footer: {
          Text(
            "The test reads the thermostat through WireGuard even on home Wi-Fi. Removing the configuration deletes the app’s saved key. Revoke the peer separately on your router."
          )
        }
      }
    }
    .disabled(testing || home.busy)
    .navigationTitle("WireGuard")
    .navigationBarTitleDisplayMode(.inline)
    .fileImporter(isPresented: $importing, allowedContentTypes: [.data]) { result in
      do {
        let url = try result.get()
        let access = url.startAccessingSecurityScopedResource()
        defer { if access { url.stopAccessingSecurityScopedResource() } }
        let file = try FileHandle(forReadingFrom: url)
        defer { try? file.close() }
        guard let data = try file.read(upToCount: 32769),
          let text = String(data: data, encoding: .utf8)
        else { throw Problem.profile }
        save(text)
      } catch { message = "Couldn’t read this file. Select a WireGuard configuration." }
    }
    .fullScreenCover(
      isPresented: $scanning,
      onDismiss: {
        if let scanned {
          self.scanned = nil
          save(scanned)
        }
      }
    ) {
      Scanner { code in
        scanned = code
        scanning = false
      }.ignoresSafeArea()
    }
    .confirmationDialog(
      "Remove WireGuard from this phone?", isPresented: $removing, titleVisibility: .visible
    ) {
      Button("Remove configuration", role: .destructive) { save(nil) }
    }
    .alert("WireGuard", isPresented: Binding(get: { message != nil }, set: { _ in message = nil }))
    {
      Button("OK") { message = nil }
    } message: {
      Text(message ?? "")
    }
  }

  private func save(_ profile: String?) {
    do {
      try home.configureWireGuard(profile)
    } catch { message = error.localizedDescription }
  }

  @MainActor private func test() async {
    guard !testing, let device = home.connection else { return }
    testing = true
    defer {
      testing = false
      if home.route != .wireGuard { WireGuard.close() }
    }
    do {
      let data = try await device.request("state", route: .wireGuard)
      _ = try Reading.decode(data)
      message = "Thermostat reached and verified over WireGuard."
    } catch { message = error.localizedDescription }
  }
}
