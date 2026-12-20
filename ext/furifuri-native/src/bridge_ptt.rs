//! Native push-to-talk (PTT) exports registered into `furifuri-native`.

use nsh_core::prelude::Registry;

pub(crate) fn register(_registry: &mut Registry) {
    let _ = furifuri_ptt::CRATE_NAME;
}
