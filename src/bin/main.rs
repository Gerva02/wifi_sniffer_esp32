#![no_std]
#![no_main]
#![deny(
    clippy::mem_forget,
    reason = "mem::forget is generally not safe to do with esp_hal types, especially those \
    holding buffers for the duration of a data transfer."
)]
#![deny(clippy::large_stack_frames)]

use alloc::string::String;
use ble_sniffer_esp32::ble;
use bt_hci::controller::ExternalController;
use defmt::{Debug2Format, Str, dbg, debug, error, info, warn};
use embassy_executor::{SendSpawner, Spawner};
use embassy_net::driver::TxToken;
use embassy_net::tcp::{ConnectError, TcpSocket};
use embassy_net::{IpEndpoint, Runner, Stack};
use embassy_time::{Duration, Timer, with_timeout};
use esp_hal::clock::CpuClock;
use esp_hal::gpio::{Level, Output, OutputConfig};
use esp_hal::time::Instant;
use esp_hal::timer::timg::TimerGroup;
use esp_println as _;
use esp_radio::ble::controller::BleConnector;
use esp_radio::wifi::{ConnectionError, Interface, Ssid, WifiController};
use esp_rtos::embassy::Executor;
use rust_mqtt::buffer::AllocBuffer;
use rust_mqtt::client::Client;
use rust_mqtt::client::options::{ConnectOptions, PublicationOptions, TopicReference};
use rust_mqtt::config::SessionExpiryInterval;
use rust_mqtt::types::{MqttString, TopicName};
use smoltcp;
use smoltcp::iface::{SocketSet, SocketStorage};
use smoltcp::socket::tcp;
use smoltcp::socket::udp::PacketMetadata;
use static_cell::StaticCell;

#[panic_handler]
fn panic(panic_info: &core::panic::PanicInfo) -> ! {
    error!("{}", panic_info);
    loop {}
}

extern crate alloc;

// This creates a default app-descriptor required by the esp-idf bootloader.
esp_bootloader_esp_idf::esp_app_desc!();

//rust-analyzer afferma che la variabile non è definita: ignorare, da fornire in sede di compilazione tramite riga di comando, almeno per ora.
const SSID: &'static str = env!("SSID");
const PSSWD: &'static str = env!("PASSWORD");
const BROKER_IP: &'static str = "172.16.78.100";
const BROKER_PORT: &'static str = "1883";
const HELLO_WORLD_U8: &'static [u8] = "Hello, World!".as_bytes();

/// Total number of WiFi connection attempts before giving up.
const WIFI_MAX_ATTEMPTS: u32 = 3;
/// Pause between two WiFi connection attempts.
const WIFI_RETRY_DELAY: Duration = Duration::from_secs(3);

/// The on-board RGB LED of the Arduino Nano ESP32 (red = GPIO46, green = GPIO0, blue = GPIO45).
///
/// The LED is common-anode, i.e. **active low**: driving a pin LOW turns that colour ON,
/// driving it HIGH turns it OFF.
struct StatusLed<'d> {
    red: Output<'d>,
    green: Output<'d>,
    blue: Output<'d>,
}

impl StatusLed<'_> {
    /// Turns each colour channel on (`true`) or off (`false`).
    fn set(&mut self, red: bool, green: bool, blue: bool) {
        // Active low: "on" means driving the pin low.
        self.red.set_level(Level::from(!red));
        self.green.set_level(Level::from(!green));
        self.blue.set_level(Level::from(!blue));
    }

    /// Unrecoverable error: turn the LED red and halt forever.
    fn fatal(&mut self) -> ! {
        self.set(true, false, false);
        loop {}
    }
}

#[allow(
    clippy::large_stack_frames,
    reason = "it's not unusual to allocate larger buffers etc. in main"
)]
#[esp_rtos::main]
async fn main(spawner: Spawner) -> ! {
    // generator version: 2.0.0
    // generator parameters: -o esp32s3 -o unstable-hal -o alloc -o embassy -o wifi -o ble-trouble -o defmt -o vscode

    info!("Main started.");

    let hal_config = esp_hal::Config::default().with_cpu_clock(CpuClock::max());
    let peripherals = esp_hal::init(hal_config);

    // Pins start HIGH, i.e. with the LED off (see `StatusLed`).
    let mut led = StatusLed {
        red: Output::new(peripherals.GPIO46, Level::High, OutputConfig::default()),
        green: Output::new(peripherals.GPIO0, Level::High, OutputConfig::default()),
        blue: Output::new(peripherals.GPIO45, Level::High, OutputConfig::default()),
    };

    // Blue while initializing.
    led.set(false, false, true);

    info!("Peripherals configured.");

    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: 73744);
    // COEX needs more RAM - so we've added some more
    esp_alloc::heap_allocator!(size: 64 * 1024);

    let timg0 = TimerGroup::new(peripherals.TIMG0);
    esp_rtos::start(timg0.timer0, peripherals.FROM_CPU_INTR0);

    info!("Embassy initialized!");

    let mut wifi_controller =
        match esp_radio::wifi::WifiController::new(peripherals.WIFI, Default::default()) {
            Ok(contr) => {
                info!("Wifi controller initialized.");
                contr
            }
            Err(e) => {
                error!("Error while initializing wifi controller: {:?}", e);
                led.fatal();
            }
        };

    let wifi_interface = esp_radio::wifi::Interface::station();

    let wifi_config = embassy_net::Config::dhcpv4(Default::default());
    static WIFI_RES: StaticCell<embassy_net::StackResources<3>> = StaticCell::new();
    let (wifi_stack, wifi_runner) = embassy_net::new(
        wifi_interface,
        wifi_config,
        WIFI_RES.init(embassy_net::StackResources::new()),
        Default::default(),
    );

    let transport = match BleConnector::new(peripherals.BT, Default::default()) {
        Ok(trs) => {
            info!("BLE connector ok.");
            trs
        }
        Err(e) => {
            error!("Error while initializing BLE connector: {:?}", e);
            led.fatal();
        }
    };
    let ble_controller = ExternalController::<_, 1>::new(transport);

    match run_wifi(wifi_runner) {
        Ok(token) => {
            spawner.spawn(token);
            info!("WiFi initialized correctly.")
        }
        Err(e) => {
            error!("Error while initilizing WiFi: {:?}", e);
            led.fatal();
        }
    }

    let Ok(ssid) = SSID.try_into() else {
        error!("Invalid WiFi SSID.");
        led.fatal();
    };
    let Ok(password) = PSSWD.try_into() else {
        error!("Invalid WiFi password.");
        led.fatal();
    };
    let station_config = esp_radio::wifi::sta::StationConfig::default()
        .with_ssid(ssid)
        .with_authentication(esp_radio::wifi::AuthenticationMethodConfig::Wpa2Personal(
            password,
        ));
    if let Err(e) = wifi_controller.set_config(&esp_radio::wifi::Config::Station(station_config)) {
        error!("Error while configuring WiFi controller: {:?}", e);
        led.fatal();
    }
    info!("Controller set up correctly.");

    // `wifi_controller` is kept alive in main's scope (which never ends) so the
    // connection stays up.
    match connect_wifi(&mut wifi_controller).await {
        Ok(()) => info!("WiFi connected."),
        Err(e) => {
            error!(
                "Giving up on WiFi after {} attempts, last error: {:?}",
                WIFI_MAX_ATTEMPTS, e
            );
            led.fatal();
        }
    }

    match with_timeout(Duration::from_secs(30), wifi_stack.wait_config_up()).await {
        Ok(_) => {
            info!("WiFi stack cofigured correctly.")
        }
        Err(_) => {
            error!("Timed out while waiting for WiFi stack config.");
            led.fatal();
        }
    }
    match wifi_stack.config_v4() {
        Some(config) => {
            info!("IP address: {:?}", config.address)
        }
        None => {
            error!("Unable to acquire an IP address.");
            led.fatal();
        }
    }

    //inizializzazione buffer rx e tx.
    let mut rx_buffer: [u8; 32] = [0; 32];
    let mut tx_buffer: [u8; 128] = [0; 128];

    //creazione socket tcp.
    let mut tcp_socket =
        embassy_net::tcp::TcpSocket::new(wifi_stack, &mut rx_buffer, &mut tx_buffer);

    let broker_endpoint = embassy_net::IpEndpoint {
        addr: {
            match BROKER_IP.parse() {
                Ok(adr) => embassy_net::IpAddress::Ipv4(adr),
                Err(e) => {
                    error!("Error while parsing broker's IP: {:?}", e);
                    led.fatal();
                }
            }
        },
        port: {
            match BROKER_PORT.parse() {
                Ok(prt) => prt,
                Err(_) => {
                    error!("Error while parsing broker's port.");
                    led.fatal();
                }
            }
        },
    };

    match tcp_socket.connect(broker_endpoint).await {
        Ok(_) => {
            info!("TCP socket connected successfully to broker.")
        }
        Err(e) => {
            error!("Error while connecting TCP socket to broker: {:?}", e);
            led.fatal();
        }
    };

    let mut mqtt_buff: AllocBuffer = AllocBuffer;
    let mut mqtt_client: Client<'_, '_, TcpSocket, AllocBuffer, 1, 32, 32, 1, 1, 8, 8> =
        Client::new(&mut mqtt_buff);

    let mqtt_connect_options = ConnectOptions::new()
        .clean_start()
        .session_expiry_interval(SessionExpiryInterval::NeverEnd);

    match mqtt_client
        .connect(
            tcp_socket,
            &mqtt_connect_options,
            Some(MqttString::from_str("rust-mqtt-demo").unwrap()),
        )
        .await
    {
        Ok(_) => {
            info!("MQTT client connected successfully.")
        }
        Err(_) => {
            error!("Error while connecting MQTT client.");
            led.fatal();
        }
    };

    //TODO: error handling. Per ora evito, la stringa è hard-coded.
    let topic = MqttString::from_str("sensors/raw/sensor1").unwrap();
    let topic_reference = TopicReference::Name(TopicName::new(topic).unwrap());

    // Green: everything is up and running.
    led.set(false, true, false);
    info!("Initialization complete! Starting BT stack...");

    if let Err(e) = ble::run(ble_controller, mqtt_client).await {
        error!("BLE stack stopped with an error: {:?}", Debug2Format(&e));
        led.fatal();
    }

    loop {
        //info!("Hello world!");
        Timer::after(Duration::from_secs(5)).await;
    }

    // for inspiration have a look at the examples at https://github.com/esp-rs/esp-hal/tree/esp-hal-v1.2.2/examples
}

#[embassy_executor::task]
async fn run_wifi(mut runner: Runner<'static, Interface>) {
    runner.run().await;
}

/// Tries to connect to the configured WiFi network up to `WIFI_MAX_ATTEMPTS` times,
/// waiting `WIFI_RETRY_DELAY` between attempts. Returns the last error if all attempts fail.
async fn connect_wifi(controller: &mut WifiController<'_>) -> Result<(), ConnectionError> {
    let mut attempt = 1;
    loop {
        match controller.connect_async().await {
            Ok(_) => return Ok(()),
            Err(e) if attempt < WIFI_MAX_ATTEMPTS => {
                warn!(
                    "WiFi connection attempt {}/{} failed: {:?}. Retrying in {} s...",
                    attempt,
                    WIFI_MAX_ATTEMPTS,
                    e,
                    WIFI_RETRY_DELAY.as_secs()
                );
                attempt += 1;
                Timer::after(WIFI_RETRY_DELAY).await;
            }
            Err(e) => return Err(e),
        }
    }
}
