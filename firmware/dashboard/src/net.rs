//! WiFi bring-up, as on the thermostat: join the configured network, or open an open setup access
//! point `dashboard-XXXX` at http://192.168.4.1/ when none is configured or the network can't be
//! joined for 3 minutes. The access point reboots back into station mode after 10 minutes.

use embassy_executor::Spawner;
use embassy_futures::select::{Either, select};
use embassy_net::udp::{PacketMetadata, UdpSocket};
use embassy_net::{Ipv4Cidr, Runner, Stack, StackResources, StaticConfigV4};
use embassy_time::{Duration, Instant, Timer};
use esp_radio::wifi::ap::AccessPointConfig;
use esp_radio::wifi::sta::StationConfig;
use esp_radio::wifi::{
    AuthenticationMethodConfig, Config, Interface, PowerSaveMode, WifiController,
};
use static_cell::StaticCell;
use thermostat_core::dhcp::{self, DhcpServer};

use crate::device::Handle;

/// DHCP client/server, DNS, web connections, mDNS, thermostat client, plus headroom.
const SOCKETS: usize = 6 + crate::web::TASKS;

/// Set before a reset to come up as the setup access point once. Lives in RTC memory, which
/// survives a software reset.
#[esp_hal::ram(unstable(rtc_fast, persistent))]
static mut FORCE_AP: u32 = 0;
const FORCE_AP_MAGIC: u32 = 0x4150_4150;

const STA_GIVE_UP: Duration = Duration::from_secs(180);
/// How often the signal strength is read while connected.
const RSSI_EVERY: Duration = Duration::from_secs(10);
const AP_LIFETIME: Duration = Duration::from_secs(600);
const AP_IP: [u8; 4] = [192, 168, 4, 1];

fn resources() -> &'static mut StackResources<SOCKETS> {
    static RES: StaticCell<StackResources<SOCKETS>> = StaticCell::new();
    RES.init(StackResources::new())
}

#[embassy_executor::task]
async fn net_task(mut runner: Runner<'static, Interface>) -> ! {
    runner.run().await
}

/// Publish the address once DHCP completes. The only task waiting on the stack's config: embassy-net
/// keeps one waker for it, and two waiters wake each other forever.
#[embassy_executor::task]
async fn link_monitor(stack: Stack<'static>, dev: Handle) {
    loop {
        stack.wait_config_up().await;
        if let Some(cfg) = stack.config_v4() {
            let mut s = heapless::String::<48>::new();
            let _ = core::fmt::write(&mut s, format_args!("wifi {}", cfg.address.address()));
            log::info!("network up: {s}");
            dev.with(|d| d.set_network(&s));
        }
        stack.wait_config_down().await;
        dev.with(|d| d.set_network("down"));
    }
}

pub async fn start(
    spawner: &Spawner,
    wifi: esp_hal::peripherals::WIFI<'static>,
    dev: Handle,
) -> Stack<'static> {
    let controller = WifiController::new(wifi, Default::default()).expect("wifi init");
    let (ssid, psk, hostname) = dev.with(|d| {
        (
            d.settings.wifi_ssid.clone(),
            d.settings.wifi_psk_hex(),
            d.settings.hostname.clone(),
        )
    });
    let forced_ap = unsafe { core::ptr::replace(&raw mut FORCE_AP, 0) } == FORCE_AP_MAGIC;
    let seed = dev.with(|d| d.random_u64());

    match psk {
        Some(psk) if !ssid.is_empty() && !forced_ap => {
            let iface = Interface::station();
            let mut dhcp = embassy_net::DhcpConfig::default();
            dhcp.hostname = heapless::String::try_from(hostname.as_str()).ok();
            // A second DHCP server on the LAN (192.168.88.2) NAKs every request meant for the
            // router, and smoltcp took each NAK, dropping the lease a moment after the ACK: the
            // dashboard re-requested its address many times a second and was unreachable. A
            // client that gets no answer retries anyway, so NAKs are not needed.
            dhcp.ignore_naks = true;
            let (stack, runner) =
                embassy_net::new(iface, embassy_net::Config::dhcpv4(dhcp), resources(), seed);
            spawner.spawn(net_task(runner).unwrap());
            spawner.spawn(link_monitor(stack, dev).unwrap());
            spawner.spawn(station(controller, ssid, psk, dev).unwrap());
            stack
        }
        _ => {
            let iface = Interface::access_point();
            let mac = iface.mac_address();
            let config = embassy_net::Config::ipv4_static(StaticConfigV4 {
                address: Ipv4Cidr::new(AP_IP.into(), 24),
                gateway: None,
                dns_servers: Default::default(),
            });
            let (stack, runner) = embassy_net::new(iface, config, resources(), seed);
            spawner.spawn(net_task(runner).unwrap());
            spawner.spawn(access_point(controller, mac, dev).unwrap());
            spawner.spawn(dhcp_server(stack).unwrap());
            stack
        }
    }
}

#[embassy_executor::task]
async fn station(
    mut controller: WifiController<'static>,
    ssid: heapless::String<32>,
    psk: heapless::String<64>,
    dev: Handle,
) {
    // 64 hex digits are taken as the raw PSK, so the passphrase never has to be stored.
    let config = Config::Station(
        StationConfig::default()
            .with_ssid(ssid.as_str().try_into().expect("ssid"))
            .with_authentication(AuthenticationMethodConfig::Wpa2Personal(
                psk.as_str().try_into().expect("psk"),
            )),
    );
    if let Err(e) = controller.set_config(&config) {
        log::error!("wifi config: {e:?}");
    }
    // No modem sleep: with it (PowerSaveMode::Minimum, 0.03 A less) the dashboard missed ARP
    // requests and went unreachable for up to a minute at a time at -59 dBm, and the thermostat's
    // publishes failed to connect. The radio now listens all the time.
    if let Err(e) = controller.set_power_saving(PowerSaveMode::None) {
        log::warn!("wifi power save: {e:?}");
    }
    let mut last_connected = Instant::now();
    loop {
        log::info!("joining {ssid}");
        dev.with(|d| d.set_network("wifi connecting"));
        match controller.connect_async().await {
            Ok(_) => {
                log::info!("wifi connected");
                // The signal for the screen and /api/status, read until the link drops.
                loop {
                    let rssi = controller.rssi().ok();
                    dev.with(|d| d.set_rssi(rssi));
                    let disconnected = select(
                        controller.wait_for_disconnect_async(),
                        Timer::after(RSSI_EVERY),
                    )
                    .await;
                    if let Either::First(_) = disconnected {
                        break;
                    }
                }
                dev.with(|d| d.set_rssi(None));
                log::warn!("wifi disconnected");
                last_connected = Instant::now();
            }
            Err(e) => {
                log::warn!("wifi connect failed: {e:?}");
                if last_connected.elapsed() > STA_GIVE_UP {
                    log::warn!("cannot join {ssid}; restarting into setup access point");
                    unsafe { core::ptr::write(&raw mut FORCE_AP, FORCE_AP_MAGIC) };
                    dev.with(|d| d.reboot_requested = true);
                    return;
                }
                Timer::after(Duration::from_secs(5)).await;
            }
        }
    }
}

#[embassy_executor::task]
async fn access_point(mut controller: WifiController<'static>, mac: [u8; 6], dev: Handle) {
    let mut name = heapless::String::<32>::new();
    let _ = core::fmt::write(
        &mut name,
        format_args!("dashboard-{:02x}{:02x}", mac[4], mac[5]),
    );
    let config = Config::AccessPoint(
        AccessPointConfig::default()
            .with_ssid(name.as_str().try_into().expect("ssid"))
            .with_authentication(AuthenticationMethodConfig::Open),
    );
    match controller.set_config(&config) {
        Ok(()) => {
            log::info!("setup access point '{name}' at http://192.168.4.1/");
            let mut s = heapless::String::<48>::new();
            let _ = core::fmt::write(&mut s, format_args!("setup AP {name} 192.168.4.1"));
            dev.with(|d| d.set_network(&s));
        }
        Err(e) => log::error!("access point: {e:?}"),
    }
    Timer::after(AP_LIFETIME).await;
    if dev.with(|d| !d.settings.wifi_ssid.is_empty()) {
        log::info!("setup window over; retrying the configured network");
        dev.with(|d| d.reboot_requested = true);
    }
    core::mem::forget(controller);
}

#[embassy_executor::task]
async fn dhcp_server(stack: Stack<'static>) {
    let mut rx_meta = [PacketMetadata::EMPTY; 4];
    let mut tx_meta = [PacketMetadata::EMPTY; 4];
    let mut rx = [0u8; 600];
    let mut tx = [0u8; 600];
    let mut sock = UdpSocket::new(stack, &mut rx_meta, &mut rx, &mut tx_meta, &mut tx);
    sock.bind(dhcp::SERVER_PORT).expect("bind dhcp");
    let mut server = DhcpServer::new(AP_IP);
    let mut req = [0u8; 600];
    let mut reply = [0u8; 400];
    loop {
        let Ok((n, _)) = sock.recv_from(&mut req).await else {
            continue;
        };
        if let Some(len) = server.handle(&req[..n], &mut reply) {
            let to = (embassy_net::Ipv4Address::BROADCAST, dhcp::CLIENT_PORT);
            let _ = sock.send_to(&reply[..len], to).await;
        }
    }
}
