//! Recognises work that has been settled before, whichever job or run it was in.

use crate::config::Config;
use anyhow::Result;

/// Stands for what an item holds, what was asked and how it's checked. `contents` is Git's ID for the item, if it
/// exists. This is stored, so it uses a hash whose result won't change with the version of Rust.
pub fn of(config: &Config, item: &str, prompt: &str, contents: Option<&str>) -> Result<String> {
    let checks = serde_json::to_string(&config.accept)?;
    let mut hash: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    for part in [item, contents.unwrap_or_default(), prompt, &checks] {
        for byte in part.bytes().chain([0]) {
            hash = (hash ^ u128::from(byte)).wrapping_mul(0x0000_0000_0100_0000_0000_0000_0000_013b);
        }
    }
    Ok(format!("{hash:032x}"))
}
