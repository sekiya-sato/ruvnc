fn main() {
    println!("cargo:rerun-if-changed=assets/ruvnc.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        winresource::WindowsResource::new()
            .set_icon("assets/ruvnc.ico")
            .set("ProductName", "RuVNC")
            .set("FileDescription", "RuVNC Remote Desktop")
            .compile_for("ruvnc")
            .expect("failed to embed the RuVNC Windows resources");
    }
}
