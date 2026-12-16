use async_trait::async_trait;
use decide_protocol::{error::DecideError, Component, StateSender};
use schemars::JsonSchema;
use serde::Deserialize;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use tokio::{
    self,
    task::JoinHandle,
    time::{sleep, Duration},
};
#[macro_use]
extern crate tracing;

pub mod proto {
    include!(concat!(env!("OUT_DIR"), "/_.rs"));
}

#[allow(dead_code)]
/// Configuration for `Lights`, an example component with no hardware.
#[derive(Deserialize, Debug, JsonSchema)]
pub struct LightsConfig {
    /// A pin number; unused.
    pin: u8,
}

pub struct Lights {
    on: Arc<AtomicBool>,
    blink: Arc<AtomicBool>,
    state_sender: StateSender,
    task_handle: Option<JoinHandle<()>>,
}

#[async_trait]
impl Component for Lights {
    type State = proto::State;
    type Params = proto::Params;
    type Config = LightsConfig;
    const STATE_TYPE_URL: &'static str = "melizalab.org/proto/lights_state";
    const PARAMS_TYPE_URL: &'static str = "melizalab.org/proto/lights_params";

    fn new(config: Self::Config, state_sender: StateSender) -> Self {
        println!("Lights with config {:?}", config);
        Lights {
            on: Arc::new(AtomicBool::new(false)),
            blink: Arc::new(AtomicBool::new(false)),
            state_sender,
            task_handle: None,
        }
    }

    async fn init(&mut self, _config: Self::Config) {
        let blink = Arc::clone(&self.blink);
        let on = Arc::clone(&self.on);
        let sender = self.state_sender.clone();
        self.task_handle = Some(tokio::spawn(async move {
            loop {
                if blink.load(Ordering::Acquire) {
                    debug!("lights changing state");
                    let old_state = on.fetch_xor(true, Ordering::AcqRel);
                    let new_state = !old_state;
                    let state = Self::State { on: new_state };
                    Self::send_state(&state, &sender);
                }
                sleep(Duration::from_millis(100)).await;
            }
        }));
    }

    fn change_state(&mut self, state: Self::State) -> Result<(), DecideError> {
        self.on.store(state.on, Ordering::Release);
        Self::send_state(&state, &self.state_sender);
        trace!("state changed");
        Ok(())
    }

    fn set_parameters(&mut self, params: Self::Params) -> Result<(), DecideError> {
        self.blink.store(params.blink, Ordering::Release);
        Ok(())
    }

    fn get_state(&self) -> Self::State {
        Self::State {
            on: self.on.load(Ordering::Acquire),
        }
    }

    fn get_parameters(&self) -> Self::Params {
        Self::Params {
            blink: self.blink.load(Ordering::Acquire),
        }
    }

    async fn shutdown(&mut self) {
        if let Some(task_handle) = self.task_handle.take() {
            task_handle.abort();
            match task_handle.await {
                Err(e) if e.is_cancelled() => {}
                // A panic, such as failing to open the hardware at startup (#37).
                Err(e) => tracing::error!("lights task failed: {e}"),
                Ok(()) => tracing::warn!("lights task had already stopped"),
            }
        }
    }
}
