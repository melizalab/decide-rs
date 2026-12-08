use super::{
    error::{ClientError, ControllerError},
    ComponentName, Result,
};
use async_trait::async_trait;
use prost::Message as ProstMessage;
use prost_types::Any;
use serde::{de::DeserializeOwned, Deserialize};
use serde_value::{DeserializerError, Value, ValueDeserializer};
use std::time::SystemTime;
use tokio::sync::mpsc;

/// A component's new state, waiting to be published.
#[derive(Debug, Clone, PartialEq)]
pub struct StateUpdate {
    pub component: ComponentName,
    /// When the component reported the change.
    pub time: SystemTime,
    pub state: Any,
}

/// Reports a component's state changes to the controller.
///
/// Every component's sender feeds one queue, so updates are published in the order
/// they were sent. Sending never waits, so it can be called from synchronous code
/// such as `Component::change_state` as well as from a component's own tasks.
#[derive(Debug, Clone)]
pub struct StateSender {
    component: ComponentName,
    updates: mpsc::UnboundedSender<StateUpdate>,
}

impl StateSender {
    pub fn new(component: ComponentName, updates: mpsc::UnboundedSender<StateUpdate>) -> Self {
        Self { component, updates }
    }

    /// Records the current time and queues `state` for publishing. Once the
    /// controller has stopped publishing, during shutdown, the update is dropped.
    pub fn send(&self, state: Any) {
        let update = StateUpdate {
            component: self.component.clone(),
            time: SystemTime::now(),
            state,
        };
        // An error means the publisher has stopped, which only happens at shutdown.
        let _ = self.updates.send(update);
    }
}

#[async_trait]
pub trait Component {
    type State: ProstMessage + Default;
    type Params: ProstMessage + Default;
    type Config: DeserializeOwned + Send;
    const STATE_TYPE_URL: &'static str;
    const PARAMS_TYPE_URL: &'static str;

    fn new(config: Self::Config, state_sender: StateSender) -> Self;
    async fn init(&mut self, config: Self::Config);
    fn change_state(&mut self, state: Self::State) -> Result<()>;
    fn set_parameters(&mut self, params: Self::Params) -> Result<()>;
    fn get_state(&self) -> Self::State;
    fn get_parameters(&self) -> Self::Params;
    async fn shutdown(&mut self);
    fn deserialize_config(config: Value) -> Result<Self::Config> {
        let deserializer: ValueDeserializer<DeserializerError> = ValueDeserializer::new(config);
        let config = Self::Config::deserialize(deserializer)
            .map_err(|e| ControllerError::ConfigDeserializationError { source: e })?;
        Ok(config)
    }
    fn get_encoded_parameters(&self) -> Any {
        Any {
            value: self.get_parameters().encode_to_vec(),
            type_url: Self::PARAMS_TYPE_URL.into(),
        }
    }
    /// Encodes `state` and queues it for publishing.
    fn send_state(state: &Self::State, sender: &StateSender)
    where
        Self: Sized,
    {
        sender.send(Any {
            type_url: Self::STATE_TYPE_URL.into(),
            value: state.encode_to_vec(),
        });
    }
    fn get_encoded_state(&self) -> Any {
        Any {
            value: self.get_state().encode_to_vec(),
            type_url: Self::STATE_TYPE_URL.into(),
        }
    }
    fn reset_state(&mut self) -> Result<()> {
        self.change_state(Self::State::default())
    }
    fn decode_and_change_state(&mut self, message: Any) -> Result<()> {
        if message.type_url != Self::STATE_TYPE_URL {
            return Err(ClientError::WrongAnyProtoType {
                actual: message.type_url,
                expected: Self::STATE_TYPE_URL.into(),
            }
            .into());
        }
        self.change_state(
            Self::State::decode(&*message.value).map_err(ClientError::MessageDecodingError)?,
        )
    }
    fn decode_and_set_parameters(&mut self, message: Any) -> Result<()> {
        if message.type_url != Self::PARAMS_TYPE_URL {
            return Err(ClientError::WrongAnyProtoType {
                actual: message.type_url,
                expected: Self::PARAMS_TYPE_URL.into(),
            }
            .into());
        }
        self.set_parameters(
            Self::Params::decode(&*message.value).map_err(ClientError::MessageDecodingError)?,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn any(value: u8) -> Any {
        Any {
            type_url: "test".into(),
            value: vec![value],
        }
    }

    #[test]
    fn updates_from_all_components_arrive_in_send_order() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let a = StateSender::new(ComponentName::from("a"), tx.clone());
        let b = StateSender::new(ComponentName::from("b"), tx);
        for i in 0..10u8 {
            if i % 2 == 0 {
                a.send(any(i))
            } else {
                b.send(any(i))
            }
        }
        let mut last_time = SystemTime::UNIX_EPOCH;
        for i in 0..10u8 {
            let update = rx.try_recv().expect("update was queued");
            let expected = if i % 2 == 0 { "a" } else { "b" };
            assert_eq!(update.component, ComponentName::from(expected));
            assert_eq!(update.state, any(i));
            assert!(update.time >= last_time, "time went backwards");
            last_time = update.time;
        }
    }

    #[test]
    fn sending_after_the_receiver_closes_is_dropped() {
        let (tx, rx) = mpsc::unbounded_channel();
        let sender = StateSender::new(ComponentName::from("a"), tx);
        drop(rx);
        sender.send(any(0));
    }
}
