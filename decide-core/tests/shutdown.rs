//! Controller shutdown tests. These need `--features dummy-mode` and use the
//! controller's localhost ports (7897 and 7898).
#![cfg(feature = "dummy-mode")]

use decide_core::{run, run::CancellationToken, ComponentCollection};
use decide_protocol::{
    proto::{reply, Reply},
    ComponentName, ComponentRequest, Request, RequestType, REQ_ENDPOINT,
};
use std::time::Duration;
use tmq::{request, Context, Multipart};
use tokio::{sync::Mutex, task::JoinHandle, time::timeout};

const CONFIG: &str = "
lights:
  driver: Lights
  config:
    pin: 4
";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(15);

/// Keeps tests that bind the controller's ports from running at the same time.
static PORTS: Mutex<()> = Mutex::const_new(());

fn start_controller() -> (CancellationToken, JoinHandle<anyhow::Result<()>>) {
    let (components, state_stream) =
        ComponentCollection::from_reader(CONFIG.as_bytes()).expect("load test config");
    let shutdown = CancellationToken::new();
    let controller = tokio::spawn(run::launch_decide(
        components,
        state_stream,
        shutdown.clone(),
    ));
    (shutdown, controller)
}

async fn get_lights_state() -> anyhow::Result<reply::Result> {
    let get_state = Request {
        request_type: RequestType::Component(ComponentRequest::GetState),
        component: Some(ComponentName::from("lights")),
        body: vec![],
    };
    let socket = request(&Context::new()).connect(REQ_ENDPOINT)?;
    let socket = timeout(REQUEST_TIMEOUT, socket.send(Multipart::from(get_state))).await??;
    let (reply, _) = timeout(REQUEST_TIMEOUT, socket.recv()).await??;
    Ok(Reply::from(reply).result.expect("reply has a result"))
}

async fn stop(shutdown: CancellationToken, controller: JoinHandle<anyhow::Result<()>>) {
    shutdown.cancel();
    timeout(SHUTDOWN_TIMEOUT, controller)
        .await
        .expect("controller did not shut down in time")
        .expect("controller task panicked")
        .expect("controller shut down with an error");
}

#[tokio::test(flavor = "multi_thread")]
async fn stops_when_cancelled_and_releases_ports() {
    let _ports = PORTS.lock().await;
    for _ in 0..2 {
        let (shutdown, controller) = start_controller();
        let state = get_lights_state().await.expect("controller answers requests");
        assert!(matches!(state, reply::Result::State(_)), "got {:?}", state);
        stop(shutdown, controller).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn shuts_down_when_ports_are_taken() {
    let _ports = PORTS.lock().await;
    let (shutdown, controller) = start_controller();
    get_lights_state().await.expect("first controller answers requests");

    let (_unused, second) = start_controller();
    let result = timeout(SHUTDOWN_TIMEOUT, second)
        .await
        .expect("second controller did not shut down in time")
        .expect("second controller task panicked");
    assert!(result.is_err(), "second controller should fail to bind");

    stop(shutdown, controller).await;
}
