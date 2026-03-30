use std::sync::atomic::{AtomicBool, Ordering};

static DEBUG_OUTPUT_ENABLED: AtomicBool = AtomicBool::new(false);

pub fn set_debug_output_enabled(enabled: bool) {
    DEBUG_OUTPUT_ENABLED.store(enabled, Ordering::Relaxed);
}

pub fn debug_output_enabled() -> bool {
    DEBUG_OUTPUT_ENABLED.load(Ordering::Relaxed)
}

#[macro_export]
macro_rules! debug_eprintln {
    ($($arg:tt)*) => {{
        if $crate::debug::debug_output_enabled() {
            eprintln!($($arg)*);
        }
    }};
}
