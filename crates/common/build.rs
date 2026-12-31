fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-env-changed=CONCORD_VERSION");
    let version = match std::env::var("CONCORD_VERSION") {
        Ok(value) => value,
        Err(std::env::VarError::NotPresent) => env!("CARGO_PKG_VERSION").to_owned(),
        Err(_) => panic!("CONCORD_VERSION must be UTF-8"),
    };
    let (release, build) = version.split_once('-').unwrap_or((&version, "0"));
    let mut parts = release.split('.');
    assert!(
        parts.clone().count() == 3
            && parts.all(|part| {
                !part.is_empty()
                    && (part == "0" || !part.starts_with('0'))
                    && part.bytes().all(|b| b.is_ascii_digit())
            })
            && !build.is_empty()
            && build
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-'),
        "expected CONCORD_VERSION=X.Y.Z or X.Y.Z-build"
    );
    println!("cargo::rustc-env=CONCORD_VERSION={version}");
}
