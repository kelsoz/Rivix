//! 单轮捕获：同一前台任务内轮询所有屏幕，不跨线程传递平台句柄。
use std::{
    future::{Future, poll_fn},
    sync::{Arc, Mutex},
    task::{Poll, Waker},
};

/// 全部完成或共用预算到期时返回。输出按输入顺序，None 表示超时。
/// 完成即释放对应任务；超时返回时同时释放所有仍在等待的流。
pub(crate) async fn collect_until<F: Future>(
    jobs: impl IntoIterator<Item = F>,
    deadline: impl Future<Output = ()>,
) -> Vec<Option<F::Output>> {
    collect_with_grace(jobs, deadline, |_| None::<std::future::Pending<()>>).await
}

/// Start a shorter grace period only after a usable frame. If no screen has
/// responded, keep waiting up to the overall deadline instead of failing early.
pub(super) async fn collect_with_grace<F: Future, G: Future<Output = ()>>(
    jobs: impl IntoIterator<Item = F>,
    deadline: impl Future<Output = ()>,
    mut start_grace: impl FnMut(&F::Output) -> Option<G>,
) -> Vec<Option<F::Output>> {
    let mut grace = None;
    let mut pending: Vec<_> = jobs.into_iter().map(|f| Some(Box::pin(f))).collect();
    let mut results: Vec<_> = (0..pending.len()).map(|_| None).collect();
    let mut deadline = std::pin::pin!(deadline);
    poll_fn(|cx| {
        let mut waiting = false;
        for (slot, result) in pending.iter_mut().zip(&mut results) {
            let Some(job) = slot else { continue };
            match job.as_mut().poll(cx) {
                Poll::Ready(value) => {
                    *slot = None;
                    if grace.is_none() {
                        grace = start_grace(&value).map(Box::pin);
                    }
                    *result = Some(value);
                }
                Poll::Pending => waiting = true,
            }
        }
        if !waiting
            || deadline.as_mut().poll(cx).is_ready()
            || grace
                .as_mut()
                .is_some_and(|timer| timer.as_mut().poll(cx).is_ready())
        {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
    results
}

/// 回调只提交首个有效帧。弱引用让超时后到达的回调不会持有帧或任务。
pub(super) fn first_frame<T>() -> (impl Fn(T), impl Future<Output = T>) {
    let state = Arc::new(Mutex::new((None, None::<Waker>)));
    let sender = Arc::downgrade(&state);
    let deliver = move |frame| {
        let Some(state) = sender.upgrade() else {
            return;
        };
        let wake = {
            let mut slot = state.lock().unwrap();
            slot.0 = Some(frame);
            slot.1.take()
        };
        if let Some(waker) = wake {
            waker.wake();
        }
    };
    let receive = poll_fn(move |cx| {
        let mut slot = state.lock().unwrap();
        if let Some(frame) = slot.0.take() {
            Poll::Ready(frame)
        } else {
            slot.1 = Some(cx.waker().clone());
            Poll::Pending
        }
    });
    (deliver, receive)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        future::pending,
        rc::Rc,
        sync::atomic::{AtomicBool, Ordering},
        task::{Context, Wake},
    };

    #[derive(Default)]
    struct Signal(AtomicBool);
    impl Wake for Signal {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[test]
    fn reverse_arrivals_wake_but_do_not_reorder_displays() {
        let (a, first) = first_frame();
        let (b, second) = first_frame();
        b(2);
        let signal = Arc::new(Signal::default());
        let waker = Waker::from(signal.clone());
        let mut cx = Context::from_waker(&waker);
        let mut batch = std::pin::pin!(collect_until([first, second], pending()));
        assert!(batch.as_mut().poll(&mut cx).is_pending());
        std::thread::spawn(move || a(1)).join().unwrap();
        assert!(signal.0.load(Ordering::SeqCst));
        assert_eq!(
            batch.as_mut().poll(&mut cx),
            Poll::Ready(vec![Some(1), Some(2)])
        );
    }

    #[test]
    fn one_deadline_cancels_stalled_local_streams_and_keeps_successes() {
        let (elapsed, deadline) = first_frame();
        let (a, first) = first_frame();
        let (b, second) = first_frame();
        let (c, third) = first_frame();
        let handle = Rc::new(());
        let jobs = [first, second, third].into_iter().map(|rx| {
            let stream = handle.clone();
            async move {
                let _stream = stream;
                rx.await
            }
        });
        let mut cx = Context::from_waker(Waker::noop());
        let mut batch = std::pin::pin!(collect_until(jobs, deadline));
        b(2);
        assert!(batch.as_mut().poll(&mut cx).is_pending());
        assert_eq!(Rc::strong_count(&handle), 3);
        elapsed(());
        assert_eq!(
            batch.as_mut().poll(&mut cx),
            Poll::Ready(vec![None, Some(2), None])
        );
        assert_eq!(Rc::strong_count(&handle), 1);
        a(1);
        c(3);
    }

    #[test]
    fn interactive_grace_starts_only_after_a_success() {
        let (failed, first) = first_frame();
        let (passed, second) = first_frame();
        let (_stalled, third) = first_frame();
        let (elapsed, grace) = first_frame();
        let mut grace = Some(grace);
        let mut batch = std::pin::pin!(collect_with_grace(
            [first, second, third],
            pending(),
            |result: &Result<u8, ()>| result.is_ok().then(|| grace.take()).flatten(),
        ));
        let mut cx = Context::from_waker(Waker::noop());
        failed(Err(()));
        elapsed(());
        assert!(batch.as_mut().poll(&mut cx).is_pending());
        passed(Ok(2));
        assert_eq!(
            batch.as_mut().poll(&mut cx),
            Poll::Ready(vec![Some(Err(())), Some(Ok(2)), None])
        );
    }
}
