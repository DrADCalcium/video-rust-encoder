fn main() {
    #[cfg(feature = "gui")]
    {
        println!("cargo:rerun-if-env-changed=SLINT_STYLE");
        // WinUI3 (fluent) by default, macOS gets cupertino. SLINT_STYLE overrides.
        let style = std::env::var("SLINT_STYLE").unwrap_or_else(|_| {
            match std::env::var("CARGO_CFG_TARGET_OS").as_deref() {
                Ok("macos") => "cupertino".into(),
                _ => "fluent".into(),
            }
        });
        println!("cargo:rustc-env=GUI_STYLE={style}");
        let config = slint_build::CompilerConfiguration::new().with_style(style);
        slint_build::compile_with_config("ui/app.slint", config).expect("compile Slint UI");
    }
}
