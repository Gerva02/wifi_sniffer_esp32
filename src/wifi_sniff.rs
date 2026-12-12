//! WiFi promiscuous-mode sniffer that publishes the same 7-byte payload as the
//! BLE sniffer: MAC (6 bytes, display order) followed by RSSI (i8).
//!
//! Flow:
//!   radio driver --(callback, sync)--> CHANNEL --(async)--> MQTT publish
//!
//! The esp-radio sniffer callback is a plain `fn` pointer (no closure, no
//! `&self`), so it cannot hold a reference to a local queue the way the BLE
//! `Printer` did. The queue therefore has to be a `static`. Because the callback
//! runs inside the WiFi driver's own task rather than in our embassy executor,
//! the queue uses `CriticalSectionRawMutex` instead of the BLE version's
//! `NoopRawMutex` (which is only sound when everything runs on one executor).

use core::sync::atomic::{AtomicU32, Ordering};

use defmt::{info, warn};
use embassy_net::tcp::TcpSocket;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use esp_radio::wifi::sniffer::{PromiscuousPkt, Sniffer};
use rust_mqtt::{
    buffer::AllocBuffer,
    client::{
        Client,
        options::{PublicationOptions, TopicReference},
    },
    types::{MqttString, TopicName},
};

/// Capacity of the queue between the sniffer callback and the MQTT publisher.
const QUEUE_LEN: usize = 128;

/// Also report the sender of data frames going from a phone to an access point
/// (ToDS=1, FromDS=0). Off by default: probe requests are the frame that every
/// phone sends whether or not it joins a network, which is the closest match to
/// a BLE advertisement. See README for the trade-off.
const CAPTURE_DATA_FRAMES: bool = false;

/// What we forward to MQTT. Same fields as the BLE `AdvEvent`, minus the
/// uptime that the BLE version collected but never sent.
struct SniffEvent {
    /// Transmitter address (802.11 "Address 2"), already in display order.
    mac: [u8; 6],
    rssi: i8,
}

static CHANNEL: Channel<CriticalSectionRawMutex, SniffEvent, QUEUE_LEN> = Channel::new();
/// Frames dropped because the publisher was behind. Logged from the publisher,
/// never from the callback (logging there would slow the radio driver down).
static DROPPED: AtomicU32 = AtomicU32::new(0);

/// 802.11 MAC header layout (IEEE 802.11-2020, 9.2.3 / 9.3):
///   byte 0      Frame Control, first byte: version (bits 0-1), type (2-3), subtype (4-7)
///   byte 1      Frame Control, flags: bit 0 = ToDS, bit 1 = FromDS
///   bytes 2-3   Duration
///   bytes 4-9   Address 1 (receiver)
///   bytes 10-15 Address 2 (transmitter)  <- the device we want to count
///   bytes 16-21 Address 3
///   bytes 22-23 Sequence Control
const HDR_LEN: usize = 24;
/// Management frame (type 0), subtype 4 = Probe Request.
const FC0_PROBE_REQUEST: u8 = 0x40;
const FC_TYPE_MASK: u8 = 0b0000_1100;
const FC_TYPE_DATA: u8 = 0b0000_1000;
const FC1_TODS: u8 = 0b01;
const FC1_FROMDS: u8 = 0b10;

/// Called by the radio driver for every received frame. Must be fast and must
/// never block.
fn on_frame(pkt: PromiscuousPkt<'_>) {
    // rx_state != 0 means the radio flagged a reception error; skip it.
    if pkt.rx_cntl.rx_state != 0 || pkt.data.len() < HDR_LEN {
        return;
    }
    let fc0 = pkt.data[0];
    let fc1 = pkt.data[1];

    let wanted = fc0 == FC0_PROBE_REQUEST
        || (CAPTURE_DATA_FRAMES
            && fc0 & FC_TYPE_MASK == FC_TYPE_DATA
            && fc1 & (FC1_TODS | FC1_FROMDS) == FC1_TODS);
    if !wanted {
        return;
    }

    let mut mac = [0u8; 6];
    mac.copy_from_slice(&pkt.data[10..16]);

    // RSSI is reported as i32 dBm; real values fit in i8 (BLE sends i8 too).
    let rssi = pkt.rx_cntl.rssi.clamp(i8::MIN as i32, i8::MAX as i32) as i8;

    if CHANNEL.try_send(SniffEvent { mac, rssi }).is_err() {
        DROPPED.fetch_add(1, Ordering::Relaxed);
    }
}

/// Turns on promiscuous mode and publishes every captured frame to `topic`.
/// Only returns if the sniffer cannot be started.
pub async fn run(
    mut sniffer: Sniffer,
    mut mqtt_client: Client<'_, '_, TcpSocket<'_>, AllocBuffer, 1, 32, 32, 1, 1, 8, 8>,
    topic: &'static str,
) -> Result<(), esp_radio::wifi::WifiError> {
    sniffer.set_receive_cb(on_frame);
    sniffer.set_promiscuous_mode(true)?;
    info!("Promiscuous mode on.");

    let topic = TopicReference::Name(
        TopicName::new(MqttString::from_str(topic).unwrap()).expect("Invalid MQTT topic"),
    );
    let mut dropped_reported = 0u32;

    loop {
        let event = CHANNEL.receive().await;
        // Identical wire format to the BLE sniffer: 6 bytes MAC + 1 byte RSSI.
        // Python side: struct.unpack("<6sb", payload)
        let [a0, a1, a2, a3, a4, a5] = event.mac;
        let payload_list = [a0, a1, a2, a3, a4, a5, event.rssi as u8];
        let payload: rust_mqtt::Bytes<'_> = payload_list[..].into();
        match mqtt_client
            .publish(&PublicationOptions::new(topic.as_borrowed()), payload)
            .await
        {
            Ok(_) => info!("Published {:02X} {}", event.mac, event.rssi),
            Err(_) => warn!("Failed to publish packet."),
        }

        let dropped = DROPPED.load(Ordering::Relaxed);
        if dropped != dropped_reported {
            warn!("MQTT queue full: {} frames dropped so far", dropped);
            dropped_reported = dropped;
        }
    }
}
