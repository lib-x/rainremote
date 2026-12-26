use prost::Message;
use std::{env, error::Error, fmt::Write, fs, path::PathBuf};

fn main() -> Result<(), Box<dyn Error>> {
    let path = "proto/rainremote.binpb";
    println!("cargo:rerun-if-changed={path}");
    let schema = prost_types::FileDescriptorSet::decode(fs::read(path)?.as_slice())?;
    let file = schema.file.first().ok_or("missing schema")?;
    let capabilities = file
        .enum_type
        .iter()
        .find(|e| e.name() == "Capability")
        .ok_or("missing Capability")?;
    if capabilities
        .value
        .iter()
        .any(|v| !(0..=64).contains(&v.number()))
    {
        return Err("capability exceeds the v1 mask".into());
    }
    let kinds = file
        .enum_type
        .iter()
        .find(|e| e.name() == "MessageType")
        .ok_or("missing MessageType")?;
    let mut packets = String::from("packets! {\n");
    for value in kinds.value.iter().filter(|v| v.number() != 0) {
        let name = value
            .name()
            .trim_start_matches("MESSAGE_TYPE_")
            .replace('_', "");
        let ty = file
            .message_type
            .iter()
            .find(|m| m.name().eq_ignore_ascii_case(&name))
            .ok_or_else(|| format!("{} has no matching message", value.name()))?;
        let tag = value.number();
        if !(1..=127).contains(&tag) {
            return Err("message type exceeds 7 bits".into());
        }
        writeln!(packets, "    {} = {tag},", ty.name())?;
    }
    packets.push_str("}\n");
    let out = PathBuf::from(env::var_os("OUT_DIR").ok_or("missing OUT_DIR")?);
    fs::write(out.join("packets.rs"), packets)?;
    prost_build::Config::new()
        .disable_comments(["."])
        .skip_debug(["Login", "Text", "Clipboard", "FileData", "VideoFrame"])
        .compile_fds(schema)?;
    Ok(())
}
