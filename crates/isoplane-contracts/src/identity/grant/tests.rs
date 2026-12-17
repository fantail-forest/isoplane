use super::*;

#[test]
fn settings_identity_includes_exact_bytes_and_the_canonical_grant() {
    let endpoint = "127.0.0.1:5900".parse().unwrap();
    let capture = |json: &[u8], endpoints| {
        SettingsSnapshot::freeze(
            "author",
            Revision::new("a", "v"),
            GuestSettings::from_json(json).unwrap(),
            endpoints,
        )
        .unwrap()
    };
    let guest = capture(b"{ }", vec![endpoint, endpoint]);
    assert_eq!(guest.destinations(), &[endpoint]);
    assert_eq!(guest.epoch(), capture(b"{ }", vec![endpoint]).epoch());
    assert_ne!(guest.epoch(), capture(b"{\t}", vec![endpoint]).epoch());
    assert_ne!(guest.epoch(), capture(b"{ }", vec![]).epoch());
    for address in ["[::ffff:0.0.0.0]:9", "[ff02::1]:53", "127.0.0.1:0"] {
        assert!(!valid_destination(&address.parse().unwrap()));
    }
}

#[test]
fn configuration_requires_a_bounded_string_map() {
    for invalid in [
        b"[]".as_slice(),
        b"null",
        b"{\"secret\":42}",
        b"{\"secret\":\"sensitive",
    ] {
        assert!(
            matches!(
                GuestSettings::from_json(invalid),
                Err(InvalidSettings::InvalidJson)
            ),
            "non-string maps must be refused without echoing values"
        );
    }
    let oversized = vec![b' '; MAX_RUNTIME_CONFIGURATION_BYTES + 1];
    assert!(
        matches!(
            GuestSettings::from_json(&oversized),
            Err(InvalidSettings::TooLarge { .. })
        ),
        "configuration allocation must be bounded before parsing"
    );
    let mut maximum = b"{}".to_vec();
    maximum.resize(MAX_RUNTIME_CONFIGURATION_BYTES, b' ');
    assert!(
        GuestSettings::from_json(&maximum).is_ok(),
        "the documented maximum must be accepted"
    );
}

#[test]
fn configuration_returns_full_length_for_probes_and_partial_copies() {
    let bytes = br#"{"ConnectionStrings:Db":"secret"}"#;
    let config = GuestSettings::from_json(bytes).expect("valid configuration");
    assert_eq!(
        config.fill(&mut []),
        bytes.len() as i64,
        "a probe must return the required capacity"
    );
    let mut out = [0; 3];
    assert_eq!(
        config.fill(&mut out),
        bytes.len() as i64,
        "a short buffer must still report the full length"
    );
    assert_eq!(&out, &bytes[..3], "only the available prefix may be copied");
}
