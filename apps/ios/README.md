# unfr0zen for iPhone · 0.1

Control a Nest Learning Thermostat from your iPhone over home Wi-Fi. This guide follows the setup tested on a third-generation Nest. Once paired, the phone talks directly to the thermostat. You can turn off the Mac and leave WireGuard unconfigured. Local control requires no port forwarding, SSH or MQTT broker.

[Prepare the Nest](#prepare-the-nest) · [Install with Xcode](#install-with-xcode) · [Pair your iPhone](#pair-your-iphone) · [Controls](#controls) · [Remote access](#remote-access) · [Troubleshooting](#troubleshooting)

## Prepare the Nest

If you’re reading on GitHub, open the repository on the branch that contains this guide. Choose **Code → Download ZIP** and unzip it on your Mac to get the iPhone project. If you also need to build the thermostat installer, use a Git checkout with the submodules described in [BUILDING.md](../../BUILDING.md).

If **Settings → unfr0zen → Pair iPhone** is already available on the Nest, skip to [Install with Xcode](#install-with-xcode). You only need to install thermostat software once.

1. Use a Mac installer built from a revision that includes **iPhone**. If your installer lacks this option, follow the [build instructions](../../BUILDING.md) in this checkout. Building the Mac installer and building the iPhone app are separate steps.
2. Follow the [USB installation guide](https://unfr0zen.com/install/). In the Mac app, choose **Set up → Features → iPhone**. Keep the customized settings screen enabled. For standalone control, iPhone is the only integration you need. The equivalent command-line option is `--iphone`, which requires the custom menu, so omit `--stock-nlclient`.
3. On **Review**, leave **Back up, then set up** selected. Click **Back up and set up**. Follow the front-panel prompt and keep USB connected until the installer confirms the Nest has rebooted. Keep the backup.
4. Reattach the display to its base. Check normal operation and connect the Nest to home Wi-Fi. A DHCP reservation on the router helps keep the Nest’s private IPv4 address stable.

## Install with Xcode

You need a Mac with Xcode 16 or later that supports the iOS version on your phone, an Apple Account, a USB data cable and an iPhone running iOS 17 or later. Use a physical iPhone for camera pairing.

Install Go 1.26.12 or later on the Mac (for example, `brew install go`). Xcode runs [WireGuard/build.sh](WireGuard/build.sh) to compile the embedded client for the selected device or simulator. The first build downloads the dependencies pinned in [go.mod](WireGuard/go.mod) and [go.sum](WireGuard/go.sum). No VPN extension, additional entitlement or thermostat update is required for an already paired phone.

1. From the repository root, run `open apps/ios/Unfr0zen.xcodeproj`. Alternatively, in Finder open **apps → ios → Unfr0zen.xcodeproj**.
2. In **Xcode → Settings → Apple Accounts**, sign in. For your own phone you can use your personal Apple Account.
3. Connect and unlock your iPhone. Approve **Trust This Computer** if prompted and let Xcode finish pairing. If requested, open **Settings → Privacy & Security → Developer Mode** on the phone, enable it, restart and confirm. The option may appear only after Xcode starts pairing.
4. Select the blue **Unfr0zen** project in the navigator, then **Targets → Unfr0zen → Signing & Capabilities**. Enable **Automatically manage signing**, choose your team (for example, **Personal Team**) and set a unique **Bundle Identifier**. Replace `yourname` in `com.yourname.unfr0zen` with your own identifier. Keep the same team and identifier for updates.
5. In the toolbar, select the **Unfr0zen** scheme and your iPhone by name as the run destination. Choose **Product → Run** (⌘R). If Xcode offers **Register**, select it. Xcode builds, signs, copies and launches the app on your phone.
6. When **Welcome** appears, click **Stop** in Xcode. Disconnect the cable and open **Unfr0zen** from the iPhone Home Screen. To install a newer build, open the updated project and run it again on the same device.

Apple’s guides cover [running on a physical device](https://developer.apple.com/documentation/xcode/running-your-app-on-simulated-or-physical-devices) and [enabling Developer Mode](https://developer.apple.com/documentation/xcode/enabling-developer-mode-on-a-device).

## Pair your iPhone

Join the same home Wi-Fi as the Nest. Open the app before generating the code so you have the full five minutes to scan it.

<p align="center">
  <img src="../../docs/assets/ios/pair.png" width="220" alt="Nest settings with Pair iPhone selected">
  <img src="../../docs/assets/ios/paired.png" width="220" alt="Nest confirming iPhone paired after the scan">
</p>

1. **On the Nest**, press the ring to open the menu. Turn to **Settings**, press to select it, then choose **unfr0zen → Pair iPhone**. The thermostat generates a single-use QR code on its own display. Keep the code private.
2. **On the iPhone**, tap **Scan QR Code** on the Welcome screen. Allow camera access and aim at the entire code, including its white border. Hold steady until the scanner closes. Allow **Local Network** access when prompted. Use the code under **Pair iPhone**, separate from the Matter setup code.
3. **Check both displays.** The Nest clears the code and shows **iPhone paired**. The app opens **My Home**. Tap the gear and check that **Paired with** shows **Thermostat** and **Connection** shows **Direct**.
4. **Check synchronization.** Open the room in the app. In Heat or Cool mode with Eco off, change the target by one step. Wait for the spinner to clear and check the Nest. Restore the original target on the Nest and watch the app refresh within a few seconds.

<p align="center">
  <img src="../../docs/assets/ios/welcome.png" width="196" alt="Welcome with Scan QR Code and Try demo buttons">
  <img src="../../docs/assets/ios/home.png" width="196" alt="My Home in demo mode with Home, Away, Downstairs and Hot Water">
</p>

The Nest images are from the Gen 3 firmware running under QEMU. The iPhone captures use sample data. Your room name and available controls may differ.

## Controls

<p align="center">
  <img src="../../docs/assets/ios/heating.png" width="196" alt="Amber heating dial set to 21 degrees with a current temperature of 19 degrees">
  <img src="../../docs/assets/ios/water.png" width="196" alt="Blue hot water dial with a 60 degree target and 42 degree reading">
</p>

The large number is the target. **Now** is the measured temperature. The dial responds immediately to taps or a drag. A spinner marks a pending change. The amber glow appears only when the Nest reports active heating. If a change fails, the app returns to the last confirmed reading and checks again.

- **Away** enables the Eco preset. **Home** clears it. Occupancy is a read-only motion reading. The app does not set occupancy or perform geofencing.
- Drag the dial handle or tap plus and minus. Room targets use 0.5 °C steps. The thermostat may round to its own scale. The app uses Celsius and Settings shows the thermostat's own unit.
- **Mode** requests Heat, Cool or Off. Equipment determines which changes work. Single-target adjustments are disabled in Auto, Off and Eco. Schedule and history are outside v0.1.
- **Hot Water** appears only for a live OpenTherm boiler with an adjustable domestic hot water target. Changes use whole degrees and reported limits, with the same 40–65 °C defaults as nestlocal.
- The app reads state every five seconds while active. Last readings remain visible offline. Writes wait up to seven seconds for reported state. After a timeout check the refreshed value before trying again.

## Remote access

**Remove any old TCP 8443 port forwarding rule on your router.** Updating the app cannot remove router rules. The app no longer looks up or connects to your home’s public IP address. Existing thermostat pairings stay in Keychain.

On Wi-Fi and cellular, the app first tries the private address from the thermostat QR code. **Direct** means iOS can reach that address, including through an already connected external VPN. If that works, there is nothing else to set up.

### Optional embedded WireGuard

1. Use a dedicated WireGuard peer with access to the thermostat’s private address. On [MikroTik Back To Home](https://manual.mikrotik.com/docs/network-management/cloud/back-to-home/), create a new share with home network access and export its WireGuard configuration. Use the actual WireGuard file or configuration QR, separate from a Back To Home invite or Nest pairing QR. Keep private keys and QR codes out of screenshots and messages.
2. Open **Settings → Remote access → WireGuard** in unfr0zen. Choose **Import configuration file** or **Scan WireGuard QR code**. A valid import enables automatic fallback and replaces any previous profile. The app stores the profile with the pairing in this iPhone’s Keychain.
3. Tap **Test WireGuard** to read the thermostat over the tunnel, even at home. This leaves the normal connection selection unchanged. Test again away from home with Wi-Fi off. **Connection** shows **WireGuard** when fallback is in use. If the test fails, check peer permissions, the endpoint, the private address and the router firewall.
4. Choose **Remove configuration** to return to direct connections only. Revoke the peer on the router as well. **Forget thermostat** removes both credentials from the phone.

Use a standard single-peer configuration with an IPv4 interface address, private key, peer public key, UDP endpoint and `AllowedIPs` covering the paired address. An optional preshared key and MTU are supported. The client ignores DNS, ListenPort and PersistentKeepalive settings. It scopes the tunnel to the paired host and only requests its HTTPS state API on TCP 8443. Restrict peer access on the router too. Use only a network configuration permitted by your device administrator.

Only a connectivity failure during a read triggers fallback. The app keeps the working route for polls and writes, tries direct again on foregrounding or a network change, and never retries a write on the other route. Both paths check the original certificate pin and bearer credential. The embedded client uses iOS networking without selecting, replacing or disabling a system VPN. Network policies can still prevent the connection.

## Troubleshooting

| What you see                   | What to check                                                                                                                                                                                                       |
| ------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Xcode cannot sign the app      | Check your Apple Account, team and unique bundle identifier. Unlock the phone and select it as the destination. If a development build expires, run it again from Xcode.                                            |
| No **Pair iPhone** on the Nest | Check that the installer includes **iPhone**, the feature was enabled and the custom settings menu is installed.                                                                                                    |
| No **Scan QR Code** in the app | Tap the gear and choose **Exit demo** or **Forget thermostat** if the phone is still connected to a simulator, bridge or another Nest.                                                                              |
| The scanner does not open      | Use a real iPhone. Check the app’s Camera permission in iOS Settings.                                                                                                                                               |
| The code disappeared           | It expires after five minutes. Back, Cancel and a change of the Nest’s Wi-Fi address also end pairing. Reopen **Pair iPhone** for a fresh code.                                                                     |
| The phone cannot connect       | Allow Local Network access in iOS Settings. Check that the devices can reach each other on home Wi-Fi. Guest networks may isolate clients. If the Nest’s address changed, forget the old connection and pair again. |
| A second phone needs access    | One phone can pair at a time. Choose **Pair iPhone → Replace iPhone** on the Nest. The previous phone keeps access until the new pairing succeeds.                                                                  |

## Try the app without a thermostat

Choose an iOS 17 or newer simulator in Xcode and run the [Unfr0zen project](Unfr0zen.xcodeproj). Tap **Try demo** for sample data. Raise the target above the room temperature to simulate heating. Tap the gear and **Exit demo** to return to setup. Demo changes stay in memory.

The app follows the iPhone’s light or dark appearance. See the [controls](designs/winter-controls.png) and [setup](designs/winter-setup.png) design boards.

## Virtual Nest 3

For a live phone test without a thermostat, run `apps/ios/simulator.sh` from the repository root on macOS with Rust and OpenSSL. Leave that terminal running. If automatic network selection picks the wrong adapter, pass the Mac’s private Wi-Fi IPv4 as the first argument. The simulator feature is excluded from normal firmware builds.

1. Open [the virtual display](http://127.0.0.1:8075) on the Mac. The display is loopback-only. The phone API listens on the selected private address on TCP 8443. Allow incoming connections on the Mac if prompted. Keep both devices on the same trusted Wi-Fi without client isolation. Leave WireGuard unconfigured and do not forward ports for this test.
2. On the iPhone, use **Scan QR Code** in the app and allow camera and local network access. The display refreshes an unused code after 295 seconds. A successful scan replaces the QR with a temperature dial. Only one phone can pair at a time.
3. Change the target on either side. The display refreshes every second and the phone every five seconds while active. Set **Away · Eco** to use 16 °C for heat or 26 °C for cool. **Home** resumes the regular target. The room moves toward the active target or 18 °C ambient in 0.5 °C steps every eight seconds. Hot water moves by 1 °C per step. These accelerated readings are synthetic.
4. Click **Disconnect**, wait for the offline indicator on the phone and change the target on the Mac. **Reconnect** brings the HTTPS listener back with the same identity. The phone should catch up without another scan.
5. Stop a foreground run with Ctrl-C. The private key, pairing hash and last saved buckets stay in the ignored `.work/nest-simulator` directory. If changing phones or LAN addresses, use **Forget phone** on the display and **Forget thermostat** on the phone before scanning again. Use separate app bundle IDs for virtual and physical devices.

The simulator runs the Rust mobile API and thermostat commands with simulated sensor inputs and device acknowledgements. It requires no firmware dump, broker or cloud service. It does not emulate the Nest boot process, native firmware UI, sleep hardware or a physical boiler.

Run `cargo test --locked -p nestlocal --features simulator` to include the simulator checks.

## Optional terminal provisioning

On your Mac with Python 3.11+, OpenSSL and SSH access to the thermostat, run these commands from the repository root. Replace the example IP with your thermostat's LAN address.

```sh
cd apps/ios
python3 -m venv .venv
source .venv/bin/activate
python -m pip install segno
python provision.py 192.168.1.42
```

The helper creates a unique TLS certificate, transfers the credentials over SSH to `/media/data/nestlocal-mobile`, restarts nestlocal and shows the QR in the Mac terminal. Verify the SSH host identity. Run the iOS app on a physical phone using your signing team and scan the code on home Wi-Fi within five minutes of service start. Use the provisioning QR, not the Matter QR. Each installation accepts one phone. With an existing bridge pairing, forget the bridge in Settings before scanning the direct code.

To replace a phone or recover after losing the QR, rerun the helper with `--replace`. This revokes the existing credential and rotates the certificate. To disable direct service, remove the router rule, move the provisioning directory out of the way on the unit and restart nestlocal. Keep the key and QR private.

## Alternative MQTT bridge

For older firmware, use one local HTTPS bridge per thermostat. It translates phone requests to the existing [nestlocal MQTT topics](../../docs/protocols/index.html#mqtt-state). The bridge runs on a computer that stays on. It displays the QR in its terminal. The thermostat's built-in QR is for Matter and cannot pair this app.

1. Enable MQTT on the thermostat using the [integration guide](../../docs/integrations/index.html#mqtt). Check that the broker receives `nestlocal/<serial>/state` and `nestlocal/<serial>/availability`.
2. On the bridge computer, install Python 3.11 or newer and OpenSSL. Run the following from the repository root, replacing the example address with the computer's private IPv4 address and SERIAL with the thermostat serial. Reserve the computer's address in DHCP so the saved connection keeps working.

   ```sh
   cd apps/ios
   python3 -m venv .venv
   source .venv/bin/activate
   python -m pip install -r bridge/requirements.txt
   python bridge/server.py --host 192.168.1.20 --serial SERIAL --pair
   ```

   The app displays **Nest Thermostat** by default. Add `--name Downstairs` to use a custom name.

   The default broker is on this computer at 127.0.0.1 port 1883. For a remote broker use `--broker broker.example.org --tls` with a trusted certificate. TLS defaults to port 8883. Set `MQTT_USER` and `MQTT_PASSWORD` in the environment if required. Grant read access to state, availability, opentherm/state and opentherm/availability under the device prefix, and publish access to set/target, set/mode, set/preset and set/opentherm_hot_water_target. Leave forwarding off for local-only control.

3. In Xcode, select your signing team and a unique bundle ID if needed. Run on a physical iPhone on the same network. Tap **Scan QR Code**, allow camera and local network access and scan the terminal code within five minutes. Use a VisionKit-compatible iPhone. The simulator supports demo mode.
4. Keep the bridge running. On subsequent starts omit `--pair`. Restart with `--pair` for another single-use code. After a bridge address or certificate change, forget the connection and pair again.

The QR carries a certificate fingerprint and a random one-time secret. The phone pins that certificate, exchanges the secret for a bearer token and stores the token in Keychain. Keep the QR private. The bridge keeps its TLS key, certificate and token hashes under `~/.unfr0zen-ios/<serial>/`. **Forget thermostat** removes the local phone credential. To revoke access for all phones, remove the bridge's **phones** file in that directory.

## HTTPS API and tests

All routes use HTTPS on port 8443 and an Authorization bearer header. POST `/api/v1/pair` accepts the QR secret and returns a token. GET `/api/v1/state` returns the filtered MQTT fields and configured room name. PUT to the same route takes one string command, for example `{"target":"21.5"}`, and returns confirmed state. An offline device returns HTTP 503 and an unconfirmed change returns 409.

Run `python -m unittest discover -s bridge` in the activated environment. The tests use an in-memory MQTT double and a temporary credential directory.

On macOS with Go and Xcode installed, run `sh apps/ios/Tests/run.sh` from the repository root. This tests a disposable pair of WireGuard peers with pinned HTTPS, profile parsing, routing, reconnection and temperature writes. Run `cargo test --locked -p nestlocal` for the device-side checks.
