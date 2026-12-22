fn main() {
    println!("cargo:rerun-if-changed=Cargo.toml");
    let manifest = include_str!("Cargo.toml");
    let rev = manifest
        .lines()
        .find(|line| line.starts_with("foldfin = "))
        .and_then(|line| line.split("rev = \"").nth(1))
        .and_then(|rest| rest.split('"').next())
        .unwrap_or("unknown");
    println!("cargo:rustc-env=FOLDFIN_REV={rev}");
}
