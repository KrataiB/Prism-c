//! LAN discovery of Prism receivers over mDNS/DNS-SD (RFC 6762, RFC 6763).
//!
//! Advertisers publish `_prism-udp._udp.local.` with TXT keys `name` and
//! `fp` (the receiver's key fingerprint). Browsers list what answers; a
//! caller that cannot use multicast still connects by explicit IP.

use std::time::{Duration, Instant};

use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};

/// DNS-SD service type used by Prism receivers.
pub const SERVICE_TYPE: &str = "_prism-udp._udp.local.";

/// Separate service so legacy receivers never discover a source as a sink.
pub const SOURCE_TYPE: &str = "_prism-src._udp.local.";

/// A paired viewer selects the announced rendition, then verifies it via P3.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceAdvertisement {
    pub endpoint: Advertisement,
    pub rendition: String,
}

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
                .or_else(|| info.get_fullname().strip_suffix(SOURCE_TYPE))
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
    register(name, bind, fingerprint, None)
}

/// Advertise one main or preview port. Use a unique instance name per listener.
/// # Errors
/// Rejects unsupported renditions, missing ports and daemon errors.
pub fn advertise_source(
    name: &str,
    bind: std::net::SocketAddr,
    fingerprint: &str,
    rendition: &str,
) -> Result<Registration, String> {
    if !known(rendition) || bind.port() == 0 {
        return Err("invalid source advertisement".to_owned());
    }
    register(name, bind, fingerprint, Some(rendition))
}
fn known(value: &str) -> bool {
    matches!(value, "avc" | "hevc" | "studio" | "preview" | "efficient")
}

fn register(
    name: &str,
    bind: std::net::SocketAddr,
    fingerprint: &str,
    rendition: Option<&str>,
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
    let mut props: std::collections::HashMap<String, String> = [
        ("name".to_owned(), name.to_owned()),
        ("fp".to_owned(), fingerprint.to_owned()),
    ]
    .into();
    if let Some(value) = rendition {
        props.insert("rendition".into(), value.into());
    }
    let info = ServiceInfo::new(
        if rendition.is_some() {
            SOURCE_TYPE
        } else {
            SERVICE_TYPE
        },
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
pub fn discover(timeout: Duration) -> Result<Vec<Advertisement>, String> {
    browse(SERVICE_TYPE, timeout, apply_service_event)
}

/// Discover untrusted source hints. Always pin the full peer key separately.
/// # Errors
/// Returns an error when browsing fails.
pub fn discover_sources(timeout: Duration) -> Result<Vec<SourceAdvertisement>, String> {
    browse(SOURCE_TYPE, timeout, apply_source_event)
}

fn apply_source_event(
    found: &mut std::collections::BTreeMap<String, SourceAdvertisement>,
    event: ServiceEvent,
) {
    match event {
        ServiceEvent::ServiceResolved(info) => {
            let name = info.get_fullname();
            if found.len() >= 256 && !found.contains_key(name) {
                return;
            }
            found.remove(name);
            if let Some(endpoint) = advertisement(&info)
                && endpoint.addr.port() != 0
                && let Some(rendition) =
                    txt_value(info.get_properties(), "rendition").filter(|v| known(v))
            {
                found.insert(
                    name.to_owned(),
                    SourceAdvertisement {
                        endpoint,
                        rendition,
                    },
                );
            }
        }
        ServiceEvent::ServiceRemoved(_, name) => {
            found.remove(&name);
        }
        _ => {}
    }
}

fn browse<T>(
    kind: &str,
    timeout: Duration,
    mut apply: impl FnMut(&mut std::collections::BTreeMap<String, T>, ServiceEvent),
) -> Result<Vec<T>, String> {
    let service = Registration(ServiceDaemon::new().map_err(|e| e.to_string())?);
    let daemon = &service.0;
    let receiver = daemon
        .browse(kind)
        .map_err(|e| format!("browsing {kind}: {e}"))?;
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or("browse timeout too large")?;
    let mut found: std::collections::BTreeMap<String, T> = std::collections::BTreeMap::new();
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        if let Ok(event) = receiver.recv_timeout(remaining.min(Duration::from_millis(200))) {
            apply(&mut found, event);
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
                if found.len() >= 256 && !found.contains_key(info.get_fullname()) {
                    return;
                }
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

/// Picks the IPv4 address for the default route.
fn local_ipv4() -> Option<std::net::Ipv4Addr> {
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
    fn source_renditions_are_distinct_and_expire() {
        let mut found = std::collections::BTreeMap::new();
        for rendition in ["preview", "avc", "unknown"] {
            let record = ServiceInfo::new(
                SOURCE_TYPE,
                rendition,
                "host.local.",
                "192.168.1.20",
                5290,
                std::collections::HashMap::from([
                    ("rendition".to_owned(), rendition.to_owned()),
                    ("name".to_owned(), "Camera".to_owned()),
                ]),
            )
            .unwrap()
            .as_resolved_service();
            apply_source_event(&mut found, ServiceEvent::ServiceResolved(Box::new(record)));
        }
        assert_eq!(found.len(), 2);
        let name = found
            .iter()
            .find(|(_, value)| value.rendition == "preview")
            .unwrap()
            .0
            .clone();
        apply_source_event(
            &mut found,
            ServiceEvent::ServiceRemoved(SOURCE_TYPE.to_owned(), name),
        );
        assert_eq!(found.values().next().unwrap().rendition, "avc");
    }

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
