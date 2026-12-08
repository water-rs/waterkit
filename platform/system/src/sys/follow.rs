//! Connectivity changes for platforms whose listener only signals that
//! something changed: each signal re-reads the current state.

use core::future::Future;
use core::pin::Pin;

use futures::{Stream, StreamExt, stream};

use crate::{ConnectivityInfo, SystemError};

enum State<W, S> {
    /// The listener is not registered yet.
    Start(W),
    /// The listener runs; the next signal triggers a read.
    Running(Pin<Box<S>>),
    Done,
}

/// Registers the listener `watch` resolves to, reads the current state, then
/// reads again on every signal. A failure ends the stream after its error.
///
/// The listener is registered before the first read, so a change between the
/// two is never missed.
pub fn follow<W, S, R, F>(
    watch: W,
    read: R,
) -> impl Stream<Item = Result<ConnectivityInfo, SystemError>> + Send + 'static
where
    W: Future<Output = Result<S, SystemError>> + Send + 'static,
    S: Stream<Item = Result<(), SystemError>> + Send + 'static,
    R: Fn() -> F + Send + 'static,
    F: Future<Output = Result<ConnectivityInfo, SystemError>> + Send,
{
    stream::unfold(
        (State::<W, S>::Start(watch), read),
        |(state, read)| async move {
            let (item, next) = match state {
                State::Start(watch) => match watch.await {
                    Ok(signals) => {
                        let current = read().await;
                        let next = if current.is_ok() {
                            State::Running(Box::pin(signals))
                        } else {
                            State::Done
                        };
                        (current, next)
                    }
                    Err(error) => (Err(error), State::Done),
                },
                State::Running(mut signals) => match signals.next().await? {
                    Ok(()) => {
                        let current = read().await;
                        let next = if current.is_ok() {
                            State::Running(signals)
                        } else {
                            State::Done
                        };
                        (current, next)
                    }
                    Err(error) => (Err(error), State::Done),
                },
                State::Done => return None,
            };
            Some((item, (next, read)))
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ConnectionType;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn reads_once_up_front_and_once_per_signal() {
        let reads = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&reads);
        let signals = stream::iter([
            Ok(()),
            Ok(()),
            Err(SystemError::Platform("gone".into())),
            Ok(()),
        ]);
        let items: Vec<_> = futures::executor::block_on(
            follow(async move { Ok(signals) }, move || {
                counted.fetch_add(1, Ordering::SeqCst);
                async { Ok(ConnectivityInfo::new(ConnectionType::Wifi, true, None)) }
            })
            .collect(),
        );
        assert_eq!(items.len(), 4);
        assert!(items[..3].iter().all(Result::is_ok));
        assert!(items[3].is_err());
        assert_eq!(reads.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn a_failed_registration_is_the_only_item() {
        let items: Vec<_> = futures::executor::block_on(
            follow(
                async {
                    Err::<stream::Empty<Result<(), SystemError>>, _>(SystemError::Platform(
                        "no bus".into(),
                    ))
                },
                || async { Ok(ConnectivityInfo::new(ConnectionType::Wifi, true, None)) },
            )
            .collect(),
        );
        assert_eq!(items.len(), 1);
        assert!(items[0].is_err());
    }
}
