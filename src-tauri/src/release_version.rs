// The version endpoints are small plain text records, not arbitrary HTTP bodies.
pub fn parse_remote_version(text: &str) -> Result<String, String> {
    let version = text.trim();
    let parts: Vec<&str> = version.split('.').collect();
    if !(3..=4).contains(&parts.len())
        || parts.iter().any(|part| part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return Err("Invalid remote game version.".into());
    }
    Ok(version.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_plain_numeric_versions() {
        for (input, version) in [("2.2.6.1\r\n", "2.2.6.1"), ("2.2.7", "2.2.7"), (" 2.1.1.1 ", "2.1.1.1")] {
            assert_eq!(parse_remote_version(input).unwrap(), version);
        }
    }

    #[test]
    fn rejects_invalid_or_error_bodies() {
        for input in ["", "<html>Unavailable</html>", "503 Service Unavailable",
            "2.2.6.1\n2.2.6.2", "2..6", "2.2.6.beta", "999", "2.2.6.1.2", "2.2.6.1/"] {
            assert!(parse_remote_version(input).is_err(), "{input}");
        }
    }
}
