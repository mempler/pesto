use std::io::Result;

fn main() -> Result<()> {
    println!("cargo::rustc-check-cfg=cfg(bazel)");
    prost_build::compile_protos(
        &[
            "data/builtin.proto",
            "data/build.proto",
            "data/starlark_debugging.proto",
        ],
        &["data/"],
    )?;
    Ok(())
}
