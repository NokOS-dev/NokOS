fn main() {
    tonic_prost_build::configure()
        .build_client(false)
        .generate_default_stubs(true)
        .compile_protos(&["proto/api.proto"], &["proto"])
        .expect("compile api.proto");
}
