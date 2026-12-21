//! LAN discovery of Prism receivers over mDNS/DNS-SD (RFC 6762, RFC 6763).
//!
//! Advertisers publish `_prism-udp._udp.local.` with TXT keys `name` and
//! `fp` (the receiver's key fingerprint). Browsers list what answers; a
//! caller that cannot use multicast still connects by explicit IP.

use std::time::{Duration, Instant};

use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};

/// DNS-SD service type used by Prism receivers.
pub const SERVICE_TYPE: &str = "_prism-udp._udp.local.";

/// One receiver seen on the LAN.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Advertisement {
    pub name: String,
    pub addr: std::net::SocketAddr,
    pub fingerprint: Option<String>,
}

fn txt_value(properties: &mdns_sd::TxtProperties, key: &str) -> Option<String> {
    properties
        .get_property_val_str(key)
        .map(str::to_owned)
        .filter(|v| !v.is_empty())
}

fn advertisement(info: &mdns_sd::ResolvedService) -> Option<Advertisement> {
    let ip = info
        .get_addresses_v4()
        .into_iter()
        .min_by_key(|addr| (addr.is_loopback(), *addr))?;
    let props = info.get_properties();
    Some(Advertisement {
        name: txt_value(props, "name").unwrap_or_else(|| {
            info.get_fullname()
                .strip_suffix(SERVICE_TYPE)
                .unwrap_or(info.get_fullname())
                .trim_end_matches('.')
                .to_owned()
        }),
        addr: std::net::SocketAddr::from((ip, info.get_port())),
        fingerprint: txt_value(props, "fp"),
    })
}

/// Keeps the advertisement active for the lifetime of the listener.
pub struct Registration(ServiceDaemon);

impl Drop for Registration {
    fn drop(&mut self) {
        if let Ok(shutdown) = self.0.shutdown() {
            let _ = shutdown.recv_timeout(Duration::from_secs(1));
        }
    }
}

/// Registers `name` so peers can find this process.
///
/// # Errors
/// Returns a message when the daemon cannot register the record.
pub fn advertise(
    name: &str,
    bind: std::net::SocketAddr,
    fingerprint: &str,
) -> Result<Registration, String> {
    let std::net::IpAddr::V4(bind_ip) = bind.ip() else {
        return Err("discovery supports IPv4 bind addresses only".to_owned());
    };
    let auto_address = bind_ip.is_unspecified();
    let ip = if auto_address {
        local_ipv4().ok_or("no IPv4 interface address found to advertise")?
    } else {
        bind_ip
    };
    let host = format!("{}.local.", hostname());
    let props: std::collections::HashMap<String, String> = [
        ("name".to_owned(), name.to_owned()),
        ("fp".to_owned(), fingerprint.to_owned()),
    ]
    .into();
    let info = ServiceInfo::new(
        SERVICE_TYPE,
        name,
        &host,
        std::net::IpAddr::V4(ip),
        bind.port(),
        props,
    )
    .map_err(|e| format!("building service record: {e}"))?;
    let info = if auto_address {
        info.enable_addr_auto()
    } else {
        info
    };
    let registration =
        Registration(ServiceDaemon::new().map_err(|e| format!("starting mDNS: {e}"))?);
    registration
        .0
        .register(info)
        .map_err(|e| format!("registering {name}: {e}"))?;
    Ok(registration)
}

/// Browses for receivers until `timeout` elapses, keeping the latest record
/// per full name and returning them sorted by name.
///
/// # Errors
/// Returns a message when the browse cannot start.
pub fn discover(daemon: &ServiceDaemon, timeout: Duration) -> Result<Vec<Advertisement>, String> {
    let receiver = daemon
        .browse(SERVICE_TYPE)
        .map_err(|e| format!("browsing {SERVICE_TYPE}: {e}"))?;
    let deadline = Instant::now() + timeout;
    let mut found: std::collections::BTreeMap<String, Advertisement> =
        std::collections::BTreeMap::new();
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        if let Ok(event) = receiver.recv_timeout(remaining.min(Duration::from_millis(200))) {
            apply_service_event(&mut found, event);
        }
    }
    Ok(found.into_values().collect())
}

fn apply_service_event(
    found: &mut std::collections::BTreeMap<String, Advertisement>,
    event: ServiceEvent,
) {
    match event {
        ServiceEvent::ServiceResolved(info) => {
            if let Some(ad) = advertisement(&info) {
                found.insert(info.get_fullname().to_owned(), ad);
            }
        }
        ServiceEvent::ServiceRemoved(_, fullname) => {
            found.remove(&fullname);
        }
        _ => {}
    }
}

fn hostname() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .or_else(|| {
            std::fs::read_to_string("/etc/hostname")
                .ok()
                .map(|s| s.trim().to_owned())
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "prism".to_owned())
}

/// Picks a non-loopback IPv4 address, preferring `wanted` when it matches an
/// interface, so a multi-homed host advertises the address peers can reach.
pub fn local_ipv4() -> Option<std::net::Ipv4Addr> {
    // A connected UDP socket reports the interface the OS would route through
    // without sending anything.
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("192.0.2.1:9").ok()?;
    match sock.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(ip) if !ip.is_loopback() => Some(ip),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolved_record_prefers_lan_address_to_loopback() {
        for _ in 0..64 {
            let info = ServiceInfo::new(
                SERVICE_TYPE,
                "studio",
                "host.local.",
                "127.0.0.1,192.168.1.20",
                5290,
                std::collections::HashMap::<String, String>::new(),
            )
            .unwrap()
            .as_resolved_service();
            assert_eq!(
                "192.168.1.20:5290".parse::<std::net::SocketAddr>().unwrap(),
                advertisement(&info).unwrap().addr
            );
        }
    }

    #[test]
    fn removed_service_is_not_returned_after_expiry() {
        let info = ServiceInfo::new(
            SERVICE_TYPE,
            "studio",
            "host.local.",
            "192.168.1.20",
            5290,
            std::collections::HashMap::<String, String>::new(),
        )
        .unwrap()
        .as_resolved_service();
        let fullname = info.get_fullname().to_owned();
        let mut found = std::collections::BTreeMap::new();
        apply_service_event(&mut found, ServiceEvent::ServiceResolved(Box::new(info)));
        assert_eq!(1, found.len());
        apply_service_event(
            &mut found,
            ServiceEvent::ServiceRemoved(SERVICE_TYPE.to_owned(), fullname),
        );
        assert_eq!(0, found.len());
    }

    #[test]
    fn resolved_record_maps_to_an_advertisement() {
        let info = ServiceInfo::new(
            SERVICE_TYPE,
            "studio",
            "host.local.",
            "192.168.1.20",
            5290,
            std::collections::HashMap::from([
                ("name".to_owned(), "studio".to_owned()),
                ("fp".to_owned(), "abcd-ef01-2345-6789".to_owned()),
            ]),
        )
        .unwrap()
        .as_resolved_service();
        let ad = advertisement(&info).unwrap();
        assert_eq!("studio", ad.name);
        assert_eq!(
            "192.168.1.20:5290".parse::<std::net::SocketAddr>().unwrap(),
            ad.addr
        );
        assert_eq!(Some("abcd-ef01-2345-6789".to_owned()), ad.fingerprint);
    }

    #[test]
    fn missing_txt_name_falls_back_to_the_instance_name() {
        let info = ServiceInfo::new(
            SERVICE_TYPE,
            "camera",
            "host.local.",
            "10.0.0.5",
            6000,
            std::collections::HashMap::<String, String>::new(),
        )
        .unwrap()
        .as_resolved_service();
        assert_eq!("camera", advertisement(&info).unwrap().name);
    }
}
