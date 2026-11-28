use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=shaders/text.vert");
    println!("cargo:rerun-if-changed=shaders/text.frag");

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR is set by cargo"));
    let shaders = [
        ("shaders/text.vert", "text.vert.spv"),
        ("shaders/text.frag", "text.frag.spv"),
    ];

    for (src, dst) in shaders {
        let out = out_dir.join(dst);
        let status = Command::new("glslc")
            .arg(src)
            .arg("-o")
            .arg(&out)
            .arg("--target-env=vulkan1.2")
            .status();

        let ok = match status {
            Ok(status) => status.success(),
            Err(_) => {
                // Fall back to glslangValidator if glslc is not installed.
                Command::new("glslangValidator")
                    .arg("-V")
                    .arg(src)
                    .arg("-o")
                    .arg(&out)
                    .status()
                    .map(|status| status.success())
                    .unwrap_or(false)
            }
        };

        if !ok {
            panic!("failed to compile {src}: install `glslc` (shaderc) or `glslang`");
        }
    }
}
