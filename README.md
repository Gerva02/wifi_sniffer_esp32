# wifi_sniffer_esp32

WiFi version of `ble_sniffer_esp32` for the Arduino Nano ESP32 (ESP32-S3).
It connects to WiFi, connects to the MQTT broker, then puts the radio in
promiscuous mode and publishes, for every WiFi Probe Request it hears, the same
7-byte payload as the BLE sniffer: MAC (6 bytes) + RSSI (i8).

See `CHANGES.md` for exactly what differs from the BLE code.

## Build and flash

Four values are set at build time. `SENSOR_ID` must be different on every
sensor. `BROKER_IP` is the address of the machine running the MQTT broker, on the
same network the board joins (`BROKER_PORT` is optional, default 1883):

```powershell
# PowerShell
$env:SSID="..."; $env:PASSWORD="..."; $env:SENSOR_ID="sensor1"; $env:BROKER_IP="10.31.81.x"
cargo run --release
```
```bash
# bash
SSID=... PASSWORD=... SENSOR_ID=sensor1 BROKER_IP=10.31.81.x cargo run --release
```

The sensor publishes to `sensors/<SENSOR_ID>` with MQTT client ID
`wifi-sniffer-<SENSOR_ID>`. Changing `SENSOR_ID` triggers a rebuild (checked:
building with `sensor1` then `sensor4` put `sensors/sensor4` in the binary).

## Status

- Compiles (`cargo +esp build --release`, Espressif Rust 1.97.0.0, esp-radio
  1.0.0-beta.1) with no warnings from the new code. The unused-import warnings
  in `main.rs` were already in the BLE version.
- **Not run on hardware.** Nothing here has been flashed; whether frames
  actually arrive, and at what rate, is untested.

## Which WiFi channel it listens on

A WiFi radio hears one channel at a time. To publish to MQTT the ESP32 has to
stay connected to the access point, and while connected it is locked to that
access point's channel. So the sniffing channel cannot be chosen separately at
flash time; it is whatever channel the router uses (printed in the log at
start-up). To pick a channel, set it on the router. Phones doing an active scan
send probe requests on each channel in turn, so a single channel still sees them.

If the broker cannot be reached, the board now logs an error after 10 s and the
LED turns red, instead of hanging after "IP address: ...".
