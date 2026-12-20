//! Local audio capture, playback, AEC3, and device hot-swap crate for Furifuri.

pub const CRATE_NAME: &str = "furifuri-audio";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crate_identity_smoke() {
        assert_eq!(CRATE_NAME, "furifuri-audio");
    }
}
