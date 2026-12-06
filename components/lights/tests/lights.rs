use decide_core::{run, run::CancellationToken, ComponentCollection};
use decide_protocol::{
    proto::{reply, ComponentParams, Config, Pub, Reply, StateChange},
    Component, ComponentName, ComponentRequest, GeneralRequest, Request, RequestType, PUB_ENDPOINT,
    REQ_ENDPOINT,
};
use futures::{Stream, StreamExt};
use lights::Lights;
use prost::Message;
use prost_types::Any;
use sha3::{Digest, Sha3_256};
use std::time::Duration;
use tmq::{request, subscribe, Context, Multipart};
use tokio::{runtime::Runtime, test, time::timeout};
#[macro_use]
extern crate tracing;
use rstest::*;

const CONFIG: &[u8] = include_bytes!("components.yml");
const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);
const PUBLICATION_TIMEOUT: Duration = Duration::from_secs(5);
const SUBSCRIPTION_RETRY: Duration = Duration::from_millis(100);

#[fixture]
#[once]
fn decide() -> Runtime {
    // The shared server must outlive each test's Tokio runtime.
    let runtime = Runtime::new().expect("create lights server runtime");
    let server = {
        let _guard = runtime.enter();
        let (components, state_stream) =
            ComponentCollection::from_reader(CONFIG).expect("load lights fixture");
        run::launch_decide(components, state_stream, CancellationToken::new())
    };
    runtime.spawn(async {
        server.await.expect("lights server failed");
    });
    runtime
}

async fn send_request(message: Request) -> anyhow::Result<reply::Result> {
    let ctx = Context::new();
    trace!("trying to connect");
    let req_sock = request(&ctx).connect(REQ_ENDPOINT)?;
    trace!("connected");

    let message = Multipart::from(message);
    trace!("trying to send message");
    let reply_sock = timeout(REQUEST_TIMEOUT, req_sock.send(message)).await??;
    trace!("sent message");
    let (multipart, _req) = timeout(REQUEST_TIMEOUT, reply_sock.recv()).await??;
    trace!("received reply");
    let reply = Reply::from(multipart);
    println!("{:?}", reply);
    Ok(reply.result.unwrap())
}

fn pub_stream(topic: &[u8]) -> anyhow::Result<impl Stream<Item = Pub>> {
    let socket = subscribe(&Context::new())
        .connect(PUB_ENDPOINT)?
        .subscribe(topic)?
        .map(|message| {
            let mut message = message.unwrap();
            trace!("received pub {:?}", &message);
            let _topic = message.pop_front().unwrap();
            let encoded_pub = message.pop_front().unwrap();
            Pub::decode(&encoded_pub[..]).expect("could not decode protobuf")
        });
    Ok(socket)
}

macro_rules! lock {
    () => {{
        let config = Config {
            identifier: format!("{:x}", Sha3_256::digest(CONFIG)),
        };
        let request = Request {
            request_type: RequestType::General(GeneralRequest::RequestLock),
            component: None,
            body: config.encode_to_vec(),
        };
        let result = send_request(request).await?;
        result
    }};
}

macro_rules! unlock {
    () => {{
        let request = Request {
            request_type: RequestType::General(GeneralRequest::ReleaseLock),
            component: None,
            body: vec![],
        };
        let result = send_request(request).await?;
        result
    }};
}

#[rstest]
#[test]
async fn locking_behavior(#[from(decide)] _decide: &Runtime) -> anyhow::Result<()> {
    let result = lock!();
    assert_eq!(result, reply::Result::Ok(()));
    let result = lock!();
    assert_eq!(
        result,
        reply::Result::Error(String::from("controller is already locked"))
    );
    let result = unlock!();
    assert_eq!(result, reply::Result::Ok(()));
    let result = lock!();
    assert_eq!(result, reply::Result::Ok(()));
    unlock!();
    Ok(())
}

#[rstest]
#[test]
async fn parameters(#[from(decide)] _decide: &Runtime) {
    let params = Any {
        type_url: String::from(Lights::PARAMS_TYPE_URL),
        value: lights::proto::Params { blink: false }.encode_to_vec(),
    };
    let params_message = ComponentParams {
        parameters: Some(params.clone()),
    };
    let request = Request {
        request_type: RequestType::Component(ComponentRequest::SetParameters),
        component: Some(ComponentName(String::from("lights"))),
        body: params_message.encode_to_vec(),
    };
    let result = send_request(request).await.unwrap();
    assert_eq!(result, reply::Result::Ok(()));
    let request = Request {
        request_type: RequestType::Component(ComponentRequest::GetParameters),
        component: Some(ComponentName::from("lights")),
        body: vec![],
    };
    let result = send_request(request).await.unwrap();
    assert_eq!(result, reply::Result::Params(params));
}

#[rstest]
#[test]
async fn state(#[from(decide)] _decide: &Runtime) {
    let state = Any {
        type_url: String::from(Lights::STATE_TYPE_URL),
        value: lights::proto::State { on: true }.encode_to_vec(),
    };
    let state_message = StateChange {
        state: Some(state.clone()),
    };
    let request = Request {
        request_type: RequestType::Component(ComponentRequest::ChangeState),
        component: Some(ComponentName::from("lights")),
        body: state_message.encode_to_vec(),
    };
    let mut state_stream = pub_stream(b"state/lights").unwrap();
    // ZeroMQ can drop updates while the subscriber handshake is in flight.
    let state_update = timeout(PUBLICATION_TIMEOUT, async {
        loop {
            let result = send_request(request.clone()).await.unwrap();
            assert_eq!(result, reply::Result::Ok(()));
            if let Ok(update) = timeout(SUBSCRIPTION_RETRY, state_stream.next()).await {
                break update.expect("lights state stream ended");
            }
        }
    })
    .await
    .expect("no lights state publication before the deadline");
    assert_eq!(state_update.state.unwrap(), state);
}
