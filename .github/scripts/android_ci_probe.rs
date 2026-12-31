use std::fs::File;

use fungi_swarm::{PeerAddressObservation, PeerAddressSource, State};
use libp2p::PeerId;

fn main() {
    assert!(cfg!(target_os = "android"));
    check_resolver_file();
    check_address_policy();
}

fn check_resolver_file() {
    let path = "/etc/resolv.conf";
    match File::open(path) {
        Ok(_) => println!("{path}: present and readable"),
        Err(e) => println!("{path}: {:?} (errno {:?})", e.kind(), e.raw_os_error()),
    }
}

// Use the real address store without making DNS requests.
fn check_address_policy() {
    let peer = PeerId::random();
    let state = State::new(Default::default());
    for source in [
        PeerAddressSource::Identify,
        PeerAddressSource::Mdns,
        PeerAddressSource::DirectCache,
        PeerAddressSource::RelayDerived,
        PeerAddressSource::AutoNat,
        PeerAddressSource::Other,
    ] {
        for scheme in ["dns", "dns4", "dns6", "dnsaddr"] {
            let addr = format!("/{scheme}/localhost/tcp/4001/p2p/{peer}");
            assert_eq!(
                state.record_peer_address(peer, addr.parse().unwrap(), source),
                PeerAddressObservation::Ignored,
                "{source:?} accepted {scheme} localhost"
            );
        }
    }
    assert!(state.list_peer_addresses().is_empty());
    let addr = "/ip4/127.0.0.1/tcp/4001".parse().unwrap();
    assert_eq!(
        state.record_peer_address(peer, addr, PeerAddressSource::DeviceConfig),
        PeerAddressObservation::New
    );
    println!("PASS learned localhost DNS/DNSADDR rejected, configured IP accepted");
}

#[test]
fn address_policy() {
    check_address_policy();
}
