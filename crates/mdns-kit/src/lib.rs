//! mDNS pieces the thermostat and dashboard firmware share (both on edge-mdns): questions for
//! `_thermostat._tcp` and for a host's address, a filter for announcing the host's address once,
//! and [`Seen`], which gathers the records of a reply so either firmware can pick out what it
//! wants. The tasks themselves (sockets, what each device advertises) stay in each firmware.

#![no_std]

use core::fmt::Write as _;

use edge_mdns::domain::base::Question;
use edge_mdns::domain::base::iana::{Class, Rtype};
use edge_mdns::domain::rdata::AllRecordData;
use edge_mdns::{HostAnswer, HostAnswers, HostQuestion, HostQuestions, MdnsError, NameSlice};
use edge_mdns::{PeerAnswer, RecordDataChain};
use heapless::{String, Vec};

/// A DNS name as text, without the root's trailing dot.
pub type Text = String<64>;

/// A record owner or target as [`Text`] (truncated if longer).
pub fn name_of(n: impl core::fmt::Display) -> Text {
    let mut s = Text::new();
    let _ = write!(s, "{n}");
    while s.ends_with('.') {
        s.pop();
    }
    s
}

/// edge-mdns' `ServiceAnswers` also emit the host's address records; drop them so the address is
/// announced once, by the `Host` entry.
pub struct WithoutAddress<T>(pub T);

impl<T: HostAnswers> HostAnswers for WithoutAddress<T> {
    fn visit<F, E>(&self, mut f: F) -> Result<(), E>
    where
        F: FnMut(HostAnswer) -> Result<(), E>,
        E: From<MdnsError>,
    {
        self.0.visit(|answer| match answer.data() {
            RecordDataChain::Next(AllRecordData::A(_) | AllRecordData::Aaaa(_)) => Ok(()),
            _ => f(answer),
        })
    }
}

/// The service thermostats advertise, as an instance-name suffix.
pub const THERMOSTAT_SERVICE: &str = "._thermostat._tcp.local";

/// PTR question for `_thermostat._tcp.local`: every thermostat answers.
pub struct ThermostatQuery;

impl HostQuestions for ThermostatQuery {
    fn visit<F, E>(&self, mut f: F) -> Result<(), E>
    where
        F: FnMut(HostQuestion) -> Result<(), E>,
        E: From<MdnsError>,
    {
        f(Question::new(
            NameSlice::new(&["_thermostat", "_tcp", "local"]),
            Rtype::PTR,
            Class::IN,
        ))
    }
}

/// A question for `<name>.local`'s address (the name without `.local`).
pub struct AddressQuery<'a>(pub &'a str);

impl HostQuestions for AddressQuery<'_> {
    fn visit<F, E>(&self, mut f: F) -> Result<(), E>
    where
        F: FnMut(HostQuestion) -> Result<(), E>,
        E: From<MdnsError>,
    {
        f(Question::new(
            NameSlice::new(&[self.0, "local"]),
            Rtype::A,
            Class::IN,
        ))
    }
}

/// A service instance from an SRV record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instance {
    /// The full instance name, e.g. `thermostat._thermostat._tcp.local`.
    pub name: Text,
    /// Its host, e.g. `thermostat.local`, and port.
    pub target: Text,
    pub port: u16,
}

/// The records of one mDNS reply (answers and additional records together) that the firmware
/// uses: SRV instances, the value of one TXT key per instance, and addresses.
#[derive(Debug, Default)]
pub struct Seen {
    pub instances: Vec<Instance, 8>,
    /// (instance name, the TXT value of the key asked for).
    pub txt: Vec<(Text, Text), 8>,
    /// (host name, IPv4 address).
    pub addresses: Vec<(Text, [u8; 4]), 8>,
}

impl Seen {
    /// Gather a reply's records; `txt_key` is the TXT key to keep the value of (e.g. `heater`).
    pub fn collect<'a, T, A>(answers: T, additional: A, txt_key: &str) -> Self
    where
        T: IntoIterator<Item = Result<PeerAnswer<'a>, MdnsError>>,
        A: IntoIterator<Item = Result<PeerAnswer<'a>, MdnsError>>,
    {
        let mut seen = Seen::default();
        for rec in answers.into_iter().chain(additional).flatten() {
            let owner = name_of(rec.owner());
            match rec.data() {
                AllRecordData::Srv(r) => {
                    let _ = seen.instances.push(Instance {
                        name: owner,
                        target: name_of(r.target()),
                        port: r.port(),
                    });
                }
                AllRecordData::Txt(t) => {
                    let value = t
                        .iter()
                        .find_map(|kv| kv.strip_prefix(txt_key.as_bytes())?.strip_prefix(b"="));
                    if let Some(v) = value.and_then(|v| core::str::from_utf8(v).ok()) {
                        let _ = seen
                            .txt
                            .push((owner, Text::try_from(v).unwrap_or_default()));
                    }
                }
                AllRecordData::A(a) => {
                    let _ = seen.addresses.push((owner, a.addr().octets()));
                }
                _ => {}
            }
        }
        seen
    }

    /// The address given for `host` (any case).
    pub fn address_of(&self, host: &str) -> Option<[u8; 4]> {
        self.addresses
            .iter()
            .find(|(h, _)| h.eq_ignore_ascii_case(host))
            .map(|(_, a)| *a)
    }

    /// The TXT value kept for `instance`.
    pub fn txt_of(&self, instance: &str) -> Option<&str> {
        self.txt
            .iter()
            .find(|(i, _)| i.eq_ignore_ascii_case(instance))
            .map(|(_, v)| v.as_str())
    }

    /// Thermostat instances (`<name>._thermostat._tcp.local`) with their name and address.
    pub fn thermostats(&self) -> impl Iterator<Item = (&str, &Instance, [u8; 4])> {
        self.instances.iter().filter_map(|i| {
            let name = i.name.strip_suffix(THERMOSTAT_SERVICE)?;
            Some((name, i, self.address_of(&i.target)?))
        })
    }
}
