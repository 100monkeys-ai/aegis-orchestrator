// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! How the daemon stops (ADR-152 D5.9).
//!
//! On the stop signal the listener closes, so no new request reaches this
//! node, and the drain begins at once, beside the requests still open: both
//! share one time. A followed event stream ends once the drain is over, and
//! its client follows on at another node; it would otherwise stay open for
//! as long as the run it follows. What is still open when the time is up is
//! left behind.

use std::future::{Future, IntoFuture};
use std::net::SocketAddr;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::header::CONTENT_TYPE;
use axum::middleware::{from_fn_with_state, Next};
use axum::response::Response;
use axum::Router;
use futures::StreamExt;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::time::{timeout_at, Instant};
use tracing::{info, warn};

/// Serve `app` on `listener` until `signal`, then stop within `share`:
/// `drain` is given that time, and the requests still open have the same.
pub(crate) async fn serve_until_stopped<D, F>(
    listener: TcpListener,
    app: Router,
    signal: impl Future<Output = ()> + Send + 'static,
    share: Duration,
    drain: D,
) -> std::io::Result<()>
where
    D: FnOnce(Duration) -> F,
    F: Future<Output = ()>,
{
    let (stop, stopping) = watch::channel(false);
    let (end_streams, drained) = watch::channel(false);
    let app = app.layer(from_fn_with_state(drained, end_stream_when_drained));
    // Each request carries its socket peer (`ConnectInfo`): the token
    // exchange keys its refusals on the address core can trust.
    let server = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(is_set(stopping))
    .into_future();
    tokio::pin!(server);
    tokio::select! {
        served = &mut server => return served,
        () = signal => {}
    }

    info!(share_secs = share.as_secs(), "Daemon stopping");
    let deadline = Instant::now() + share;
    stop.send_replace(true);
    let work = async {
        drain(share).await;
        end_streams.send_replace(true);
    };
    let (served, ()) = tokio::join!(timeout_at(deadline, &mut server), work);
    match served {
        Ok(served) => served,
        Err(_) => {
            warn!(
                share_secs = share.as_secs(),
                "Requests were still open when the stop time was up; they are cut off"
            );
            Ok(())
        }
    }
}

/// Wait until `flag` is set, or its sender is gone.
async fn is_set(mut flag: watch::Receiver<bool>) {
    let _ = flag.wait_for(|set| *set).await;
}

/// Break off an event stream once this node is drained.
///
/// It ends in an error, not as a finished answer, so its client knows that
/// there is more and asks for it again.
async fn end_stream_when_drained(
    State(drained): State<watch::Receiver<bool>>,
    request: Request,
    next: Next,
) -> Response {
    let response = next.run(request).await;
    let is_event_stream = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/event-stream"));
    if !is_event_stream {
        return response;
    }
    let (parts, body) = response.into_parts();
    let stream = async_stream::stream! {
        let mut events = body.into_data_stream();
        let drained = is_set(drained);
        tokio::pin!(drained);
        loop {
            // What the stream already holds goes out first.
            let next = tokio::select! {
                biased;
                event = events.next() => event,
                () = &mut drained => {
                    Some(Err(axum::Error::new(std::io::Error::other("this node is stopping"))))
                }
            };
            let Some(event) = next else { break };
            let failed = event.is_err();
            yield event;
            if failed {
                break;
            }
        }
    };
    Response::from_parts(parts, Body::from_stream(stream))
}

#[cfg(test)]
mod tests {
    use super::serve_until_stopped;
    use axum::response::sse::{Event, Sse};
    use axum::routing::get;
    use axum::Router;
    use std::convert::Infallible;
    use std::future::Future;
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use tokio::net::TcpListener;
    use tokio::sync::{oneshot, watch, Notify};
    use tokio::task::JoinHandle;

    /// The drain time production has (`cluster.membership.drain_timeout_secs`).
    const SHARE: Duration = Duration::from_secs(25);
    /// Far under [`SHARE`], and enough for a slow machine.
    const QUICK: Duration = Duration::from_secs(5);

    struct Node {
        addr: SocketAddr,
        stop: oneshot::Sender<()>,
        serving: JoinHandle<std::io::Result<()>>,
    }

    async fn node<D, F>(app: Router, share: Duration, drain: D) -> Node
    where
        D: FnOnce(Duration) -> F + Send + 'static,
        F: Future<Output = ()> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        let signal = async move {
            let _ = stopped.await;
        };
        let serving = tokio::spawn(serve_until_stopped(listener, app, signal, share, drain));
        Node {
            addr,
            stop,
            serving,
        }
    }

    impl Node {
        /// Stop the node; how long it took, or a failure after 10 s.
        async fn stop(self) -> Duration {
            let began = Instant::now();
            self.stop.send(()).unwrap();
            tokio::time::timeout(Duration::from_secs(10), self.serving)
                .await
                .expect("the node did not stop within 10 s")
                .unwrap()
                .unwrap();
            began.elapsed()
        }
    }

    /// `/follow` sends what `events` holds and each later value, and never
    /// ends by itself, as the stream of a run that goes on.
    fn followed(events: watch::Receiver<&'static str>) -> Router {
        Router::new().route(
            "/follow",
            get(move || {
                let mut events = events.clone();
                async move {
                    Sse::new(async_stream::stream! {
                        loop {
                            let event = *events.borrow_and_update();
                            yield Ok::<_, Infallible>(Event::default().data(event));
                            if events.changed().await.is_err() {
                                std::future::pending::<()>().await;
                            }
                        }
                    })
                }
            }),
        )
    }

    #[tokio::test]
    async fn a_stop_with_nothing_open_is_quick() {
        let node = node(Router::new(), SHARE, |_| async {}).await;
        assert!(node.stop().await < QUICK);
    }

    #[tokio::test]
    async fn an_open_event_stream_does_not_hold_the_stop() {
        let (_events, seen) = watch::channel("started");
        let node = node(followed(seen), SHARE, |_| async {}).await;
        let mut stream = reqwest::get(format!("http://{}/follow", node.addr))
            .await
            .unwrap();
        assert_eq!(stream.chunk().await.unwrap().unwrap(), "data: started\n\n");

        assert!(node.stop().await < QUICK);
        assert!(
            stream.chunk().await.is_err(),
            "the client takes the broken stream for a finished one"
        );
    }

    /// A run left at the end of the drain is ended there, for another node to
    /// take; whoever follows it here is told so before the stream ends.
    #[tokio::test]
    async fn what_the_drain_says_last_still_reaches_a_follower() {
        let (events, seen) = watch::channel("started");
        let node = node(followed(seen), SHARE, move |_| async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            events.send_replace("node_drained");
            tokio::time::sleep(Duration::from_millis(200)).await;
        })
        .await;
        let mut stream = reqwest::get(format!("http://{}/follow", node.addr))
            .await
            .unwrap();
        stream.chunk().await.unwrap().unwrap();

        assert!(node.stop().await < QUICK);
        assert_eq!(
            stream.chunk().await.unwrap().unwrap(),
            "data: node_drained\n\n"
        );
    }

    /// The drain does not wait for the open requests to end: here the open
    /// request ends only because the drain began.
    #[tokio::test]
    async fn the_drain_begins_at_the_signal_beside_an_open_request() {
        let (reached, draining) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let app = {
            let (reached, draining) = (reached.clone(), draining.clone());
            Router::new().route(
                "/work",
                get(move || async move {
                    reached.notify_one();
                    draining.notified().await;
                    "done"
                }),
            )
        };
        let (told, given) = oneshot::channel();
        let node = node(app, SHARE, move |share| async move {
            told.send(share).unwrap();
            draining.notify_one();
        })
        .await;
        let request = tokio::spawn(reqwest::get(format!("http://{}/work", node.addr)));
        reached.notified().await;

        assert!(node.stop().await < QUICK);
        assert_eq!(given.await.unwrap(), SHARE);
        let answer = request.await.unwrap().unwrap();
        assert_eq!(answer.text().await.unwrap(), "done");
    }

    #[tokio::test]
    async fn an_open_request_and_the_drain_share_one_time() {
        let share = Duration::from_secs(1);
        let reached = Arc::new(Notify::new());
        let app = {
            let reached = reached.clone();
            Router::new().route(
                "/work",
                get(move || async move {
                    reached.notify_one();
                    std::future::pending::<()>().await;
                }),
            )
        };
        let node = node(app, share, tokio::time::sleep).await;
        let _request = tokio::spawn(reqwest::get(format!("http://{}/work", node.addr)));
        reached.notified().await;

        let took = node.stop().await;
        assert!(took >= share, "the open request was given {took:?}");
        assert!(took < share * 2, "one after the other: {took:?}");
    }
}
