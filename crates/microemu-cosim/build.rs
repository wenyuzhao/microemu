fn main() {
    let proto_dir = "../../proto";
    let files = protox::compile(["esp_cosim.proto"], [proto_dir])
        .expect("failed to compile proto/esp_cosim.proto with protox");
    prost_build::Config::new()
        .btree_map(["."])
        .compile_fds(files)
        .expect("failed to generate Rust protobuf bindings for esp_cosim.proto");
    println!("cargo:rerun-if-changed={proto_dir}/esp_cosim.proto");
}
