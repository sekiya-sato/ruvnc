use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-changed=Cargo.lock");
    println!("cargo:rerun-if-changed=assets/ruvnc.ico");
    let timestamp = if cfg!(windows) {
        Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "(Get-Date).ToString('yy/MM/dd HH:mm', [Globalization.CultureInfo]::InvariantCulture)",
            ])
            .output()
    } else {
        Command::new("date").arg("+%y/%m/%d %H:%M").output()
    }
    .expect("failed to get the build time");
    assert!(timestamp.status.success(), "failed to get the build time");
    let timestamp = String::from_utf8(timestamp.stdout).expect("build time must be UTF-8");
    println!("cargo:rustc-env=RUVNC_BUILD_TIME={}", timestamp.trim());

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        winresource::WindowsResource::new()
            .set_icon("assets/ruvnc.ico")
            .set("ProductName", "ruVNC")
            .set("FileDescription", "ruVNC Remote Desktop")
            .set_manifest(r#"<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
    <dependency><dependentAssembly>
        <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls"
            version="6.0.0.0" processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
    </dependentAssembly></dependency>
</assembly>"#)
            .compile_for("ruvnc")
            .expect("failed to embed the ruVNC Windows resources");
    }
}
