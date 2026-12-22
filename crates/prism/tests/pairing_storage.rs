use prism::identity::{PairingRecord, pairing_format, pairing_parse};
use prism::protocol::Role;

#[test]
fn pairing_v1_matches_the_storage_fixture() {
    const FIXTURE: &[u8] = include_bytes!("../../../tests/fixtures/pairing-v1.txt");
    let mut record = PairingRecord::default();
    pairing_parse(FIXTURE, &mut record).unwrap();
    assert_eq!(record.name(), b"StudioCam-A");
    assert_eq!(record.peer_static, [0x22; 32]);
    assert_eq!(record.local_static, [0x33; 32]);
    assert_eq!(record.role, Role::Source);
    assert_eq!(record.confirm_code, 57_913);
    assert!(record.psk().is_none());

    let mut output = [0; FIXTURE.len() + 1];
    let len = pairing_format(&record, &mut output).unwrap();
    assert_eq!(&output[..len], FIXTURE);
    assert_eq!(output[len], 0);
}
