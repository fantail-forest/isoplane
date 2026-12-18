use super::export::{EndpointError, OtlpEndpoint};

#[test]
fn telemetry_endpoints_refuse_embedded_secret_material() {
    for endpoint in [
        "https://user:secret@localhost/v1/logs",
        "https://localhost/v1/logs?token=secret",
        "https://localhost/v1/logs#secret",
    ] {
        let result = endpoint.parse::<OtlpEndpoint>();
        assert!(
            matches!(result, Err(EndpointError::EmbeddedCredentials)),
            "endpoint configuration must not carry secrets into printed config"
        );
        assert!(
            !result.unwrap_err().to_string().contains("secret@"),
            "endpoint failures must not echo credentials"
        );
    }
}

#[test]
fn telemetry_endpoints_require_an_absolute_http_destination() {
    assert!(
        matches!(
            "/v1/logs".parse::<OtlpEndpoint>(),
            Err(EndpointError::Url(_))
        ),
        "a relative endpoint must fail before exporter construction"
    );
    assert!(
        matches!(
            "file:///tmp/logs".parse::<OtlpEndpoint>(),
            Err(EndpointError::Scheme)
        ),
        "a non-HTTP destination must fail before exporter construction"
    );
}
