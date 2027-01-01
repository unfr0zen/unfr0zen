# unfr0zen for iPhone · 0.1

Open [Unfr0zen.xcodeproj](Unfr0zen.xcodeproj) in Xcode and run the Unfr0zen scheme on an iOS 17 or newer simulator. Tap **Try demo** for sample data. Tap the gear and **Exit demo** to return to setup. Demo changes stay in memory and never reach a thermostat.

The [controls](designs/winter-controls.png) and [setup](designs/winter-setup.png) boards show the winter theme. The app follows iOS appearance and switches between the daytime and moonlit WinterHouse illustrations automatically. The flame and amber glow appear only when the connected thermostat reports `action` as `heating`. Earlier APIs without this field keep the dial neutral. In demo mode, raise the target above the room temperature to simulate heating.

Room and hot water targets update as you tap. After a 220 ms pause, the app sends the latest selection and shows a small spinner until the thermostat responds. If a change fails, the app restores the last confirmed reading and checks the thermostat again.

## Virtual Nest 3

For a live phone test without a thermostat, run `apps/ios/simulator.sh` from the repository root on macOS with Rust and OpenSSL. Leave that terminal running. If automatic network selection picks the wrong adapter, pass the Mac’s private Wi-Fi IPv4 as the first argument. The simulator feature is excluded from normal firmware builds.

1. Open [the virtual display](http://127.0.0.1:8075) on the Mac. The display is loopback-only. The phone API listens on the selected private address on TCP 8443. Allow incoming connections on the Mac if prompted. Keep both devices on the same trusted Wi-Fi without client isolation. Leave cellular access off and do not forward ports for this test.
2. On the iPhone, use **Scan QR Code** in the app and allow camera and local network access. The display refreshes an unused code after 295 seconds. A successful scan replaces the QR with a temperature dial. Only one phone can pair at a time.
3. Change the target on either side. The display refreshes every second and the phone every five seconds while active. Set **Away · Eco** to use 16 °C for heat or 26 °C for cool. **Home** resumes the regular target. The room moves toward the active target or 18 °C ambient in 0.5 °C steps every eight seconds. Hot water moves by 1 °C per step. These accelerated readings are synthetic.
4. Click **Disconnect**, wait for the offline indicator on the phone and change the target on the Mac. **Reconnect** brings the HTTPS listener back with the same identity. The phone should catch up without another scan.
5. Stop a foreground run with Ctrl-C. The private key, pairing hash and last saved buckets stay in the ignored `.work/nest-simulator` directory. If changing phones or LAN addresses, use **Forget phone** on the display and **Forget thermostat** on the phone before scanning again. Use separate app bundle IDs for virtual and physical devices.

The simulator runs the Rust mobile API and thermostat commands with simulated sensor inputs and device acknowledgements. It requires no firmware dump, broker or cloud service. It does not emulate the Nest boot process, native firmware UI, sleep hardware or a physical boiler.

Run `cargo test --locked -p nestlocal --features simulator` to include the simulator checks.

## Direct thermostat connection

Install the firmware and the iOS app from this checkout once. Older installations lack the on-screen pairing flow. See [BUILDING.md](../../BUILDING.md) to build the installer.

1. In the installer, select **Set up → Features → iPhone** or pass `--iphone`. This installs nestlocal even without other integrations. The new screen also works when another integration installed this version of nestlocal. Leave `--stock-nlclient` off so the thermostat has the unfr0zen menu.
2. Connect both devices to the same home Wi-Fi. The Nest needs a private IPv4 address. A DHCP reservation keeps the saved address stable.
3. On the Nest, select **Settings → unfr0zen → Pair iPhone**. In the iPhone app, tap **Scan QR Code**, allow camera and local network access and scan the thermostat display. If the app is already connected to a simulator or bridge, forget that connection in Settings first.
4. The thermostat shows **iPhone paired** and clears the code. Pairing and local control need no computer, SSH, MQTT broker or port forwarding.

The code is valid once for five minutes. Back, Cancel and Wi-Fi address changes close the window. Reopen the screen for a fresh code. Keep the code private. One phone can be paired at a time. Select **Replace iPhone** to get a new code. The previous phone retains access until the new pairing succeeds.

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

## Cellular access requires port forwarding

Local access works without forwarding. For 4G/5G, open **Settings → Remote access → Port forwarding instructions** on home Wi-Fi.

1. Reserve the address shown. Forward **external TCP 8443** to **TCP 8443** at that address. Direct installations use the Nest address. Older bridge pairings use the computer's address. Do this only after pairing. This exposes the HTTPS listener to the internet. Keep SSH, MQTT and the thermostat's internal services private.
2. Enable cellular access. The app first authenticates the local endpoint with the QR certificate pin. On successful local reads it checks the home's outgoing IPv4 via [ipify](https://www.ipify.org/) on activation, on network changes and every 15 minutes while open. The lookup sends no thermostat credentials. A VPN or proxy can change the result. Check the displayed IP against your router's public IPv4. Carrier-grade NAT may require a public IPv4 from your provider. Double NAT requires forwarding at both routers.
3. Disable Wi-Fi and check the connection under Settings. The app uses the cached IPv4 from Keychain and the same certificate pin for cellular reads and writes. Other Wi-Fi networks try the paired LAN address only. The app never retries a write against another address.
4. If the public IP changes while away, open the app on home Wi-Fi to refresh it. An unsuccessful lookup keeps the previous address. Disabling cellular access clears the app cache. **Remove the router rule separately** to stop incoming connections.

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

## Controls

- **Away** enables the Eco preset. **Home** clears it. Occupancy is a read-only motion reading. The app does not set occupancy or perform geofencing.
- Drag the dial handle or tap plus and minus. Room targets use 0.5 °C steps. The thermostat may round to its own scale. The app uses Celsius and Settings shows the thermostat's own unit.
- **Mode** requests Heat, Cool or Off. Equipment determines which changes work. Single-target adjustments are disabled in Auto, Off and Eco. Schedule and history are outside v0.1.
- **Hot Water** appears only for a live OpenTherm boiler with an adjustable domestic hot water target. Changes use whole degrees and reported limits, with the same 40–65 °C defaults as nestlocal.
- The app reads state every five seconds while active. Last readings remain visible offline. Writes wait up to seven seconds for reported state. After a timeout check the refreshed value before trying again.

## HTTPS API and tests

All routes use HTTPS on port 8443 and an Authorization bearer header. POST `/api/v1/pair` accepts the QR secret and returns a token. GET `/api/v1/state` returns the filtered MQTT fields and configured room name. PUT to the same route takes one string command, for example `{"target":"21.5"}`, and returns confirmed state. An offline device returns HTTP 503 and an unconfirmed change returns 409.

Run `python -m unittest discover -s bridge` in the activated environment. The tests use an in-memory MQTT double and a temporary credential directory.

On macOS, run the route and connection-format checks from `apps/ios` with `swiftc Thermostat/Connection.swift Thermostat/Routing.swift Tests/RoutingTests.swift -o /tmp/unfr0zen-routing && /tmp/unfr0zen-routing`. Run `cargo test --locked -p nestlocal` from the repository root for the device-side checks.

To test rapid temperature changes with delayed responses, run `swiftc Thermostat/Connection.swift Thermostat/Routing.swift Thermostat/Model.swift Tests/TemperatureTests.swift -o /tmp/unfr0zen-temperature && /tmp/unfr0zen-temperature` from `apps/ios`.
