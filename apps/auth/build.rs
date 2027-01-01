fn main() {
    #[cfg(feature = "surface")]
    {
        println!("cargo:rerun-if-changed=ui");
        let config = slint_build::CompilerConfiguration::new()
            .with_include_paths(vec!["../../crates/ui/ui".into()])
            .embed_resources(slint_build::EmbedResourcesKind::EmbedFiles);
        slint_build::compile_with_config("ui/auth.slint", config).unwrap();
    }
    #[cfg(feature = "native")]
    {
        let polkit = pkg_config::Config::new()
            .cargo_metadata(false)
            .probe("polkit-agent-1")
            .expect("polkit-agent-1 development files");
        println!("cargo:rerun-if-changed=native/agent.c");
        println!("cargo:rerun-if-changed=native/agent.h");
        println!("cargo:rerun-if-changed=native/operation.c");
        cc::Build::new()
            .file("native/agent.c")
            .file("native/operation.c")
            .includes(polkit.include_paths)
            .flag("-Wno-unused-parameter")
            .compile("wdeck_auth");
        // With --as-needed, dependencies must follow the C archive.
        for path in polkit.link_paths {
            println!("cargo:rustc-link-search=native={}", path.display());
        }
        for lib in polkit.libs {
            println!("cargo:rustc-link-lib={lib}");
        }
    }
}
