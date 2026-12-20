//! Native UI and streaming-bridge exports registered into `furifuri-native`.

use nsh_core::prelude::Registry;

pub(crate) fn register(_registry: &mut Registry) {
    let _ = furifuri_core::CRATE_NAME;
}
