# What changed from the BLE sniffer

This folder started as an exact copy of `ble_sniffer_esp32-experimental`
(`flash.bin` left out, it is a build output). The git history shows it too:
the first commit is the untouched BLE copy, the second commit holds every change
below. `git show HEAD` (or `changes.diff` next to this file) lists them line by line.

## Files untouched

`.cargo/config.toml`, `.cargo/esp-config.toml`, `.clippy.toml`, `.gitignore`,
`build.rs`, `rust-toolchain.toml`.

## Files modified

### `Cargo.toml`
- Package and binary renamed `ble_sniffer_esp32` -> `wifi_sniffer_esp32`.
- Removed `bt-hci` and `trouble-host` (the BLE host stack).
- `esp-radio` features: removed `ble` and `coex` (no Bluetooth any more),
  added `sniffer` (this is what exposes promiscuous mode).

### `Cargo.lock`
- Not edited by hand. Cargo dropped the packages that only BLE needed
  (`trouble-host`, `uuid`, `wasm-bindgen`, ...). No version of any remaining
  package changed.

### `src/lib.rs`
- `pub mod ble;` -> `pub mod wifi_sniff;`

### `src/bin/main.rs` (setup code: WiFi connect, TCP, MQTT kept as they were)
1. Imports: BLE imports removed, `PowerSaveMode` added.
2. `HELLO_WORLD_U8` (unused) removed. Added **flash-time sensor name**:
   `SENSOR_ID = env!("SENSOR_ID")`, read at build time exactly like `SSID` and
   `PASSWORD`. From it: topic `sensors/<SENSOR_ID>` and MQTT client ID
   `wifi-sniffer-<SENSOR_ID>`.
3. `BleConnector` / `ExternalController` creation removed.
4. MQTT client ID `"rust-mqtt-demo"` -> `MQTT_CLIENT_ID`. With the old fixed ID,
   a second sensor connecting makes the broker disconnect the first one.
5. Removed the unused `sensors/raw/sensor1` topic lines (the BLE code actually
   published to `sensors/sensor1`, hard-coded in `ble.rs`).
6. Added: power saving forced off (`PowerSaveMode::None`, already esp-radio's
   default) so the radio does not sleep between beacons, and a log line with the
   channel being sniffed.
7. `ble::run(ble_controller, mqtt_client)` -> `wifi_sniff::run(sniffer, mqtt_client, MQTT_TOPIC)`.

### `src/ble.rs` -> replaced by `src/wifi_sniff.rs`
Same structure as before: a receive handler pushes into a queue, an async
publisher sends each item to MQTT. What is different and why:

| BLE (`ble.rs`) | WiFi (`wifi_sniff.rs`) | Why |
|---|---|---|
| GATT server, advertising, scanner setup | `sniffer.set_promiscuous_mode(true)` | WiFi has no scan session; the radio just hands over every frame it hears |
| `Printer::on_adv_reports(&self, ...)` | `fn on_frame(pkt)` | esp-radio takes a plain `fn`, not an object, so it cannot carry `&self` |
| queue is a local `Channel<NoopRawMutex>` | queue is a `static Channel<CriticalSectionRawMutex>` | a plain `fn` can only reach a `static`; the callback runs in the WiFi driver's task, not our executor, so the lock must be a real one |
| MAC from `report.addr`, reversed | MAC = bytes 10..16 of the 802.11 header ("Address 2", the transmitter) | 802.11 headers are already in AA:BB:... order; HCI was not |
| every advertising report | only Probe Requests (first header byte `0x40`); data frames phone->AP optional via `CAPTURE_DATA_FRAMES` | probe requests are what every phone sends while looking for networks, the closest thing to a BLE advertisement |
| `warn!` on every dropped report inside the handler | counter, logged from the publisher | logging inside the radio callback would slow the driver |
| `uptime_secs` collected, never sent | not collected | payload never carried it |

**Payload is unchanged:** 7 bytes, MAC (6) + RSSI (i8). `aggregator.py` with
`struct.unpack("<6sb", ...)` reads it as is.

## Second change (after the first hardware test)

The board stopped after `IP address: 10.31.81.223/24`: the broker address was
hard-coded to `172.16.78.100` (from the BLE version), which is not on that
network, and the TCP connect had no timeout, so it waited forever.

`src/bin/main.rs`:
- `BROKER_IP` is now read at build time (`env!("BROKER_IP")`, required) and
  `BROKER_PORT` optionally (`option_env!`, default `"1883"`).
- TCP connect and MQTT CONNECT are wrapped in `with_timeout(10 s)`; on timeout
  the log says which address it tried and the LED goes red.
- A `Connecting to broker ...` log line before the connect.
