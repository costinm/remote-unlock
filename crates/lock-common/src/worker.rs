//! Restart only services that can reconstruct their state from scratch.
use std::time::Duration;

pub fn supervise(
    name: &str,
    mut run: impl FnMut() -> anyhow::Result<()>,
    mut reset: impl FnMut(Duration) -> bool,
) {
    for delay in [1, 2, 4, 0] {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(&mut run)) {
            Ok(Ok(())) => return,
            Ok(Err(e)) => crate::log_error!("{name}: {e:#}"),
            Err(_) => crate::log_error!("{name}: worker panicked"),
        }
        if !reset(Duration::from_secs(delay)) || delay == 0 {
            return;
        }
    }
}

#[test]
fn retries_are_bounded_and_stop_on_success() {
    for success in [2, 5] {
        let mut calls = 0;
        let mut delays = Vec::new();
        supervise(
            "test",
            || {
                calls += 1;
                if calls == 1 {
                    panic!("injected failure");
                }
                anyhow::ensure!(calls == success, "offline");
                Ok(())
            },
            |d| {
                delays.push(d.as_secs());
                true
            },
        );
        assert_eq!(calls, success.min(4));
        assert_eq!(delays, [1, 2, 4, 0][..if success == 2 { 1 } else { 4 }]);
    }
}
