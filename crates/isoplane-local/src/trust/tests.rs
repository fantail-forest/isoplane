use super::*;

fn certificate_count(bundle: &GuestTrust) -> usize {
    CertificateDer::pem_slice_iter(bundle.file.bytes.as_ref()).count()
}

fn shipped_manifest() -> Manifest {
    parse_manifest(SHIPPED_MANIFEST_NAME, SHIPPED_MANIFEST).expect("the shipped manifest")
}

fn operator_dir(pem: &[u8], manifest: Option<&Manifest>) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let path = dir.path().join("roots.pem");
    std::fs::write(&path, pem).expect("write the bundle");
    if let Some(manifest) = manifest {
        std::fs::write(
            dir.path().join("roots.manifest.json"),
            serde_json::to_string(manifest).expect("a manifest serialises"),
        )
        .expect("write the manifest");
    }
    (dir, path)
}

fn operator_config(path: &Path, sha256: &str) -> TrustInputs {
    TrustInputs::Standalone {
        bundle: Some(path.to_path_buf()),
        sha256: Some(sha256.to_string()),
    }
}

#[test]
fn a_local_development_bundle_serves_the_machine_roots_before_the_shipped_ones() {
    let shipped = GuestTrustStore::load(TrustInputs::Standalone {
        bundle: None,
        sha256: None,
    })
    .expect("the shipped bundle loads");
    let first = SHIPPED_PEM
        .windows(b"-----END CERTIFICATE-----".len())
        .position(|window| window == b"-----END CERTIFICATE-----")
        .expect("the shipped bundle holds a certificate")
        + b"-----END CERTIFICATE-----".len();
    let machine = &SHIPPED_PEM[..first];
    let bundle = machine_export(machine).expect("a machine export loads");
    assert!(
        bundle.file.bytes.as_ref().starts_with(machine)
            && bundle.file.bytes.as_ref().ends_with(SHIPPED_PEM),
        "the machine's roots and every shipped root must both be served"
    );
    assert_eq!(
        certificate_count(&bundle),
        certificate_count(&shipped) + 1,
        "each served certificate is counted, including one both sources hold"
    );
    assert_ne!(
        bundle.file.modified_ns, shipped.file.modified_ns,
        "the local development bundle and the shipped one report different modification times"
    );
}

#[test]
fn a_local_development_bundle_skips_a_machine_root_that_cannot_be_parsed() {
    let start = SHIPPED_PEM
        .windows(BEGIN_CERTIFICATE.len())
        .position(|window| window == BEGIN_CERTIFICATE)
        .expect("the shipped bundle holds a certificate");
    let end = SHIPPED_PEM
        .windows(END_CERTIFICATE.len())
        .position(|window| window == END_CERTIFICATE)
        .expect("the certificate ends")
        + END_CERTIFICATE.len();
    let usable = &SHIPPED_PEM[start..end];
    let mut export =
        b"-----BEGIN CERTIFICATE-----\nnot base64!\n-----END CERTIFICATE-----\n".to_vec();
    export.extend_from_slice(usable);
    export.push(b'\n');
    let bundle = machine_export(&export).expect("one damaged root must not refuse the rest");
    let served = [usable, b"\n", SHIPPED_PEM].concat();
    assert_eq!(
        bundle.file.bytes.as_ref(),
        served.as_slice(),
        "only the usable machine root is served, ahead of the shipped ones"
    );
    assert_eq!(
        bundle.identity(),
        <[u8; 32]>::from(Sha256::digest(&served)),
        "the identity covers the certificates actually served"
    );
}

#[test]
fn the_manifest_parser_reads_its_fields_from_what_the_ingest_script_writes() {
    let manifest = parse_manifest(
        "m",
        r#"{"generation": 3, "bundle_date": "2026-08-13",
                "source_url": "https://curl.se/ca/cacert-2026-08-13.pem",
                "bundle_sha256": "f66d", "certdata_sha256": "81b7",
                "mk_ca_bundle_version": "1.33", "certificate_count": 121,
                "mozilla_as_of": "Thu Aug 13 03:12:01 2026 GMT",
                "ingested_at": "2026-09-11T05:39:35Z"}"#,
    )
    .expect("a complete manifest parses");
    assert_eq!(
        manifest,
        Manifest {
            bundle_sha256: "f66d".into(),
            certificate_count: 121,
            mozilla_as_of: "Thu Aug 13 03:12:01 2026 GMT".into(),
        }
    );
}

#[test]
fn an_operator_bundle_whose_hash_differs_is_refused() {
    let (_dir, path) = operator_dir(SHIPPED_PEM, None);
    let wrong = "0".repeat(64);
    let err = GuestTrustStore::load(operator_config(&path, &wrong))
        .expect_err("a bundle that is not the one recorded must not be served");
    assert_eq!(
        err,
        TrustError::DigestMismatch {
            bundle: TrustSource::Operator(path.clone()),
            expected: wrong,
            actual: shipped_manifest().bundle_sha256,
            recorded_by: "trust.sha256".into(),
        },
        "the refusal names both hashes and where the expected one came from"
    );
}

#[test]
fn an_operator_bundle_without_its_hash_is_refused() {
    let (_dir, path) = operator_dir(SHIPPED_PEM, None);
    let cfg = TrustInputs::Standalone {
        bundle: Some(path.clone()),
        sha256: None,
    };
    assert_eq!(
        GuestTrustStore::load(cfg).expect_err("no hash, no bundle"),
        TrustError::Denied(OverrideError::Sha256Missing { path }),
        "an operator bundle is served only with the hash it must match"
    );
}

#[test]
fn a_hash_without_a_bundle_is_refused() {
    let cfg = TrustInputs::Standalone {
        bundle: None,
        sha256: Some("0".repeat(64)),
    };
    assert_eq!(
        GuestTrustStore::load(cfg).expect_err("a hash with nothing to check"),
        TrustError::Denied(OverrideError::BundleMissing),
        "trust.sha256 applies only to trust.bundle"
    );
}

#[test]
fn a_malformed_hash_is_refused_before_the_file_is_read() {
    let cfg = TrustInputs::Standalone {
        bundle: Some(PathBuf::from("/nonexistent/roots.pem")),
        sha256: Some("abc".into()),
    };
    assert_eq!(
        GuestTrustStore::load(cfg).expect_err("three hex digits are not a sha256"),
        TrustError::Denied(OverrideError::Sha256Malformed {
            value: "abc".into()
        }),
        "the hash is checked for shape first"
    );
}

#[test]
fn an_operator_bundle_with_the_right_hash_is_served_with_its_manifest() {
    let manifest = shipped_manifest();
    let (_dir, path) = operator_dir(SHIPPED_PEM, Some(&manifest));
    let bundle = GuestTrustStore::load(operator_config(&path, &manifest.bundle_sha256))
        .expect("a matching operator bundle loads");
    assert_eq!(
        bundle.file.bytes.as_ref(),
        SHIPPED_PEM,
        "the operator's bytes are the ones served"
    );
}

#[test]
fn a_sibling_manifest_written_for_other_bytes_is_refused() {
    let mut manifest = shipped_manifest();
    manifest.bundle_sha256 = "1".repeat(64);
    let (_dir, path) = operator_dir(SHIPPED_PEM, Some(&manifest));
    let real = shipped_manifest().bundle_sha256;
    let err = GuestTrustStore::load(operator_config(&path, &real))
        .expect_err("a manifest that describes different bytes must not be trusted");
    assert!(
        matches!(&err, TrustError::DigestMismatch { recorded_by, .. } if recorded_by.ends_with("roots.manifest.json")),
        "the refusal names the manifest as the source of the expectation: {err}"
    );
}

#[test]
fn a_manifest_whose_count_does_not_describe_the_bundle_is_refused() {
    let mut manifest = shipped_manifest();
    manifest.certificate_count += 1;
    let (_dir, path) = operator_dir(SHIPPED_PEM, Some(&manifest));
    let err = GuestTrustStore::load(operator_config(&path, &manifest.bundle_sha256))
        .expect_err("a count that does not match is a manifest for another bundle");
    assert!(
        matches!(err, TrustError::InvalidManifest(ManifestError::CountMismatch { manifest: m, bundle: b, .. }) if m == b as u32 + 1),
        "the refusal carries both counts: {err}"
    );
}

#[test]
fn a_bundle_with_no_certificates_is_refused() {
    let pem = b"## a header and nothing else\n";
    let sha = hex::encode(Sha256::digest(pem));
    let (_dir, path) = operator_dir(pem, None);
    assert_eq!(
        GuestTrustStore::load(operator_config(&path, &sha)).expect_err("an empty store"),
        TrustError::InvalidBundle(CertificateError::NoCertificates {
            bundle: TrustSource::Operator(path)
        }),
        "an empty trust store would make every TLS connection fail; refuse it at startup"
    );
}

#[test]
fn a_bundle_header_without_a_certificate_is_refused_even_with_the_right_hash() {
    let pem = b"-----BEGIN CERTIFICATE-----\n";
    let sha = hex::encode(Sha256::digest(pem));
    let (_dir, path) = operator_dir(pem, None);
    assert!(
        GuestTrustStore::load(operator_config(&path, &sha)).is_err(),
        "integrity of a PEM header does not make it a usable trust store"
    );
}

#[test]
fn a_malformed_der_certificate_is_refused_even_with_the_right_hash() {
    let pem = b"-----BEGIN CERTIFICATE-----\nAA==\n-----END CERTIFICATE-----\n";
    let sha = hex::encode(Sha256::digest(pem));
    let (_dir, path) = operator_dir(pem, None);
    assert!(
        GuestTrustStore::load(operator_config(&path, &sha)).is_err(),
        "base64 bytes that are not a certificate must fail at startup"
    );
}

#[test]
fn a_valid_bundle_followed_by_a_truncated_pem_entry_is_refused() {
    let mut pem = SHIPPED_PEM.to_vec();
    pem.extend_from_slice(b"\n-----BEGIN CERTIFICATE-----\n");
    let sha = hex::encode(Sha256::digest(&pem));
    let (_dir, path) = operator_dir(&pem, None);
    assert!(
        GuestTrustStore::load(operator_config(&path, &sha)).is_err(),
        "a usable prefix must not conceal an incomplete certificate entry"
    );
}

#[test]
fn a_valid_bundle_followed_by_a_malformed_certificate_is_refused() {
    let mut pem = SHIPPED_PEM.to_vec();
    pem.extend_from_slice(b"\n-----BEGIN CERTIFICATE-----\nAA==\n-----END CERTIFICATE-----\n");
    let sha = hex::encode(Sha256::digest(&pem));
    let (_dir, path) = operator_dir(&pem, None);
    assert!(
        GuestTrustStore::load(operator_config(&path, &sha)).is_err(),
        "one usable root must not hide another malformed certificate"
    );
}

#[test]
fn an_unreadable_bundle_names_its_path() {
    let cfg = TrustInputs::Standalone {
        bundle: Some(PathBuf::from("/nonexistent/roots.pem")),
        sha256: Some("0".repeat(64)),
    };
    let err = GuestTrustStore::load(cfg).expect_err("a missing file cannot be served");
    assert!(
        matches!(&err, TrustError::Unreadable { path, .. } if path == Path::new("/nonexistent/roots.pem")),
        "the refusal names the file: {err}"
    );
}

#[test]
fn a_bundle_with_a_manifest_reports_the_second_its_data_was_taken() {
    let mut manifest = shipped_manifest();
    manifest.mozilla_as_of = "Thu Jan  2 03:04:05 2025 GMT".into();
    let (_dir, path) = operator_dir(SHIPPED_PEM, Some(&manifest));
    let bundle = GuestTrustStore::load(operator_config(&path, &manifest.bundle_sha256))
        .expect("an operator bundle with a manifest loads");
    assert_eq!(bundle.file.modified_ns, 1_735_787_045 * 1_000_000_000);
}

#[test]
fn a_manifest_whose_mozilla_timestamp_cannot_be_read_is_refused() {
    let mut manifest = shipped_manifest();
    manifest.mozilla_as_of = "last Tuesday".into();
    let (_dir, path) = operator_dir(SHIPPED_PEM, Some(&manifest));
    assert!(matches!(
        GuestTrustStore::load(operator_config(&path, &manifest.bundle_sha256)),
        Err(TrustError::InvalidManifest(ManifestError::MozillaAsOfMalformed { value, .. })) if value == "last Tuesday"
    ));
}

#[test]
fn a_bundle_without_a_manifest_reports_a_time_derived_from_its_content() {
    let a: [u8; 32] = Sha256::digest(b"bundle a").into();
    let b: [u8; 32] = Sha256::digest(b"bundle b").into();
    assert_ne!(
        content_modified_ns(&a),
        content_modified_ns(&b),
        "these two bundles report different times, so replacing one with the other is visible"
    );
    let secs = content_modified_ns(&a) / 1_000_000_000;
    assert!(
        (MODIFIED_EPOCH_UNIX_SECS..MODIFIED_EPOCH_UNIX_SECS + MODIFIED_SPAN_SECS).contains(&secs),
        "the timestamp lies within fifty years of 2000-01-01"
    );
    assert_eq!(
        content_modified_ns(&a) % 1_000_000_000,
        0,
        "the derivation is in whole seconds"
    );
    let (_dir, path) = operator_dir(SHIPPED_PEM, None);
    let bundle = GuestTrustStore::load(operator_config(&path, &shipped_manifest().bundle_sha256))
        .expect("an operator bundle without a manifest loads");
    assert_eq!(
        bundle.file.modified_ns,
        content_modified_ns(&Sha256::digest(SHIPPED_PEM).into())
    );
}

fn machine_export(pem: &[u8]) -> Result<GuestTrust, TrustError> {
    let (_root, path) = operator_dir(pem, None);
    GuestTrustStore::load(TrustInputs::Development {
        machine_roots: Some(path),
    })
}

#[test]
fn a_machine_export_holding_no_certificate_entry_is_refused() {
    assert!(matches!(
        machine_export(b""),
        Err(TrustError::InvalidBundle(
            CertificateError::NoCertificates { .. }
        ))
    ));
}

#[test]
fn a_machine_export_with_no_usable_root_leaves_the_shipped_bundle() {
    let shipped = GuestTrustStore::load(TrustInputs::Standalone {
        bundle: None,
        sha256: None,
    })
    .expect("the shipped bundle loads");
    let bundle = machine_export(
        b"-----BEGIN CERTIFICATE-----
QUJD
-----END CERTIFICATE-----
",
    )
    .expect("an unparseable machine root is skipped");
    assert_eq!(bundle.file.bytes.as_ref(), SHIPPED_PEM);
    assert_eq!(bundle.identity(), shipped.identity());
}

#[test]
fn a_pinned_digest_is_checked_before_a_sibling_manifest_is_parsed() {
    let (root, path) = operator_dir(b"untrusted", None);
    std::fs::write(root.path().join("roots.manifest.json"), "invalid").unwrap();
    let trust = GuestTrustStore::load(operator_config(&path, &"0".repeat(64)));
    assert!(matches!(trust, Err(TrustError::DigestMismatch { .. })));
}

#[test]
fn the_host_cannot_install_a_timestamp_that_overflows_guest_nanoseconds() {
    let mut manifest = shipped_manifest();
    manifest.mozilla_as_of = "Sun Jul 21 23:34:33 2554 GMT".into();
    let (_last, path) = operator_dir(SHIPPED_PEM, Some(&manifest));
    let last = GuestTrustStore::load(operator_config(&path, &manifest.bundle_sha256)).unwrap();
    assert_eq!(
        last.file.modified_ns,
        u64::MAX / 1_000_000_000 * 1_000_000_000
    );
    manifest.mozilla_as_of = "Sun Jul 21 23:34:34 2554 GMT".into();
    let (_root, path) = operator_dir(SHIPPED_PEM, Some(&manifest));
    let trust = GuestTrustStore::load(operator_config(&path, &manifest.bundle_sha256));
    assert!(matches!(
        trust,
        Err(TrustError::InvalidManifest(
            ManifestError::MozillaAsOfMalformed { .. }
        ))
    ));
}

#[test]
fn replacement_and_rollback_retain_content_and_metadata_on_the_original_view() {
    let (dir, path) = operator_dir(SHIPPED_PEM, None);
    let load = |bytes: &[u8]| {
        let digest = hex::encode(Sha256::digest(bytes));
        GuestTrustStore::load(operator_config(&path, &digest)).unwrap()
    };
    let before = load(SHIPPED_PEM);
    let original = before.files();
    let mut bytes = SHIPPED_PEM.to_vec();
    bytes.push(b'\n');
    std::fs::write(&path, &bytes).unwrap();
    let after = load(&bytes);
    std::fs::write(&path, SHIPPED_PEM).unwrap();
    let rollback = load(SHIPPED_PEM);
    drop(dir);
    assert_ne!(before.identity(), after.identity());
    assert_eq!(before.identity(), rollback.identity());
    let restored = rollback.files();
    assert_eq!(original.files()[0].path, restored.files()[0].path);
    assert_eq!(original.files()[0].bytes, restored.files()[0].bytes);
    assert_eq!(
        original.files()[0].modified_ns,
        restored.files()[0].modified_ns
    );
    assert_eq!(original.files()[0].bytes.as_ref(), SHIPPED_PEM);
    assert_ne!(
        original.files()[0].modified_ns,
        after.files().files()[0].modified_ns
    );
}
