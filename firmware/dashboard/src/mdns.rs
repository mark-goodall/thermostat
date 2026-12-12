//! mDNS / DNS-SD (edge-mdns), adapted from the thermostat's: the dashboard answers as
//! `<hostname>.local`, advertises `_http._tcp`, and browses `_thermostat._tcp` every minute to
//! find thermostats (offered on the settings page, and how a thermostat named in the settings is
//! reached).

use core::net::{Ipv4Addr, Ipv6Addr};

use edge_mdns::buf::VecBufAccess;
use edge_mdns::domain::base::Ttl;
use edge_mdns::host::{Host, Service, ServiceAnswers};
use edge_mdns::io::{self, IPV4_DEFAULT_SOCKET};
use edge_mdns::{
    HostAnswersMdnsHandler, HostQuestions, MdnsError, NoHandler, NoHostAnswers, PeerAnswer,
    PeerAnswers, PeerAnswersMdnsHandler,
};
use edge_nal::UdpSplit;
use edge_nal_embassy::{Udp, UdpBuffers};
use embassy_futures::select::{Either3, select3};
use embassy_net::Stack;
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Timer};
use esp_hal::rng::Rng;
use heapless::String;
use mdns_kit::{Seen, ThermostatQuery, WithoutAddress};

use crate::device::Handle;

const MDNS_PACKET: usize = 1500;
const ADDRESS_POLL: Duration = Duration::from_secs(2);
const BROWSE_EVERY: Duration = Duration::from_secs(60);

fn current_ip(stack: Stack<'_>) -> Option<Ipv4Addr> {
    stack.config_v4().map(|c| c.address.address())
}

/// Records each thermostat's hostname and address from `_thermostat._tcp` answers.
struct Discovery {
    dev: Handle,
}

impl PeerAnswers for Discovery {
    fn answers<'a, T, A>(&self, answers: T, additional: A) -> Result<(), MdnsError>
    where
        T: IntoIterator<Item = Result<PeerAnswer<'a>, MdnsError>> + Clone + 'a,
        A: IntoIterator<Item = Result<PeerAnswer<'a>, MdnsError>> + Clone + 'a,
    {
        let seen = Seen::collect(answers, additional, "");
        for (_, instance, addr) in seen.thermostats() {
            // Known by its host name (`thermostat` for `thermostat.local`).
            if let Some(host) = instance.target.strip_suffix(".local") {
                self.dev.with(|d| d.discovered(host, addr));
            }
        }
        Ok(())
    }
}

#[embassy_executor::task]
pub async fn task(stack: Stack<'static>, dev: Handle) {
    let hostname: String<32> =
        dev.with(|d| String::try_from(d.settings.hostname.as_str()).unwrap_or_default());
    let buffers = UdpBuffers::<1, MDNS_PACKET, MDNS_PACKET, 2>::new();
    let udp = Udp::new(stack, &buffers);
    let recv_buf = VecBufAccess::<NoopRawMutex, MDNS_PACKET>::new();
    let send_buf = VecBufAccess::<NoopRawMutex, MDNS_PACKET>::new();

    loop {
        // Poll rather than `stack.wait_config_up()`, which link_monitor already waits on.
        let Some(ip) = current_ip(stack) else {
            Timer::after(ADDRESS_POLL).await;
            continue;
        };
        let host = Host {
            hostname: &hostname,
            ipv4: ip,
            ipv6: Ipv6Addr::UNSPECIFIED,
            ttl: Ttl::from_secs(120),
        };
        let txt_http = [("path", "/")];
        let http = Service {
            name: &hostname,
            priority: 0,
            weight: 0,
            service: "_http",
            protocol: "_tcp",
            port: 80,
            service_subtypes: &[],
            txt_kvs: &txt_http,
        };
        let answers = NoHostAnswers
            .chain(&host)
            .chain(WithoutAddress(ServiceAnswers::new(&host, &http)));

        let mut socket =
            match io::bind(&udp, IPV4_DEFAULT_SOCKET, Some(Ipv4Addr::UNSPECIFIED), None).await {
                Ok(s) => s,
                Err(e) => {
                    log::warn!("mdns: bind failed: {e:?}");
                    Timer::after(Duration::from_secs(5)).await;
                    continue;
                }
            };
        let (recv, send) = socket.split();
        let signal = Signal::<NoopRawMutex, ()>::new();
        let mdns = io::Mdns::<_, _, _, _, _, NoopRawMutex>::new(
            Some(Ipv4Addr::UNSPECIFIED),
            None,
            recv,
            send,
            &recv_buf,
            &send_buf,
            Rng::new(),
            &signal,
        );
        log::info!("mdns: http://{hostname}.local/ ({ip})");

        let address_changed = async {
            while current_ip(stack) == Some(ip) {
                Timer::after(ADDRESS_POLL).await;
            }
        };
        let browse = async {
            Timer::after(Duration::from_secs(1)).await;
            loop {
                if let Err(e) = mdns.query(|buf| ThermostatQuery.query(0, buf)).await {
                    log::warn!("mdns: query failed: {e:?}");
                }
                Timer::after(BROWSE_EVERY).await;
            }
        };
        let handler = NoHandler
            .chain(PeerAnswersMdnsHandler::new(Discovery { dev }))
            .chain(HostAnswersMdnsHandler::new(answers));
        match select3(mdns.run(handler), address_changed, browse).await {
            Either3::First(Err(e)) => {
                log::warn!("mdns: {e:?}");
                Timer::after(Duration::from_secs(1)).await;
            }
            Either3::First(Ok(())) | Either3::Third(()) => {}
            Either3::Second(()) => log::info!("mdns: address changed"),
        }
    }
}
