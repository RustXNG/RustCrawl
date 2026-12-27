/// Completes queued writes even if Tokio shuts down before the worker starts.
pub(crate) fn schedule(write: impl FnOnce() + Send + 'static) {
    let Ok(rt) = tokio::runtime::Handle::try_current() else {
        return write();
    };

    struct Pending<F: FnOnce()>(Option<F>);

    impl<F: FnOnce()> Drop for Pending<F> {
        fn drop(&mut self) {
            if let Some(write) = self.0.take() {
                write();
            }
        }
    }

    let pending = Pending(Some(write));
    rt.spawn_blocking(move || drop(pending));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn writes_once_even_when_the_runtime_has_stopped() {
        for stopped in [false, true] {
            let mut rt = Some(
                tokio::runtime::Builder::new_current_thread()
                    .build()
                    .unwrap(),
            );
            let handle = rt.as_ref().unwrap().handle().clone();
            if stopped {
                drop(rt.take());
            }
            let (tx, rx) = mpsc::channel();
            {
                let _guard = handle.enter();
                schedule(move || tx.send(1).unwrap());
            }
            drop(rt);
            assert_eq!(rx.into_iter().collect::<Vec<_>>(), [1]);
        }
    }
}
