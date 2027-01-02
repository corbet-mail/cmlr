//! Values of the environment, refused when they are not what they say: a setting read another way than it was meant
//! is found out only when mail is lost by it.

use std::ops::RangeInclusive;

fn value(name: &str) -> Option<String> {
    std::env::var_os(name).map(|v| v.to_string_lossy().trim().to_string())
}

/// A whole number in digits alone, within `range`.
pub fn number(name: &str, default: u64, range: RangeInclusive<u64>) -> Result<u64, String> {
    let Some(text) = value(name) else {
        return Ok(default);
    };
    text.parse()
        .ok()
        .filter(|n| text.bytes().all(|b| b.is_ascii_digit()) && range.contains(n))
        .ok_or_else(|| {
            format!(
                "{name} is not a number from {} to {}",
                range.start(),
                range.end()
            )
        })
}

/// Seconds, with a fraction if wanted: more than none, and at most an hour.
pub fn seconds(name: &str, default: f64) -> Result<std::time::Duration, String> {
    let Some(text) = value(name) else {
        return Ok(std::time::Duration::from_secs_f64(default));
    };
    text.parse::<f64>()
        .ok()
        .filter(|_| text.bytes().all(|b| b.is_ascii_digit() || b == b'.'))
        .filter(|s| *s > 0.0 && *s <= 3600.0)
        .map(std::time::Duration::from_secs_f64)
        .ok_or_else(|| format!("{name} is not a number of seconds above 0 and up to 3600"))
}

/// Yes or no, in the usual words; an empty value is the default.
pub fn switch(name: &str, default: bool) -> Result<bool, String> {
    match value(name).unwrap_or_default().to_lowercase().as_str() {
        "" => Ok(default),
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(format!("{name} is neither true nor false")),
    }
}
