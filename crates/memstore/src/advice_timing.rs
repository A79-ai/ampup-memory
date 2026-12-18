//! Elapsed time of individual advice operations. A phase may run alongside another, or
//! outlive the hook's response. The request log shows their order, the histogram counts
//! each invocation even when it finishes after the response. Only fixed labels go here.

use prometheus::{HistogramOpts, HistogramTimer, HistogramVec};
use std::sync::LazyLock;

pub(crate) static SECONDS: LazyLock<HistogramVec> = LazyLock::new(|| {
    HistogramVec::new(
        HistogramOpts::new(
            "memstore_advice_phase_seconds",
            "Elapsed seconds in one advice operation, including waits and cancelled work",
        )
        .buckets(vec![
            0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.2, 0.4, 0.75, 1., 1.5, 2., 3., 5., 10., 30.,
        ]),
        &["phase"],
    )
    .expect("valid advice histogram")
});

pub(crate) struct Phase {
    _timer: HistogramTimer,
    end: &'static str,
}

impl Phase {
    pub(crate) fn start(name: &'static str, begin: &'static str, end: &'static str) -> Self {
        crate::phases::mark(begin);
        Self {
            _timer: SECONDS.with_label_values(&[name]).start_timer(),
            end,
        }
    }
}

impl Drop for Phase {
    fn drop(&mut self) {
        crate::phases::mark(self.end);
    }
}

/// Keep both marks static. The guard covers early returns, errors and dropped futures.
macro_rules! measure {
    ($name:literal, $work:expr $(,)?) => {{
        let _phase = $crate::advice_timing::Phase::start(
            $name,
            concat!("advice ", $name, " begin"),
            concat!("advice ", $name, " end"),
        );
        $work
    }};
}
pub(crate) use measure;
