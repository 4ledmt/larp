//! Environment-variable feature flags for GPU CPU-overhead optimizations.
//! Every optimization defaults to ON; set `<FLAG>=0` or `<FLAG>=off` to
//! disable it for A/B testing without rebuilding.

use std::sync::OnceLock;

#[inline]
pub(crate) fn env_bool(cell: &OnceLock<bool>, var: &str, label: &str) -> bool {
    *cell.get_or_init(|| {
        let on = flag_on(std::env::var_os(var).as_deref());
        tracing::info!(on, "perf: {label} ({var})");
        on
    })
}

/// Whether a flag's value leaves its optimization on: unset, or anything but
/// `0` / `off`. The value is trimmed first: `set LARP_OPT_COPY_BATCH=0 ` in a
/// `.cmd` keeps the space, and the switch must still turn the path off.
fn flag_on(value: Option<&std::ffi::OsStr>) -> bool {
    value
        .and_then(|v| v.to_str())
        .map(str::trim)
        .is_none_or(|v| v != "0" && !v.eq_ignore_ascii_case("off"))
}

#[inline]
pub(crate) fn fast_heap_tables() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "LARP_FAST_HEAP_TABLES", "fast heap table cache")
}

#[inline]
pub(crate) fn opt_copy_batch() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "LARP_OPT_COPY_BATCH", "copy-upload batching & coalescing")
}

#[inline]
pub(crate) fn opt_view_mirror() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "LARP_OPT_VIEW_MIRROR", "descriptor view mirror fast path")
}

#[inline]
pub(crate) fn opt_list_reuse() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "LARP_OPT_LIST_REUSE", "command-list reset/recycle fast path")
}

#[inline]
pub(crate) fn opt_release_held() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(
        &ON,
        "LARP_OPT_RELEASE_HELD",
        "non-blocking release_held + bounded COM reaper",
    )
}

/// Like [`env_bool`], for paths that stay off unless asked for: on only
/// with `1`, `on`, `true` or `yes` (trimmed, any case).
#[inline]
pub(crate) fn env_opt_in(cell: &OnceLock<bool>, var: &str, label: &str) -> bool {
    *cell.get_or_init(|| {
        let on = opt_in_on(std::env::var_os(var).as_deref());
        tracing::info!(on, "perf: {label} ({var}, off unless set to 1)");
        on
    })
}

fn opt_in_on(value: Option<&std::ffi::OsStr>) -> bool {
    value.and_then(|v| v.to_str()).map(str::trim).is_some_and(|v| {
        v == "1" || v.eq_ignore_ascii_case("on") || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes")
    })
}

/// `LARP_SUBMIT_SPLIT=1`: the host graphics and compute queues' waits,
/// list executions and signals go out on a thread of their own, in the
/// order they are asked for (`crate::emit`). Off by default.
#[inline]
pub(crate) fn submit_split() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_opt_in(&ON, "LARP_SUBMIT_SPLIT", "queue operations on an emitter thread")
}

/// `LARP_HEAP_SPAN_CACHE=1`: the heap buffer views pass keeps its
/// per-copy spans published between passes and skips unchanged slots
/// (`crate::draw::State::heap_buffers`). Off by default.
#[inline]
pub(crate) fn heap_span_cache() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_opt_in(&ON, "LARP_HEAP_SPAN_CACHE", "heap buffer views pass span cache")
}

/// `LARP_FAST_BIND=1`: a bind that finds a root view as the last bind of
/// the same list left it reuses the answer (`crate::draw`). Off by
/// default.
#[inline]
pub(crate) fn fast_bind() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_opt_in(&ON, "LARP_FAST_BIND", "root view reuse in the bind path")
}

#[cfg(test)]
mod tests {
    use super::{flag_on, opt_in_on};

    #[test]
    fn opt_in_flags_stay_off_unless_asked_for() {
        assert!(!opt_in_on(None));
        for v in ["", "0", "off", "no", "2", "enable"] {
            assert!(!opt_in_on(Some(OsStr::new(v))), "{v:?} should leave the flag off");
        }
        for v in ["1", " 1 ", "on", "ON", "true", "Yes", "1\r\n"] {
            assert!(opt_in_on(Some(OsStr::new(v))), "{v:?} should turn the flag on");
        }
    }
    use std::ffi::OsStr;

    #[test]
    fn unset_or_other_values_leave_the_optimization_on() {
        assert!(flag_on(None));
        assert!(flag_on(Some(OsStr::new("1"))));
        assert!(flag_on(Some(OsStr::new("on"))));
        assert!(flag_on(Some(OsStr::new(""))));
    }

    #[test]
    fn zero_or_off_turn_it_off_even_with_spaces() {
        for v in ["0", "off", "OFF", "Off", "0 ", " 0", "off ", "\t0\r\n"] {
            assert!(
                !flag_on(Some(OsStr::new(v))),
                "{v:?} should turn the flag off"
            );
        }
    }
}
