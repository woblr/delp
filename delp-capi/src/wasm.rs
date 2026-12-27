//! What JavaScript needs besides the C interface: memory to put arguments in, and
//! a [`delp_config`], [`delp_message`]s and [`delp_stats`] whose layout it can rely on.
//! See `delp-js/delp.mjs`.

use std::alloc::{alloc, dealloc, Layout};
use std::mem::{offset_of, size_of};

use crate::{delp_config, delp_message, delp_stats};

/// Enough for all types in the interface.
const ALIGN: usize = 8;

/// Returns NULL if there is not enough memory.
#[no_mangle]
pub extern "C" fn delp_alloc(len: usize) -> *mut u8 {
    match Layout::from_size_align(len.max(1), ALIGN) {
        // SAFETY: the size is not 0.
        Ok(layout) => unsafe { alloc(layout) },
        Err(_) => std::ptr::null_mut(),
    }
}

/// `len` must be what `data` was allocated with.
#[no_mangle]
pub unsafe extern "C" fn delp_dealloc(data: *mut u8, len: usize) {
    if data.is_null() {
        return;
    }
    if let Ok(layout) = Layout::from_size_align(len.max(1), ALIGN) {
        // SAFETY: the caller passes what `delp_alloc` returned for this layout.
        unsafe { dealloc(data, layout) }
    }
}

// The offsets in `delp.mjs`.
const _: () = {
    assert!(size_of::<delp_config>() == 96);
    assert!(offset_of!(delp_config, symbol_size) == 0);
    assert!(offset_of!(delp_config, field_bits) == 4);
    assert!(offset_of!(delp_config, window) == 8);
    assert!(offset_of!(delp_config, strategy) == 12);
    assert!(offset_of!(delp_config, evict_oldest) == 16);
    assert!(offset_of!(delp_config, fec_numer) == 20);
    assert!(offset_of!(delp_config, fec_denom) == 24);
    assert!(offset_of!(delp_config, pacing) == 28);
    assert!(offset_of!(delp_config, trim) == 32);
    assert!(offset_of!(delp_config, min_rate) == 40);
    assert!(offset_of!(delp_config, forget_silent_after_us) == 48);
    assert!(offset_of!(delp_config, max_wait_us) == 56);
    assert!(offset_of!(delp_config, max_message_len) == 64);
    assert!(offset_of!(delp_config, unordered) == 68);
    assert!(offset_of!(delp_config, join_late) == 72);
    assert!(offset_of!(delp_config, feedback_wait_us) == 80);
    assert!(offset_of!(delp_config, feedback_seed) == 88);
    assert!(size_of::<delp_message>() == 8);
    assert!(offset_of!(delp_message, data) == 0);
    assert!(offset_of!(delp_message, len) == 4);
    assert!(size_of::<delp_stats>() == 48);
    assert!(offset_of!(delp_stats, received) == 0);
    assert!(offset_of!(delp_stats, recovered) == 8);
    assert!(offset_of!(delp_stats, lost) == 16);
    assert!(offset_of!(delp_stats, recovery_time_us) == 24);
    assert!(offset_of!(delp_stats, source_packets) == 32);
    assert!(offset_of!(delp_stats, coded_packets) == 40);
};
