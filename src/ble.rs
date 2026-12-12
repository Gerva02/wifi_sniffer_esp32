use core::fmt::Write;

use defmt::{info, warn};

use bt_hci::cmd::le::LeSetScanParams;
use bt_hci::controller::ControllerCmdSync;
use embassy_futures::select::{Either3, select3};
use embassy_net::tcp::TcpSocket;
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::channel::{Channel, Sender};
use embassy_time::{Duration, Instant, Timer};
use heapless::{String, Vec};
use rust_mqtt::{
    buffer::AllocBuffer,
    client::{
        Client,
        options::{PublicationOptions, TopicReference},
    },
    types::{MqttString, TopicName},
};
use trouble_host::prelude::*;

// GATT Server definition
#[gatt_server]
struct Server {
    sensor_service: SensorService,
}

/// Battery service
#[gatt_service(uuid = "a9c81b72-0f7a-4c59-b0a8-425e3bcf0a0e")]
struct SensorService {
    #[characteristic(uuid = "13c0ef83-09bd-4767-97cb-ee46224ae6db", read, notify)]
    sensor_data: u8,

    #[characteristic(uuid = "c79b2ca7-f39d-4060-8168-816fa26737b7", write, read)]
    sensor_settings: bool,
}

const CONNECTIONS_MAX: usize = 1;
const L2CAP_CHANNELS_MAX: usize = 1;
const SEARCH_TARGET: &str = "Arduino_ESP32_1";

/// Capacity of the queue between the BLE event handler and the MQTT publisher.
const QUEUE_LEN: usize = 128;
const MQTT_TOPIC: &str = "sensors/sensor1";

pub async fn run<C>(
    controller: C,
    mut mqtt_client: Client<'_, '_, TcpSocket<'_>, AllocBuffer, 1, 32, 32, 1, 1, 8, 8>,
) -> Result<(), BleHostError<C::Error>>
where
    C: Controller + ControllerCmdSync<LeSetScanParams>,
{
    let address: Address = Address::new(AddrKind::PUBLIC, BdAddr([1, 1, 1, 1, 1, 1]));

    info!("Our address = {:?}", address.to_bytes());

    let mut resources: HostResources<C, DefaultPacketPool, CONNECTIONS_MAX, L2CAP_CHANNELS_MAX> =
        HostResources::new();
    let stack = trouble_host::new(controller, &mut resources)
        .set_random_address(address)
        .build();
    let mut central = stack.central();
    let mut runner = stack.runner();
    let mut peripheral = stack.peripheral();

    let _server = Server::new_default("Arduino ESP32").unwrap();
    let adv_params: AdvertisementParameters = Default::default();

    let mut adv_data: [u8; 31] = [0; 31];
    let adv_name = "Arduino_ESP32_2";
    let adv_len = AdStructure::encode_slice(
        &[
            AdStructure::CompleteLocalName(adv_name.as_bytes()),
            AdStructure::Flags(LE_GENERAL_DISCOVERABLE | BR_EDR_NOT_SUPPORTED),
        ],
        &mut adv_data,
    )?;

    // The event handler is sync and only gets &self, so it can't publish directly.
    // It pushes reports into this channel; the `publisher` future below owns the
    // MQTT client and does the actual (async) publishing.
    let channel: Channel<NoopRawMutex, AdvEvent, QUEUE_LEN> = Channel::new();
    let printer = Printer {
        tx: channel.sender(),
    };

    let publisher = async {
        let topic = TopicReference::Name(
            TopicName::new(MqttString::from_str(MQTT_TOPIC).unwrap()).expect("Error"),
        );
        loop {
            let event = channel.receive().await;
            // Format: mac,rssi,uptime_secs  (mac as AA:BB:CC:DD:EE:FF)
            let [a0, a1, a2, a3, a4, a5] = event.mac;
            let payload_list = [a0, a1, a2, a3, a4, a5, event.rssi as u8];
            let payload: rust_mqtt::Bytes<'_> = payload_list[..].into();
            match mqtt_client
                .publish(&PublicationOptions::new(topic.as_borrowed()), payload)
                .await
            {
                Ok(_) => info!("Published."),
                Err(_) => warn!("Failed to publish packet."),
            }
        }
    };

    let mut scanner = Scanner::new(central);
    let scan_and_advertise = async {
        let mut config = ScanConfig::default();
        config.active = true;
        config.phys = PhySet::M1;
        config.interval = Duration::from_secs(1);
        config.window = Duration::from_secs(1);
        // Both guards must stay alive: dropping them stops scanning/advertising.
        let _session = match scanner.scan(&config).await {
            Ok(session) => session,
            Err(e) => return Err(e),
        };
        let _advertiser = match peripheral
            .advertise(
                &adv_params,
                Advertisement::NonconnectableScannableUndirected {
                    adv_data: &adv_data[..adv_len],
                    scan_data: &[],
                },
            )
            .await
        {
            Ok(advertiser) => advertiser,
            Err(e) => return Err(e),
        };
        // Scan forever
        loop {
            Timer::after(Duration::from_secs(1)).await;
        }
    };

    // All three futures run forever when healthy, so whichever finishes first
    // means something went wrong (or stopped): return its result to the caller.
    match select3(
        runner.run_with_handler(&printer),
        scan_and_advertise,
        publisher,
    )
    .await
    {
        Either3::First(result) => result,
        Either3::Second(result) => result,
        Either3::Third(_) => Ok(()),
    }
}

/// Owned copy of the parts of an advertising report we forward to MQTT.
struct AdvEvent {
    /// Advertiser's address in display order (most significant byte first).
    mac: [u8; 6],
    rssi: i8,
    /// Seconds since boot, taken when the report was received (not when published).
    uptime_secs: u64,
}

struct Printer<'a> {
    tx: Sender<'a, NoopRawMutex, AdvEvent, QUEUE_LEN>,
}

impl EventHandler for Printer<'_> {
    fn on_adv_reports(&self, mut it: LeAdvReportsIter<'_>) {
        // All reports in one HCI event arrived together, so they share a timestamp.
        let uptime_secs = Instant::now().as_secs();
        while let Some(Ok(report)) = it.next() {
            // HCI delivers the address least significant byte first; flip it so
            // it reads like the usual AA:BB:CC:DD:EE:FF notation.
            let mut mac = [0u8; 6];
            mac.copy_from_slice(report.addr.raw());
            mac.reverse();
            // Never block in the handler: if the publisher is behind, drop the report.
            if self
                .tx
                .try_send(AdvEvent {
                    mac,
                    rssi: report.rssi,
                    uptime_secs,
                })
                .is_err()
            {
                warn!("MQTT queue full, dropping report from {:02X}", mac);
            }
        }
    }
}
