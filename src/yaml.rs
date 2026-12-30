//! Reads YAML. Everything else works on `serde_json` values, so this is the only place that knows the parser.

use anyhow::Result;
use serde::de::DeserializeOwned;

pub fn read<T: DeserializeOwned>(text: &str) -> Result<T> {
    // Only `true` and `false` are yes or no, as in YAML 1.2. A title of `no` stays text.
    let options = serde_saphyr::options! { strict_booleans: true };
    Ok(serde_saphyr::from_str_with_options(text, options)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn words_stay_words() {
        let value: Value = read("[no, yes, on, off, y, 15m, 2026-12-30, 1.2.3, 'true', \"5\"]").unwrap();
        assert_eq!(value, json!(["no", "yes", "on", "off", "y", "15m", "2026-12-30", "1.2.3", "true", "5"]));
        assert_eq!(read::<Value>("[true, 5, 0.5, ~]").unwrap(), json!([true, 5, 0.5, null]));
    }

    #[test]
    fn refuses_a_setting_given_twice() {
        assert!(read::<Value>("total: 5\ntotal: 50").is_err());
    }

    #[test]
    fn refuses_files_made_to_exhaust_memory() {
        let mut text = "a0: &a0 [x, x, x, x, x, x, x, x, x]\n".to_string();
        for at in 1..10 {
            text += &format!("a{at}: &a{at} [{}]\n", vec![format!("*a{}", at - 1); 9].join(", "));
        }
        assert!(read::<Value>(&text).is_err());
        assert!(read::<Value>(&format!("a: {}{}", "[".repeat(5000), "]".repeat(5000))).is_err());
    }
}
