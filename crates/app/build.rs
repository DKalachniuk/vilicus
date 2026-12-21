use std::env;

fn main() -> std::io::Result<()> {
    const ICON: &str = "../../assets/icons/vilicus.ico";
    println!("cargo:rerun-if-changed={ICON}");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return Ok(());
    }

    let mut resource = winresource::WindowsResource::new();
    // LLVM-MinGW's unprefixed windres defaults to the host architecture.
    if env::var("TARGET").unwrap() == "aarch64-pc-windows-gnullvm"
        && env::var_os("WINDRES").is_none()
    {
        resource.set_windres_path("aarch64-w64-mingw32-windres");
    }
    resource
        .set("FileDescription", "Vilicus")
        .set("ProductName", "Vilicus")
        .set_icon(ICON)
        .compile_for("vilicus")
}
