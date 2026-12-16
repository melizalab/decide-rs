use gpio_led::{MonoLed, RGBLed};
use gpio_switch::GpioSwitch;
use house_light::HouseLight;
use lights::Lights;
use peckboard::{FinchboardKeys, PeckboardKeys};
use range_finder::{Prox4040Sensor, TofSensor};
use sound_alsa::AlsaPlayback;
use stepper_motor::StepperMotor;

macro_rules! impl_components {
    ($($component:ident),*) => {
        pub use component_kind::ComponentKind;
        mod component_kind {
            use decide_protocol::{error::ControllerError, Component, Result, StateSender};
            use prost_types::Any;
            use serde_value::Value;

            mod types {
                $(
                    #[cfg(not(feature = "dummy-mode"))]
                    pub type $component = super::super::$component;

                    #[cfg(feature = "dummy-mode")]
                    pub type $component = super::dummy::$component;
                )*
            }

            pub enum ComponentKind {
                $(
                    $component(types::$component),
                )*
            }

            #[cfg(feature = "dummy-mode")]
            mod dummy {
                use decide_protocol::{Result, Component, StateSender};
                use async_trait::async_trait;

                /// non-dummy components
                mod real {
                    $(
                    pub type $component = super::super::super::$component;
                    )*
                }
                $(
                    pub struct $component {
                        state: <real::$component as Component>::State,
                        params: <real::$component as Component>::Params,
                        _config: <real::$component as Component>::Config,
                        state_sender: StateSender,
                    }

                    #[async_trait]
                    impl Component for $component {
                        type State = <real::$component as Component>::State;
                        type Params = <real::$component as Component>::Params;
                        type Config = <real::$component as Component>::Config;
                        const STATE_TYPE_URL: &'static str = <real::$component as Component>::STATE_TYPE_URL;
                        const PARAMS_TYPE_URL: &'static str = <real::$component as Component>::PARAMS_TYPE_URL;

                        fn new(config: Self::Config, state_sender: StateSender) -> Self {
                            let state = Self::State::default();
                            let params = Self::Params::default();
                            $component {
                                state,
                                params,
                                _config: config,
                                state_sender,
                            }
                        }

                        async fn init(&mut self, _config: Self::Config) { }

                        fn change_state(&mut self, state: Self::State) -> Result<()> {
                            Self::send_state(&state, &self.state_sender);
                            self.state = state;
                            Ok(())
                        }

                        fn set_parameters(&mut self, params: Self::Params) -> Result<()> {
                            self.params = params;
                            Ok(())
                        }

                        fn get_parameters(&self) -> Self::Params {
                            self.params.clone()
                        }

                        fn get_state(&self) -> Self::State {
                            self.state.clone()
                        }

                        async fn shutdown(&mut self) {}
                    }
                    )*
            }

            impl ComponentKind {
                pub fn decode_and_change_state(&mut self, message: Any) -> Result<()> {
                    match self {
                        $(
                            ComponentKind::$component(t) => t.decode_and_change_state(message),
                         )*
                    }
                }
                pub fn get_encoded_state(&self) -> Any {
                    match self {
                        $(
                            ComponentKind::$component(t) => t.get_encoded_state(),
                         )*
                    }

                }
                pub fn decode_and_set_parameters(&mut self, message: Any) -> Result<()> {
                    match self {
                        $(
                            ComponentKind::$component(t) => t.decode_and_set_parameters(message),
                         )*
                    }
                }
                pub fn reset_state(&mut self) -> Result<()> {
                    match self {
                        $(
                            ComponentKind::$component(t) => t.reset_state(),
                         )*
                    }
                }
                pub fn get_encoded_parameters(&self) -> Any {
                    match self {
                        $(
                            ComponentKind::$component(t) => t.get_encoded_parameters(),
                         )*
                    }
                }
                pub async fn init(&mut self, config: Value) {
                    match self {
                        $(
                            ComponentKind::$component(t) => t.init(types::$component::deserialize_config(config).unwrap()).await,
                        )*
                    }
                }

                pub async fn shutdown(&mut self) {
                    match self {
                        $(
                            ComponentKind::$component(t) => t.shutdown().await,
                        )*
                    }
                }

                /// The JSON Schema of each driver's configuration, in the order the
                /// drivers are listed, generated from its `Config` type.
                pub fn config_schemas() -> Vec<(&'static str, schemars::Schema)> {
                    vec![$(
                        (
                            stringify!($component),
                            schemars::schema_for!(<types::$component as Component>::Config),
                        ),
                    )*]
                }

                /// Checks that `config` is a valid configuration for `driver_name`,
                /// with the same parsing as `from_name` but without creating the
                /// component, so no hardware is touched.
                pub fn check_config(driver_name: &str, config: Value) -> anyhow::Result<()> {
                    match driver_name {
                        $(
                            stringify!($component) => {
                                types::$component::deserialize_config(config)?;
                                Ok(())
                            }
                        )*
                        _ => Err(ControllerError::UnknownDriver(driver_name.into()).into()),
                    }
                }

                pub fn from_name<S: AsRef<str>>(driver_name: S, config: Value, sender: StateSender) -> anyhow::Result<Self> {
                    let driver_name = driver_name.as_ref();
                    match driver_name {
                        $(
                            stringify!($component) => Ok(ComponentKind::$component(
                                    types::$component::new(types::$component::deserialize_config(config)?, sender)
                                    )),
                        )*
                            _ => Err(ControllerError::UnknownDriver(driver_name.into()).into()),
                    }
                }
            }
        }
    }
}

impl_components!(
    Lights,
    HouseLight,
    StepperMotor,
    PeckboardKeys,
    FinchboardKeys,
    AlsaPlayback,
    TofSensor,
    Prox4040Sensor,
    MonoLed,
    RGBLed,
    GpioSwitch
);
