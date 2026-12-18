use std::path::PathBuf;

fn main() {
    // The builder's protoc (Debian) predates the built-in field option
    // `debug_redact` (protobuf 22+), which api.proto uses on AuthConfig since
    // cri-api v0.34. It only affects text formatting, so drop it here.
    let proto = std::fs::read_to_string("proto/api.proto").expect("read api.proto");
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR")).join("proto");
    std::fs::create_dir_all(&out).expect("proto dir");
    std::fs::write(
        out.join("api.proto"),
        proto.replace(" [debug_redact = true]", ""),
    )
    .expect("write api.proto");
    println!("cargo:rerun-if-changed=proto/api.proto");
    tonic_prost_build::configure()
        .build_client(false)
        .generate_default_stubs(true)
        .compile_protos(&[out.join("api.proto")], &[out])
        .expect("compile api.proto");
}
