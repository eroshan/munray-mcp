use std::{
    cell::Cell,
    time::{Duration, Instant},
};

thread_local! {
    static ACTIVE: Cell<Option<Instant>> = const { Cell::new(None) };
}

pub(crate) struct Guard(Option<Instant>);

pub(crate) fn enter(timeout: Option<Duration>) -> Guard {
    let deadline = timeout.map(|timeout| Instant::now() + timeout);
    Guard(ACTIVE.replace(deadline))
}

/// Capture the caller's absolute deadline so work moved to another thread
/// retains the same budget rather than receiving a fresh one.
pub(crate) fn snapshot() -> Option<Instant> {
    ACTIVE.with(Cell::get)
}

/// Enter a deadline captured by [`snapshot`].
pub(crate) fn enter_snapshot(deadline: Option<Instant>) -> Guard {
    Guard(ACTIVE.replace(deadline))
}

/// Give a transport one budget shared by authorization, execution, and retries.
pub(crate) fn enter_transport(timeout_secs: Option<f64>) -> Result<Guard, &'static str> {
    transport_deadline(timeout_secs).map(|deadline| enter_snapshot(Some(deadline)))
}

pub(crate) fn transport_deadline(timeout_secs: Option<f64>) -> Result<Instant, &'static str> {
    let active = snapshot();
    let requested = timeout_secs
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
        .map(Duration::try_from_secs_f64)
        .transpose()
        .map_err(|_| "transport timeout is out of range")?;
    let deadline = match (active, requested) {
        (Some(deadline), None) => deadline,
        (active, requested) => {
            let timeout = requested.unwrap_or(Duration::from_secs(60));
            let requested = Instant::now()
                .checked_add(timeout)
                .ok_or("transport timeout is out of range")?;
            active.map_or(requested, |deadline| deadline.min(requested))
        }
    };
    Ok(deadline)
}

pub(crate) fn effective(requested: Duration) -> Option<Duration> {
    ACTIVE.with(|active| match active.get() {
        Some(deadline) => deadline
            .checked_duration_since(Instant::now())
            .map(|remaining| remaining.min(requested)),
        None => Some(requested),
    })
}

/// Whether the deadline inherited by this synchronous callback has elapsed.
pub(crate) fn expired() -> bool {
    ACTIVE.with(|active| {
        active
            .get()
            .is_some_and(|deadline| Instant::now() >= deadline)
    })
}

impl Drop for Guard {
    fn drop(&mut self) {
        ACTIVE.set(self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_uses_the_caller_deadline_or_its_own_shorter_limit() {
        let fallback = transport_deadline(None).unwrap();
        assert!(fallback.saturating_duration_since(Instant::now()) <= Duration::from_secs(60));

        let caller = Instant::now() + Duration::from_secs(90);
        let _caller = enter_snapshot(Some(caller));
        assert_eq!(transport_deadline(None), Ok(caller));
        assert_eq!(transport_deadline(Some(120.0)), Ok(caller));
        {
            let _transport = enter_transport(Some(75.0)).unwrap();
            let transport = snapshot().unwrap();
            assert!(transport < caller);
            assert!(transport.saturating_duration_since(Instant::now()) > Duration::from_secs(60));
            assert_eq!(transport_deadline(None), Ok(transport));
        }
        assert_eq!(snapshot(), Some(caller));
    }
}
