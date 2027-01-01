import AVFoundation
import SwiftUI
import VisionKit

@main struct Unfr0zen: App {
  var body: some Scene {
    WindowGroup { Root().tint(linkBlue) }
  }
}

struct Root: View {
  @State private var home = Home()
  @State private var settings = false
  @State private var scanner = false
  @State private var water: Bool?
  @Environment(\.scenePhase) private var phase

  var body: some View {
    NavigationStack {
      Group {
        if let state = home.reading {
          if let water {
            Controls(home: home, state: state, water: water)
          } else {
            dashboard(state)
          }
        } else if home.connection != nil {
          VStack(spacing: 24) {
            if home.offline {
              ContentUnavailableView(
                "Unable to connect", systemImage: "wifi.slash",
                description: Text(home.status))
              Button("Connection settings") { settings = true }
            } else {
              ProgressView("Connecting to thermostat…")
            }
          }.padding()
        } else {
          welcome
        }
      }
      .navigationBarTitleDisplayMode(.inline)
      .toolbar {
        if water != nil {
          ToolbarItem(placement: .topBarLeading) {
            Button("Back", systemImage: "chevron.left") { water = nil }.labelStyle(.iconOnly)
          }
        }
        if let state = home.reading {
          ToolbarItem(placement: .principal) {
            if water != nil {
              Text(water == true ? "Hot Water" : state.name).font(.title2.bold())
            } else if home.demo {
              Text("Demo").font(.caption.bold()).foregroundStyle(linkBlue)
            }
          }
        }
        ToolbarItem(placement: .topBarTrailing) {
          Button("Settings", systemImage: "gearshape.fill") { settings = true }.labelStyle(
            .iconOnly)
        }
      }
      .safeAreaInset(edge: .bottom) {
        if home.connecting && home.reading != nil {
          HStack {
            ProgressView()
            Text("Reconnecting…")
          }.padding(8).background(frost, in: Capsule())
        } else if home.offline && home.reading != nil {
          Label("Offline · Last readings", systemImage: "wifi.slash").padding(8).background(
            frost, in: Capsule())
        } else if home.blocking {
          ProgressView().padding(6)
        }
      }
      .frame(maxWidth: .infinity, maxHeight: .infinity)
      .background(sky.ignoresSafeArea())
      .sheet(isPresented: $settings) {
        SettingsView(home: home) {
          settings = false
          water = nil
          home.reset()
        }
      }
      .fullScreenCover(isPresented: $scanner) {
        Scanner { code in
          scanner = false
          if let code { Task { await home.pair(code) } }
        }.ignoresSafeArea()
      }
      .alert(
        "Thermostat",
        isPresented: Binding(get: { home.message != nil }, set: { _ in home.message = nil })
      ) {
      } message: {
        Text(home.message ?? "")
      }
    }
    .tint(ink)
    .task(id: phase == .active && home.connection != nil ? home.generation : nil) {
      guard phase == .active, home.connection != nil else { return }
      while !Task.isCancelled {
        await home.refresh()
        try? await Task.sleep(for: .seconds(5))
      }
    }
    .onChange(of: phase) { _, phase in
      if phase == .active { home.restart() }
      if phase == .background { WireGuard.close() }
    }
    .onChange(of: home.reading?.openthermHotWaterTarget) { _, target in
      if water == true && target == nil { water = nil }
    }
    .onAppear {
      #if DEBUG
        if home.connection == nil && ProcessInfo.processInfo.arguments.contains("-demo") {
          home.preview()
        }
      #endif
    }
  }

  func house(_ title: String) -> some View {
    Color.clear.aspectRatio(1.04, contentMode: .fit)
      .overlay { Image("WinterHouse").resizable().scaledToFill().accessibilityHidden(true) }
      .clipped()
      .mask(
        LinearGradient(
          stops: [
            .init(color: .clear, location: 0), .init(color: .black, location: 0.11),
            .init(color: .black, location: 0.84), .init(color: .clear, location: 1),
          ], startPoint: .top, endPoint: .bottom)
      )
      .overlay(alignment: .topLeading) {
        Text(title).font(.largeTitle.weight(.heavy)).foregroundStyle(ink)
          .padding(.leading, 24).accessibilityAddTraits(.isHeader)
      }
  }

  var welcome: some View {
    ScrollView {
      VStack(spacing: 20) {
        house("Welcome")
        Text("Add your thermostat").font(.title.bold())
        Text("Scan the QR code to connect.").font(.title3).foregroundStyle(
          ink.opacity(0.8)
        ).multilineTextAlignment(.center).padding(.horizontal, 36)
        Button {
          Task {
            guard DataScannerViewController.isSupported,
              await AVCaptureDevice.requestAccess(for: .video),
              DataScannerViewController.isAvailable
            else {
              home.message =
                "Use an iPhone with camera access enabled in Settings, or try the demo."
              return
            }
            scanner = true
          }
        } label: {
          Label("Scan QR Code", systemImage: "camera").font(.title3.bold()).frame(
            maxWidth: .infinity
          ).padding().foregroundStyle(.white).background(selection, in: Capsule())
        }.padding(.horizontal, 20).padding(.vertical, 10)
        Button {
          home.preview()
        } label: {
          Text("Try demo").underline().font(.title3).foregroundStyle(linkBlue)
        }
      }.disabled(home.busy).padding(.bottom, 24)
    }
  }

  func dashboard(_ state: Reading) -> some View {
    ScrollView {
      VStack(spacing: 16) {
        house("My Home")
        VStack(spacing: 12) {
          HStack(spacing: 0) {
            ForEach([false, true], id: \.self) { away in
              Button {
                home.change("preset", away ? "eco" : "none")
              } label: {
                Label(away ? "Away" : "Home", systemImage: away ? "figure.walk" : "house.fill")
                  .font(.title3.bold()).frame(maxWidth: .infinity).padding(.vertical, 14)
                  .foregroundStyle(state.eco == away ? .white : Color.primary)
                  .background { if state.eco == away { Capsule().fill(selection) } }
                  .accessibilityAddTraits(state.eco == away ? .isSelected : [])
              }
            }
          }.padding(2).background(frost, in: Capsule()).disabled(home.busy || !home.canControl)
          if state.eco {
            Text("Away uses Eco temperatures.").font(.footnote).foregroundStyle(.secondary)
          } else {
            Spacer().frame(height: 10)
          }
          row(
            false, state.name,
            state.mode == "off" ? "Off" : state.mode == "heat_cool" ? "Auto" : degrees(state.target)
          )
          if let target = state.openthermHotWaterTarget, state.waterRange != nil {
            row(true, "Hot Water", degrees(target))
          }
        }.padding(.horizontal, 16)
      }.padding(.bottom)
    }
  }

  func row(_ hot: Bool, _ name: String, _ value: String) -> some View {
    Button {
      water = hot
    } label: {
      HStack {
        Image(systemName: hot ? "drop" : "heat.waves").foregroundStyle(hot ? waterBlue : flame)
          .frame(
            width: 44, height: 44
          ).background((hot ? waterBlue : flame).opacity(0.13), in: Circle())
        Text(name)
        Spacer()
        Text(value)
        Image(systemName: "chevron.right").foregroundStyle(.secondary)
      }.font(.title3.bold()).foregroundStyle(ink).padding(14).winterPanel(
        RoundedRectangle(cornerRadius: 20))
    }
  }
}

struct Scanner: UIViewControllerRepresentable {
  let finish: (String?) -> Void
  class Coordinator: NSObject, DataScannerViewControllerDelegate {
    var finish: ((String?) -> Void)?
    init(_ finish: @escaping (String?) -> Void) { self.finish = finish }
    func dataScanner(
      _ scanner: DataScannerViewController, didAdd items: [RecognizedItem],
      allItems: [RecognizedItem]
    ) {
      if case .barcode(let item) = items.first, let code = item.payloadStringValue {
        scanner.stopScanning()
        finish?(code)
        finish = nil
      }
    }
    func dataScanner(
      _ scanner: DataScannerViewController,
      becameUnavailableWithError error: DataScannerViewController.ScanningUnavailable
    ) { finish?(nil) }
  }
  func makeCoordinator() -> Coordinator { Coordinator(finish) }
  func makeUIViewController(context: Context) -> UIViewController {
    let scanner = DataScannerViewController(
      recognizedDataTypes: [.barcode(symbologies: [.qr])], isHighlightingEnabled: true)
    scanner.delegate = context.coordinator
    scanner.title = "Scan QR Code"
    scanner.navigationItem.leftBarButtonItem = UIBarButtonItem(
      systemItem: .cancel, primaryAction: UIAction { _ in finish(nil) })
    let nav = UINavigationController(rootViewController: scanner)
    nav.navigationBar.tintColor = .white
    nav.overrideUserInterfaceStyle = .dark
    Task { @MainActor in
      do { try scanner.startScanning() } catch { finish(nil) }
    }
    return nav
  }
  func updateUIViewController(_ controller: UIViewController, context: Context) {}
}
