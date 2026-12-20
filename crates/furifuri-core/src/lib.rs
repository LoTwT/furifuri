//! Headless core crate for Furifuri session state, events, and projections.

pub const CRATE_NAME: &str = "furifuri-core";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crate_identity_smoke() {
        assert_eq!(CRATE_NAME, "furifuri-core");
    }
}
