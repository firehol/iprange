//! Test-only process crash points.

#[cfg(test)]
pub(crate) fn crash(point: &'static str) {
    if std::env::var_os("IPRANGE_V4_TEST_CRASH_AT").as_deref() == Some(point.as_ref()) {
        unsafe { libc::_exit(86) }
    }
}

#[cfg(not(test))]
#[inline(always)]
pub(crate) fn crash(_point: &'static str) {}

#[cfg(test)]
std::thread_local! {
    pub(crate) static TRIM_FAILURE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) fn trim_failure(after: bool) -> bool {
    TRIM_FAILURE.with(|fail| fail.get() == Some(after))
}
