//! Headless core crate for Furifuri session state, events, projections, and local blobs.

pub mod blob_store;
pub mod foreground;
pub mod patch_coalescer;

pub use blob_store::{
    BlobRecord, BlobStore, BlobStoreError, DEFAULT_MAX_BLOB_BYTES, decode_file_uri,
    decode_file_uri_for_target, infer_mime_from_path,
};
pub use foreground::{ForegroundContext, ForegroundToken};
pub use patch_coalescer::{
    BlockKind, BlockSnapshot, CoalescerConfig, DEFAULT_COALESCE_WINDOW_MS, DraftSnapshot,
    IngestResult, MAX_COALESCE_WINDOW_MS, MIN_COALESCE_WINDOW_MS, PatchApplyError,
    SessionProjection, StaleReason, StreamEvent, UiPatchBatch, UiPatchCoalescer, UiPatchOp,
    apply_patch_batch,
};

pub const CRATE_NAME: &str = "furifuri-core";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crate_identity_smoke() {
        assert_eq!(CRATE_NAME, "furifuri-core");
    }
}
