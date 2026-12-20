//! Cross-platform push-to-talk (PTT) hook and watchdog crate for Furifuri.

pub const CRATE_NAME: &str = "furifuri-ptt";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crate_identity_smoke() {
        assert_eq!(CRATE_NAME, "furifuri-ptt");
    }
}
