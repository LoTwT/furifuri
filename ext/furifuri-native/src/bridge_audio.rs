//! Native audio capture, playback, and AEC3 exports registered into `furifuri-native`.

use nsh_core::prelude::Registry;

pub(crate) fn register(_registry: &mut Registry) {
    let _ = furifuri_audio::CRATE_NAME;
}
