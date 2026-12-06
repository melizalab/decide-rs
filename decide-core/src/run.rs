use super::ComponentCollection;
use anyhow::Context as AnyhowContext;
use decide_protocol::{PUB_ENDPOINT, REQ_ENDPOINT};
use futures::{FutureExt, SinkExt, Stream, StreamExt};
use std::time::{Duration, Instant};
use tmq::{publish::Publish, Context, Multipart};
use tokio::task::JoinError;
pub use tokio_util::sync::CancellationToken;

/// How long ZeroMQ may keep trying to deliver queued messages after a socket closes.
const SOCKET_LINGER_MS: i32 = 1000;
/// How long the publisher keeps sending queued state updates once it is stopped.
const PUB_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);

/// Runs the controller until `shutdown` is cancelled or the controller fails.
///
/// Shutdown happens in order: the controller stops accepting requests, shuts down
/// every component, then publishes any state updates that were already queued and
/// closes the publisher. If the publisher fails, the controller shuts down the same
/// way. Returns an error if either task failed or a component did not shut down.
pub async fn launch_decide<S>(
    components: ComponentCollection,
    state_stream: S,
    shutdown: CancellationToken,
) -> anyhow::Result<()>
where
    S: Stream<Item = Multipart> + Unpin + Send + 'static,
{
    let stop_requests = shutdown.child_token();
    let stop_pubs = CancellationToken::new();
    let mut pubs = tokio::spawn(process_pubs(state_stream, stop_pubs.clone()));
    let mut requests = tokio::spawn(process_requests(components, stop_requests.clone()));

    let (request_result, pub_result) = tokio::select! {
        result = &mut requests => {
            // Components have shut down, so publish what they queued and stop.
            stop_pubs.cancel();
            (result, pubs.await)
        }
        result = &mut pubs => {
            stop_requests.cancel();
            (requests.await, result)
        }
    };
    let request_result = task_result(request_result).context("request handling failed");
    let pub_result = task_result(pub_result).context("state publishing failed");
    if let (Err(_), Err(error)) = (&request_result, &pub_result) {
        // Only the request error is returned, so log the publisher's here.
        error!("{:#}", error);
    }
    request_result.and(pub_result)?;
    info!("controller shut down");
    Ok(())
}

fn task_result(result: Result<anyhow::Result<()>, JoinError>) -> anyhow::Result<()> {
    result.map_err(anyhow::Error::from).and_then(|r| r)
}

async fn process_pubs<S>(mut state_stream: S, stop: CancellationToken) -> anyhow::Result<()>
where
    S: Stream<Item = Multipart> + Unpin + Send + 'static,
{
    let mut publish_sock = tmq::publish(&Context::new())
        .set_linger(SOCKET_LINGER_MS)
        .bind(PUB_ENDPOINT)?;
    loop {
        let state_update = tokio::select! {
            _ = stop.cancelled() => break,
            state_update = state_stream.next() => state_update,
        };
        let Some(state_update) = state_update else {
            return Ok(());
        };
        publish(&mut publish_sock, state_update).await?;
    }
    // Send updates that were already queued when the publisher was stopped, such as
    // those sent by components while shutting down.
    let deadline = Instant::now() + PUB_DRAIN_TIMEOUT;
    while Instant::now() < deadline {
        // `now_or_never` is None when no update is queued, and Some(None) when the
        // stream has ended.
        let Some(Some(state_update)) = state_stream.next().now_or_never() else {
            break;
        };
        publish(&mut publish_sock, state_update).await?;
    }
    Ok(())
}

async fn publish(publish_sock: &mut Publish, state_update: Multipart) -> anyhow::Result<()> {
    trace!(
        "sending pub message {:?} on topic {:?}",
        &state_update,
        std::str::from_utf8(state_update.iter().next().unwrap()).unwrap()
    );
    publish_sock.send(state_update).await?;
    trace!("pub message sent");
    Ok(())
}

/// Serves requests until `stop` is cancelled or the socket fails, then shuts down
/// the components.
async fn process_requests(
    mut components: ComponentCollection,
    stop: CancellationToken,
) -> anyhow::Result<()> {
    let served = serve_requests(&mut components, &stop).await;
    info!("shutting down components");
    let shut_down = components.shutdown().await;
    served.and(shut_down)
}

async fn serve_requests(
    components: &mut ComponentCollection,
    stop: &CancellationToken,
) -> anyhow::Result<()> {
    let mut router_sock = tmq::router(&Context::new())
        .set_linger(SOCKET_LINGER_MS)
        .bind(REQ_ENDPOINT)?;
    loop {
        let request = tokio::select! {
            _ = stop.cancelled() => return Ok(()),
            request = router_sock.next() => request,
        };
        let Some(request) = request else {
            return Ok(());
        };
        let reply = components.dispatch(request?).await;
        router_sock.send(reply).await?;
    }
}
