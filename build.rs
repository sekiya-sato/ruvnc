fn main() {
    println!("cargo:rerun-if-changed=assets/ruvnc.ico");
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
