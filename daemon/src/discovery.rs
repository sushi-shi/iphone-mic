//! Finds phones on the LAN: the app advertises itself over mDNS/Bonjour while
//! its "Allow Wi-Fi" switch is on. Needs UDP 5353 open in the firewall for the
//! replies (the NixOS module's `wifi.enable` does that).

use anyhow::Result;
use iphone_mic_protocol::MDNS_SERVICE_TYPE;
use mdns_sd::{ServiceDaemon, ServiceEvent};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

pub struct Discovery {
    phones: Arc<Mutex<BTreeMap<String, SocketAddr>>>,
    _daemon: ServiceDaemon,
}

impl Discovery {
    pub fn start() -> Result<Self> {
        let daemon = ServiceDaemon::new()?;
        let events = daemon.browse(&format!("{MDNS_SERVICE_TYPE}.local."))?;
        let phones = Arc::new(Mutex::new(BTreeMap::new()));
        let found = phones.clone();
        std::thread::Builder::new().name("mdns".into()).spawn(move || {
            for event in events {
                match event {
                    ServiceEvent::ServiceResolved(s) => {
                        // Prefer a normal LAN address over link-local ones (iOS also
                        // advertises on its peer-to-peer AWDL interface) and loopback.
                        let Some(ip) = s
                            .get_addresses_v4()
                            .into_iter()
                            .min_by_key(|ip| (ip.is_link_local(), ip.is_loopback(), *ip))
                        else {
                            continue;
                        };
                        let addr = SocketAddr::new(ip.into(), s.get_port());
                        let name = display_name(&s.fullname);
                        if found.lock().unwrap().insert(name.clone(), addr) != Some(addr) {
                            log::info!("found {name} on Wi-Fi at {addr}");
                        }
                    }
                    ServiceEvent::ServiceRemoved(_, fullname) => {
                        let name = display_name(&fullname);
                        if found.lock().unwrap().remove(&name).is_some() {
                            log::info!("{name} left Wi-Fi");
                        }
                    }
                    _ => {}
                }
            }
        })?;
        Ok(Self { phones, _daemon: daemon })
    }

    /// Phones currently advertising, by name.
    pub fn phones(&self) -> Vec<(String, SocketAddr)> {
        self.phones.lock().unwrap().iter().map(|(n, a)| (n.clone(), *a)).collect()
    }
}

/// "Sheep's iPhone._iphonemic._tcp.local." → "Sheep's iPhone"
fn display_name(fullname: &str) -> String {
    let suffix = format!(".{MDNS_SERVICE_TYPE}.local.");
    fullname.strip_suffix(&suffix).unwrap_or(fullname).replace("\\032", " ")
}

#[cfg(test)]
mod tests {
    #[test]
    fn display_name() {
        assert_eq!(super::display_name("My iPhone._iphonemic._tcp.local."), "My iPhone");
        assert_eq!(super::display_name("odd"), "odd");
    }
}
