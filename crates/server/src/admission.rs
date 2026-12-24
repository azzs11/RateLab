//! Tower middleware that lets callers wait for a place in the backend, fairly.
//!
//! [`AdmissionLayer`] puts an [`AdmissionController`] in front of a route. A request
//! that finds the backend full waits briefly in its caller's own queue instead of being
//! turned away, and the free places are shared between callers, so one that sends far
//! too much cannot take them all. A request that waited too long gets
//! `503 Service Unavailable` without reaching the route.
//!
//! Callers are told apart as in the rate limit layer ([`caller_key`]). It takes the
//! place of a [`ConcurrencyLimitLayer`](crate::concurrency::ConcurrencyLimitLayer): it
//! has the same adaptive limits inside, learns from the same answers and sends the same
//! `x-drl-concurrency-limit` header.

use crate::concurrency::{LIMIT_HEADER, limit_value, overloaded};
use crate::layer::caller_key;
use axum::body::Body;
use axum::http::{HeaderName, Request, Response};
use ratelab::admission::{AdmissionController, QueueConfig, Slot, Verdict};
use ratelab::concurrency::{Completion, Concurrency};
use ratelab::{Clock, MonotonicClock, Nanos};
use std::collections::VecDeque;
use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::sync::oneshot;
use tower::{Layer, Service};

struct Shared {
    room: AdmissionController<oneshot::Sender<Place>>,
    clock: Arc<dyn Clock>,
    max_wait: Duration,
}

impl Shared {
    fn arrive(self: &Arc<Self>, caller: &str) -> oneshot::Receiver<Place> {
        let (tx, rx) = oneshot::channel();
        let verdicts = self.room.arrive(self.clock.now(), caller, 1, tx);
        self.act_on(verdicts);
        rx
    }

    fn finish(self: &Arc<Self>, slot: Slot, started: Nanos, completion: Completion) {
        let now = self.clock.now();
        let took = now.saturating_since(started);
        let verdicts = self.room.finish(slot, now, took, completion);
        self.act_on(verdicts);
    }

    /// Wakes the admitted requests. Dropping a shed one's sender tells it that it was shed.
    fn act_on(self: &Arc<Self>, verdicts: Vec<Verdict<oneshot::Sender<Place>>>) {
        let mut verdicts = VecDeque::from(verdicts);
        while let Some(verdict) = verdicts.pop_front() {
            let Verdict::Admit { item, slot } = verdict else {
                continue;
            };
            let now = self.clock.now();
            let place = Place {
                shared: Arc::clone(self),
                started: now,
                slot: Some(slot),
            };
            // Nobody is waiting any more (the client left, or gave up): the next one can
            // have the slot. A loop, because there may be many of these in a row.
            if let Err(mut place) = item.send(place)
                && let Some(slot) = place.slot.take()
            {
                verdicts.extend(
                    self.room
                        .finish(slot, now, Duration::ZERO, Completion::Ignored),
                );
            }
        }
    }
}

/// A place in the backend. Given back when dropped, if not before.
struct Place {
    shared: Arc<Shared>,
    started: Nanos,
    slot: Option<Slot>,
}

impl Place {
    fn finish(mut self, completion: Completion) {
        if let Some(slot) = self.slot.take() {
            self.shared.finish(slot, self.started, completion);
        }
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        if let Some(slot) = self.slot.take() {
            self.shared.finish(slot, self.started, Completion::Ignored);
        }
    }
}

/// Queues and admits the requests of the wrapped service.
#[derive(Clone)]
pub struct AdmissionLayer {
    shared: Arc<Shared>,
}

impl AdmissionLayer {
    /// A layer that lets `limit` requests run, with the real clock.
    pub fn new(limit: Concurrency, queue: QueueConfig) -> Self {
        Self::with_clock(limit, queue, Arc::new(MonotonicClock::new()))
    }

    /// The same with any `clock`. How long a request is kept waiting is still measured by
    /// Tokio's timer.
    pub fn with_clock(limit: Concurrency, queue: QueueConfig, clock: Arc<dyn Clock>) -> Self {
        Self {
            shared: Arc::new(Shared {
                room: AdmissionController::new(limit, queue),
                clock,
                max_wait: queue.max_wait,
            }),
        }
    }

    /// `(running, waiting)` requests.
    pub fn load(&self) -> (usize, usize) {
        (self.shared.room.inflight(), self.shared.room.queued())
    }
}

impl<S> Layer<S> for AdmissionLayer {
    type Service = Admission<S>;

    fn layer(&self, inner: S) -> Self::Service {
        Admission {
            inner,
            shared: Arc::clone(&self.shared),
        }
    }
}

/// The service produced by [`AdmissionLayer`].
#[derive(Clone)]
pub struct Admission<S> {
    inner: S,
    shared: Arc<Shared>,
}

impl<S> Service<Request<Body>> for Admission<S>
where
    S: Service<Request<Body>, Response = Response<Body>, Error = Infallible>
        + Clone
        + Send
        + 'static,
    S::Future: Send + 'static,
{
    type Response = Response<Body>;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Response<Body>, Infallible>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: Request<Body>) -> Self::Future {
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        let shared = Arc::clone(&self.shared);
        Box::pin(async move {
            let limit = shared.room.limit();
            let place = shared.arrive(&caller_key(&request));
            let Ok(Ok(place)) = tokio::time::timeout(shared.max_wait, place).await else {
                metrics::counter!("drl_admission_total", "outcome" => "shed").increment(1);
                return Ok(overloaded(limit));
            };
            let mut response = inner.call(request).await?;
            let (completion, outcome) = if response.status().is_server_error() {
                (Completion::Dropped, "dropped")
            } else {
                (Completion::Success, "ok")
            };
            place.finish(completion);
            metrics::counter!("drl_admission_total", "outcome" => outcome).increment(1);
            metrics::gauge!("drl_admission_waiting").set(shared.room.queued() as f64);
            response
                .headers_mut()
                .insert(HeaderName::from_static(LIMIT_HEADER), limit_value(limit));
            Ok(response)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::http::StatusCode;
    use axum::routing::get;
    use ratelab::admission::Order;
    use std::sync::Mutex;
    use tokio::task::{JoinHandle, yield_now};
    use tower::ServiceExt;

    /// A route that notes who is being served and holds each request for 10 ms.
    fn app(layer: &AdmissionLayer) -> (Router, Arc<Mutex<Vec<String>>>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let l = Arc::clone(&log);
        let route = get(move |request: Request<Body>| {
            l.lock().unwrap().push(caller_key(&request));
            async {
                tokio::time::sleep(Duration::from_millis(10)).await;
                "done"
            }
        });
        (Router::new().route("/", route).layer(layer.clone()), log)
    }

    fn send(app: &Router, caller: &str) -> JoinHandle<StatusCode> {
        let request = Request::builder()
            .uri("/")
            .header("x-api-key", caller)
            .body(Body::empty())
            .unwrap();
        let app = app.clone();
        tokio::spawn(async move { app.oneshot(request).await.unwrap().status() })
    }

    // Tokio's paused clock: timers advance instantly, nothing really sleeps.
    #[tokio::test(start_paused = true)]
    async fn a_quiet_caller_does_not_wait_behind_a_loud_one() {
        let layer = AdmissionLayer::new(
            Concurrency::Fixed(1),
            QueueConfig {
                order: Order::FairRequests,
                ..QueueConfig::default()
            },
        );
        let (app, log) = app(&layer);
        let mut calls: Vec<_> = (0..5).map(|_| send(&app, "loud")).collect();
        yield_now().await;
        calls.push(send(&app, "quiet"));
        yield_now().await;
        assert_eq!(layer.load(), (1, 5));
        for c in calls {
            assert_eq!(c.await.unwrap(), StatusCode::OK);
        }
        assert_eq!(log.lock().unwrap()[1], "quiet");
        assert_eq!(layer.load(), (0, 0));
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_too_long_is_a_503_and_leaves_nothing_behind() {
        let layer = AdmissionLayer::new(
            Concurrency::Fixed(1),
            QueueConfig {
                max_wait: Duration::from_millis(5),
                ..QueueConfig::default()
            },
        );
        let (app, log) = app(&layer);
        let first = send(&app, "a");
        yield_now().await;
        // Many more than one, to check that skipping them does not recurse.
        let late: Vec<_> = (0..900).map(|_| send(&app, "a")).collect();
        for c in late {
            assert_eq!(c.await.unwrap(), StatusCode::SERVICE_UNAVAILABLE);
        }
        assert_eq!(first.await.unwrap(), StatusCode::OK);
        assert_eq!(log.lock().unwrap().len(), 1, "a late one reached the route");
        assert_eq!(layer.load(), (0, 0));
        assert_eq!(send(&app, "b").await.unwrap(), StatusCode::OK);
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancelled_request_gives_its_place_to_the_next() {
        let layer = AdmissionLayer::new(Concurrency::Fixed(1), QueueConfig::default());
        let (app, _) = app(&layer);
        let running = send(&app, "a");
        yield_now().await;
        let leaves = send(&app, "a");
        let stays = send(&app, "a");
        yield_now().await;
        assert_eq!(layer.load(), (1, 2));
        leaves.abort(); // while waiting
        running.abort(); // while running
        assert_eq!(stays.await.unwrap(), StatusCode::OK);
        assert_eq!(layer.load(), (0, 0));
    }
}
