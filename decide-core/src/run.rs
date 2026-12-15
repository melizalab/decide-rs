use super::ComponentCollection;
use anyhow::Context as AnyhowContext;
use decide_protocol::{proto, StateUpdate, PUB_ENDPOINT, REQ_ENDPOINT};
use futures::{Sink, SinkExt, StreamExt};
use prost::Message;
use prost_types::Timestamp;
use tmq::{Context, Multipart};
use tokio::{sync::mpsc::UnboundedReceiver, task::JoinError};
pub use tokio_util::sync::CancellationToken;

/// How long ZeroMQ may keep trying to deliver queued messages after a socket closes.
const SOCKET_LINGER_MS: i32 = 1000;

/// Runs the controller until `shutdown` is cancelled or the controller fails.
///
/// Shutdown happens in order: the controller stops accepting requests, shuts down
/// every component, then publishes every state update already queued, including
/// those sent while components shut down, and closes the publisher. If the
/// publisher fails, the controller shuts down the same way. Returns an error if
/// either task failed or a component did not shut down.
pub async fn launch_decide(
    mut components: ComponentCollection,
    shutdown: CancellationToken,
) -> anyhow::Result<()> {
    // Serve nothing until every component has set up its hardware (#68).
    let started = tokio::select! {
        started = components.wait_until_started(crate::STARTUP_TIMEOUT) => started,
        _ = shutdown.cancelled() => {
            info!("interrupted while components were starting");
            Ok(())
        }
    };
    if started.is_err() || shutdown.is_cancelled() {
        info!("shutting down components");
        if let Err(error) = components.shutdown().await {
            // The start error says more, so return that.
            error!("{:#}", error);
        }
        return started;
    }
    let updates = components
        .take_state_updates()
        .context("the controller's state updates were already taken")?;
    let stop_requests = shutdown.child_token();
    let stop_pubs = CancellationToken::new();
    let mut pubs = tokio::spawn(process_pubs(updates, stop_pubs.clone()));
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

async fn process_pubs(
    updates: UnboundedReceiver<StateUpdate>,
    stop: CancellationToken,
) -> anyhow::Result<()> {
    let publish_sock = tmq::publish(&Context::new())
        .set_linger(SOCKET_LINGER_MS)
        .bind(PUB_ENDPOINT)?;
    publish_updates(updates, stop, publish_sock).await
}

/// Publishes state updates until `stop` is cancelled, then publishes every update
/// already queued and returns. Updates sent after that are dropped.
async fn publish_updates<S>(
    mut updates: UnboundedReceiver<StateUpdate>,
    stop: CancellationToken,
    mut sink: S,
) -> anyhow::Result<()>
where
    S: Sink<Multipart> + Unpin,
    S::Error: std::error::Error + Send + Sync + 'static,
{
    loop {
        let update = tokio::select! {
            _ = stop.cancelled() => break,
            update = updates.recv() => update,
        };
        // The queue ends early only if every component has dropped its sender.
        let Some(update) = update else {
            return Ok(());
        };
        sink.send(pub_message(update)).await?;
    }
    // Refuse new updates, but publish those already queued, such as updates that
    // components sent while shutting down. Closing ends the queue even if some
    // component task still holds a sender.
    updates.close();
    while let Some(update) = updates.recv().await {
        sink.send(pub_message(update)).await?;
    }
    Ok(())
}

/// Builds the message for a state update: the topic `state/<component>`, then a
/// `Pub` with the state and the time the component reported it.
fn pub_message(update: StateUpdate) -> Multipart {
    trace!("publishing state of {:?}", update.component);
    let topic = format!("state/{}", update.component.0);
    let body = proto::Pub {
        time: Some(Timestamp::from(update.time)),
        state: Some(update.state),
    };
    Multipart::from(vec![topic.as_bytes(), &body.encode_to_vec()[..]])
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
        // A component that hangs in init() or in a request would otherwise keep
        // the controller from shutting down. The client gets no reply.
        let reply = tokio::select! {
            _ = stop.cancelled() => return Ok(()),
            reply = components.dispatch(request?) => reply,
        };
        router_sock.send(reply).await?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use decide_protocol::{ComponentName, StateSender};
    use futures::channel::mpsc as futures_mpsc;
    use prost_types::Any;
    use std::time::{Duration, UNIX_EPOCH};
    use tokio::sync::mpsc;

    fn state(value: u8) -> Any {
        Any {
            type_url: "test".into(),
            value: vec![value],
        }
    }

    fn decode(message: &Multipart) -> (String, proto::Pub) {
        let topic = std::str::from_utf8(&message[0]).unwrap().to_string();
        (topic, proto::Pub::decode(&message[1][..]).unwrap())
    }

    #[test]
    fn pub_message_keeps_the_full_timestamp() {
        let time = UNIX_EPOCH + Duration::new(1_700_000_000, 123_456_789);
        let message = pub_message(StateUpdate {
            component: ComponentName::from("lights"),
            time,
            state: state(1),
        });
        let (topic, body) = decode(&message);
        assert_eq!(topic, "state/lights");
        assert_eq!(
            body.time,
            Some(Timestamp {
                seconds: 1_700_000_000,
                nanos: 123_456_789
            })
        );
        assert_eq!(body.state, Some(state(1)));
    }

    #[tokio::test]
    async fn publishes_updates_queued_before_it_stops() {
        let (tx, rx) = mpsc::unbounded_channel();
        let sender = StateSender::new(ComponentName::from("lights"), tx);
        let (sink, published) = futures_mpsc::unbounded();
        let stop = CancellationToken::new();
        for i in 0..3 {
            sender.send(state(i));
        }
        // Like a component that sends while shutting down, after the publisher
        // was told to stop but before it got to the updates.
        stop.cancel();
        publish_updates(rx, stop, sink)
            .await
            .expect("publisher succeeded");
        // The publisher has stopped, so this update is dropped.
        sender.send(state(9));

        // The publisher dropped its sink when it returned, so this ends.
        let published: Vec<_> = published.collect().await;
        let states: Vec<_> = published.iter().map(|m| decode(m).1.state).collect();
        assert_eq!(states, vec![Some(state(0)), Some(state(1)), Some(state(2))]);
    }
}
