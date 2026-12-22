#![forbid(unsafe_code)]

fn main() -> Result<(), Box<dyn std::error::Error>> {
    std::fs::write(
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../guest-sdks/dotnet/native/isoplane_imports.h"
        ),
        isoplane_contracts::guest::headers::imports()?,
    )?;
    Ok(())
}
