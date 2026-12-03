fn main() {
    println!("cargo:rerun-if-changed=rust/agentbridge.manifest");
    println!("cargo:rerun-if-changed=rust/agentbridge.rc");
    println!("cargo:rerun-if-changed=src/AgentBridge.Desktop/Assets/agentbridge.ico");
    embed_resource::compile_for("rust/agentbridge.rc", ["agentbridge"], embed_resource::NONE)
        .manifest_required()
        .expect("compile AgentBridge icon");

    if std::env::var("TARGET").is_ok_and(|target| target.ends_with("windows-msvc")) {
        let root = std::env::var("CARGO_MANIFEST_DIR").expect("Cargo manifest directory");
        println!("cargo:rustc-link-arg-bin=agentbridge=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bin=agentbridge=/MANIFESTINPUT:{root}/rust/agentbridge.manifest"
        );
    }
}
