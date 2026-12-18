/*!
# Crate features

All are disabled by default.

## Debugging features

* **dummy-mode** -
  When enabled, replaces all component structs with
  automatically generated structs that have the same
  State, Params, and Config, but have no internal logic.
  In other words, they have zero side effects and their
  state will not change unless explicitly set.
*/
use anyhow::Context as AnyhowContext;
use decide_protocol::{
    error::{ClientError, ControllerError},
    proto, ComponentName,
    ComponentRequest::{self, *},
    GeneralRequest::{self, *},
    Request, RequestType, Result, StateSender, StateUpdate,
};
use directories::ProjectDirs;
use futures::future;
use prost::Message;
use serde::Deserialize;
use serde_value::Value;
use sha3::{digest::Update, Digest, Sha3_256};
use std::convert::TryFrom;
use std::{collections::HashMap, path::PathBuf, time::Duration};
use std::{fs::File, io::Read};
use tmq::Multipart;
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::timeout,
};
#[macro_use]
extern crate tracing;
use tracing::instrument;

mod components;
pub mod detect;
pub mod panics;
pub mod presets;
pub mod setup;
use components::ComponentKind;

pub mod run;
pub mod ssdp;

/// How long each component has to finish shutting down before its worker is aborted.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);
/// How long each component has to finish `init()` before the controller gives up
/// starting (#68).
pub(crate) const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);

type RequestBundle = ((ComponentRequest, Vec<u8>), oneshot::Sender<proto::Reply>);

/// The task that owns a component and the channel used to send it requests.
#[derive(Debug)]
struct ComponentWorker {
    requests: mpsc::Sender<RequestBundle>,
    task: JoinHandle<()>,
    /// Resolves once the component's `init()` has returned; dropped unresolved if
    /// it panics. Taken by `wait_until_started`.
    started: Option<oneshot::Receiver<()>>,
}

#[derive(Debug)]
pub struct ComponentCollection {
    components: HashMap<ComponentName, ComponentWorker>,
    locked: bool,
    config_id: String,
    /// The receiving end of every component's `StateSender`, until the publisher
    /// takes it.
    state_updates: Option<mpsc::UnboundedReceiver<StateUpdate>>,
}

/// Where decide-core reads its components from: `components.yml` in the
/// user's config directory (`~/.config/decide/` on Linux).
pub fn config_path() -> anyhow::Result<PathBuf> {
    Ok(ProjectDirs::from("org", "meliza", "decide")
        .ok_or(ControllerError::NoConfigDir)?
        .config_dir()
        .join("components.yml"))
}

/// What `check_config` found in a components file.
#[derive(Debug, Default)]
pub struct ConfigReport {
    /// Problems that stop the controller from starting, one per component.
    pub errors: Vec<String>,
    /// Likely mistakes that the controller ignores: a component name used more
    /// than once, of which only the last is used, and keys that a driver's
    /// configuration doesn't have.
    pub warnings: Vec<String>,
}

/// Checks a components configuration without creating any component, so no
/// hardware is touched: the file must parse, and each component must name a known
/// driver and give it a configuration that driver accepts, by the same parsing the
/// controller uses at startup. Reports one error per component that fails, and
/// warnings for repeated names and unknown keys, sorted by component name. Returns
/// an error if the file can't be read or isn't a components file at all.
pub fn check_config<T: Read>(mut config_reader: T) -> anyhow::Result<ConfigReport> {
    let mut file_buf: Vec<u8> = Vec::new();
    config_reader
        .read_to_end(&mut file_buf)
        .map_err(|e| ControllerError::ConfigReadError {
            path: None,
            source: e,
        })?;
    let components_config: ComponentsConfig =
        serde_yaml::from_slice(&file_buf[..]).map_err(ControllerError::from)?;
    let mut report = ConfigReport::default();
    // Parsing into a map keeps only the last of several components with one name.
    let names: ComponentNames = serde_yaml::from_slice(&file_buf[..])?;
    let mut seen = std::collections::HashSet::new();
    let mut repeated: Vec<_> = names
        .0
        .into_iter()
        .filter(|name| !seen.insert(name.clone()))
        .collect();
    repeated.sort();
    repeated.dedup();
    for name in repeated {
        report.warnings.push(format!(
            "{:?} is defined more than once; only the last one is used",
            name
        ));
    }
    let schemas: HashMap<_, _> = ComponentKind::config_schemas().into_iter().collect();
    let mut components: Vec<_> = components_config.0.into_iter().collect();
    components.sort_by(|a, b| a.0 .0.cmp(&b.0 .0));
    for (name, ComponentsConfigItem { driver, config }) in components {
        if let (Some(schema), Value::Map(fields)) = (schemas.get(driver.as_str()), &config) {
            let known = schema.get("properties").and_then(|p| p.as_object());
            for field in fields.keys() {
                if let Value::String(key) = field {
                    if !known.map_or(false, |k| k.contains_key(key)) {
                        report.warnings.push(format!(
                            "{:?} ({}): unknown key {:?} is ignored",
                            name.0, driver, key
                        ));
                    }
                }
            }
        }
        if let Err(e) = ComponentKind::check_config(&driver, config) {
            report
                .errors
                .push(format!("{:?} ({}): {:#}", name.0, driver, e));
        }
    }
    Ok(report)
}

/// The JSON Schema for a components file, built from each driver's configuration
/// schema: a map from component names to a `driver` and its `config`. Editors that
/// read JSON Schema can use it to complete and check `components.yml`.
pub fn components_schema() -> serde_json::Value {
    use serde_json::{json, Map, Value as Json};
    let mut definitions = Map::new();
    let drivers: Vec<Json> = ComponentKind::config_schemas()
        .into_iter()
        .map(|(driver, schema)| {
            let mut config = schema.to_value();
            if let Some(config) = config.as_object_mut() {
                config.remove("$schema");
                if let Some(Json::Object(defs)) = config.remove("$defs") {
                    definitions.extend(defs);
                }
            }
            let description = config.get("description").cloned();
            let mut entry = json!({
                "title": driver,
                "type": "object",
                "properties": {
                    "driver": { "const": driver },
                    "config": config,
                },
                "required": ["driver", "config"],
            });
            if let Some(description) = description {
                entry["description"] = description;
            }
            entry
        })
        .collect();
    let mut schema = json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": "decide-core components",
        "description": "The components decide-core runs, by name. Each names a driver and gives its configuration.",
        "type": "object",
        "additionalProperties": { "oneOf": drivers },
    });
    if !definitions.is_empty() {
        schema["$defs"] = Json::Object(definitions);
    }
    schema
}

/// The component names in a components file, in order and with any repeats, which
/// parsing into a map would lose.
struct ComponentNames(Vec<String>);

impl<'de> Deserialize<'de> for ComponentNames {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        struct Names;
        impl<'de> serde::de::Visitor<'de> for Names {
            type Value = ComponentNames;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a map of components")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut names = Vec::new();
                while let Some((name, _)) = map.next_entry::<String, serde::de::IgnoredAny>()? {
                    names.push(name);
                }
                Ok(ComponentNames(names))
            }
        }
        deserializer.deserialize_map(Names)
    }
}

#[derive(Deserialize, Debug)]
struct ComponentsConfig(HashMap<ComponentName, ComponentsConfigItem>);

#[derive(Deserialize, Debug)]
struct ComponentsConfigItem {
    driver: String,
    config: Value,
}

impl ComponentCollection {
    #[instrument]
    pub fn new() -> anyhow::Result<Self> {
        let config_file = config_path()?;
        let reader = File::open(&config_file).map_err(|e| ControllerError::ConfigReadError {
            path: Some(config_file),
            source: e,
        })?;
        Self::from_reader(reader)
    }

    pub fn from_reader<T: Read>(mut config_reader: T) -> anyhow::Result<Self> {
        let mut file_buf: Vec<u8> = Vec::new();
        config_reader
            .read_to_end(&mut file_buf)
            .map_err(|e| ControllerError::ConfigReadError {
                path: None,
                source: e,
            })?;
        let components_config: ComponentsConfig =
            serde_yaml::from_slice(&file_buf[..]).map_err(ControllerError::from)?;
        let config_id = Sha3_256::new().chain(&file_buf).finalize();
        let config_id = format!("{:x}", config_id);
        // Every component reports state changes to one queue, so they are published
        // in the order they happened.
        let (updates_tx, updates_rx) = mpsc::unbounded_channel::<StateUpdate>();
        let components = components_config
            .0
            .into_iter()
            .map(|(name, item)| {
                let (request_tx, mut request_rx) = mpsc::channel::<RequestBundle>(100);
                let state_sender = StateSender::new(name.clone(), updates_tx.clone());
                let config = item.config.clone();
                let mut component =
                    ComponentKind::from_name(&item.driver[..], item.config, state_sender)
                        .with_context(|| format!("failed to initialize {:?}", name))?;
                let name_ = name.clone();
                let (started_tx, started) = oneshot::channel();
                // The worker starts the component, serves requests until its channel
                // closes, then shuts the component down.
                let task = tokio::spawn(async move {
                    component.init(config).await;
                    debug!("{:?} started", name_);
                    let _ = started_tx.send(());
                    while let Some(((request_type, payload), reply_tx)) = request_rx.recv().await {
                        let reply = execute(&mut component, request_type, payload).await;
                        let _ = reply_tx.send(reply.into());
                    }
                    debug!("shutting down {:?}", name_);
                    component.shutdown().await;
                });
                let worker = ComponentWorker {
                    requests: request_tx,
                    task,
                    started: Some(started),
                };
                Ok((name, worker))
            })
            .collect::<anyhow::Result<HashMap<_, _>>>()?;
        debug!("components initialized");
        Ok(ComponentCollection {
            components,
            config_id,
            locked: false,
            state_updates: Some(updates_rx),
        })
    }

    /// Waits until every component's `init()` has returned, so the controller serves
    /// nothing until its hardware is set up (#68). Returns an error naming each
    /// component that panicked in `init()`, with the panic, or didn't finish within
    /// `limit`; the caller then shuts the collection down. A component that panicked
    /// is taken out of the collection first, so shutting down doesn't report the
    /// same panic as a failed shutdown.
    pub async fn wait_until_started(&mut self, limit: Duration) -> anyhow::Result<()> {
        enum Start {
            Done,
            Panicked,
            Hung,
        }
        let waits = self.components.iter_mut().map(|(name, worker)| async move {
            let outcome = match worker.started.take() {
                None => Start::Done,
                Some(started) => match timeout(limit, started).await {
                    Ok(Ok(())) => Start::Done,
                    Ok(Err(_)) => Start::Panicked,
                    Err(_) => Start::Hung,
                },
            };
            (name.clone(), outcome)
        });
        let mut failed = Vec::new();
        for (name, outcome) in future::join_all(waits).await {
            match outcome {
                Start::Done => {}
                Start::Hung => {
                    failed.push(format!("{:?} did not start within {:?}", name.0, limit))
                }
                Start::Panicked => {
                    let worker = self
                        .components
                        .remove(&name)
                        .expect("a started component is in the collection");
                    // The worker ends with the panic that dropped its signal.
                    let reason = match worker.task.await {
                        Err(e) => e.to_string(),
                        Ok(()) => "its worker stopped without starting it".to_string(),
                    };
                    failed.push(format!("{:?} failed while starting: {}", name.0, reason));
                }
            }
        }
        anyhow::ensure!(
            failed.is_empty(),
            "could not start every component: {}",
            failed.join("; ")
        );
        info!("all components started");
        Ok(())
    }

    /// Takes the queue of state updates that components send, for the publisher.
    pub(crate) fn take_state_updates(&mut self) -> Option<mpsc::UnboundedReceiver<StateUpdate>> {
        self.state_updates.take()
    }

    pub async fn dispatch(&mut self, mut request: Multipart) -> Multipart {
        let client_id = request.pop_front().unwrap();
        let empty_frame = request.pop_front().unwrap();
        let reply = proto::Reply::from(self.handle_request(request).await);
        let mut reply = Multipart::from(reply);
        reply.push_front(empty_frame);
        reply.push_front(client_id);
        reply
    }

    async fn handle_request(&mut self, request: Multipart) -> Result<proto::Reply> {
        let request = Request::try_from(request)?;
        info!(
            "received request {:?} for {:?}",
            request.request_type, request.component
        );
        match request.request_type {
            RequestType::General(req) => self.handle_general(req, request.body).await,
            RequestType::Component(req) => self.handle_component(req, request).await,
        }
    }

    async fn handle_general(
        &mut self,
        request_type: GeneralRequest,
        payload: Vec<u8>,
    ) -> Result<proto::Reply> {
        Ok(match request_type {
            RequestLock => {
                self.request_lock(proto::Config::decode(&*payload).map_err(ClientError::from)?)?
            }
            ReleaseLock => self.release_lock()?,
        }
        .into())
    }

    async fn handle_component(
        &mut self,
        request_type: ComponentRequest,
        mut request: Request,
    ) -> Result<proto::Reply> {
        let component_name = request.component.take().unwrap();
        let worker = self
            .components
            .get(&component_name)
            .ok_or_else(|| ClientError::UnknownComponent(component_name.clone()))?;
        let (reply_tx, reply_rx) = oneshot::channel();
        worker
            .requests
            .send(((request_type, request.body), reply_tx))
            .await
            .map_err(|_| ControllerError::ComponentUnavailable {
                component: component_name,
            })?;
        Ok(reply_rx.await.map_err(ControllerError::from)?)
    }

    fn request_lock(&mut self, config: proto::Config) -> Result<proto::reply::Result> {
        if self.locked {
            Err(ClientError::AlreadyLocked.into())
        } else if self.config_id != config.identifier {
            Err(ClientError::ConfigIdMismatch {
                client: config.identifier,
                controller: self.config_id.clone(),
            }
            .into())
        } else {
            self.locked = true;
            Ok(proto::reply::Result::Ok(()))
        }
    }

    fn release_lock(&mut self) -> Result<proto::reply::Result> {
        self.locked = false;
        Ok(proto::reply::Result::Ok(()))
    }

    /// Shuts down every component and waits for its worker to finish.
    ///
    /// Each worker finishes any requests already queued, then calls the component's
    /// `shutdown`. A worker that does not finish within `SHUTDOWN_TIMEOUT` is aborted.
    /// Components are shut down concurrently. The collection is empty afterward.
    pub async fn shutdown(&mut self) -> anyhow::Result<()> {
        let results = future::join_all(self.components.drain().map(|(name, worker)| async move {
            let ComponentWorker {
                requests, mut task, ..
            } = worker;
            drop(requests);
            let Ok(joined) = timeout(SHUTDOWN_TIMEOUT, &mut task).await else {
                task.abort();
                return Err(ControllerError::ShutdownTimeout { component: name });
            };
            joined.map_err(|source| ControllerError::ComponentShutdownFailed {
                component: name,
                source,
            })
        }))
        .await;
        let failed: Vec<_> = results.into_iter().filter_map(|r| r.err()).collect();
        for error in &failed {
            error!(%error, "component shutdown failed");
        }
        anyhow::ensure!(
            failed.is_empty(),
            "{} component(s) failed to shut down",
            failed.len()
        );
        Ok(())
    }
}

async fn execute(
    component: &mut ComponentKind,
    request_type: ComponentRequest,
    payload: Vec<u8>,
) -> Result<proto::Reply> {
    Ok(match request_type {
        ChangeState => {
            let state_change = proto::StateChange::decode(&*payload).map_err(ClientError::from)?;
            component.decode_and_change_state(state_change.state.ok_or(ClientError::NoState)?)?;
            proto::reply::Result::Ok(())
        }
        GetState => {
            let state = component.get_encoded_state();
            proto::reply::Result::State(state)
        }
        ResetState => {
            component.reset_state()?;
            proto::reply::Result::Ok(())
        }
        SetParameters => {
            let params = proto::ComponentParams::decode(&*payload).map_err(ClientError::from)?;
            component
                .decode_and_set_parameters(params.parameters.ok_or(ClientError::NoParameters)?)?;
            proto::reply::Result::Ok(())
        }
        GetParameters => {
            let params = component.get_encoded_parameters();
            proto::reply::Result::Params(params)
        }
    }
    .into())
}

#[cfg(all(test, feature = "dummy-mode"))]
mod tests {
    use super::*;
    use decide_protocol::Component;
    use lights::Lights;
    use prost_types::Any;

    const CONFIG: &str = "
left:
  driver: Lights
  config:
    pin: 4
right:
  driver: Lights
  config:
    pin: 5
";

    /// A ChangeState request as the router socket delivers it, with the client's
    /// identity and the empty delimiter frame in front.
    fn change_lights(component: &str, on: bool) -> Multipart {
        let state = Any {
            type_url: Lights::STATE_TYPE_URL.into(),
            value: lights::proto::State { on }.encode_to_vec(),
        };
        let request = Request {
            request_type: RequestType::Component(ComponentRequest::ChangeState),
            component: Some(ComponentName::from(component)),
            body: proto::StateChange { state: Some(state) }.encode_to_vec(),
        };
        let mut message = Multipart::from(request);
        message.push_front(zmq::Message::new());
        message.push_front(zmq::Message::from(&b"client"[..]));
        message
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn state_changes_are_queued_in_order() {
        let mut components =
            ComponentCollection::from_reader(CONFIG.as_bytes()).expect("load test config");
        let mut updates = components
            .take_state_updates()
            .expect("updates not taken yet");
        let changes: Vec<(&str, bool)> = (0..20)
            .map(|i| (if i % 2 == 0 { "left" } else { "right" }, i % 4 < 2))
            .collect();
        for (component, on) in &changes {
            let mut reply = components.dispatch(change_lights(component, *on)).await;
            let reply = proto::Reply::decode(&reply.pop_back().unwrap()[..]).unwrap();
            assert_eq!(
                reply.result,
                Some(proto::reply::Result::Ok(())),
                "{}",
                component
            );
        }

        let mut times = Vec::new();
        for (component, on) in &changes {
            let update = timeout(Duration::from_secs(1), updates.recv())
                .await
                .expect("no update within 1 s")
                .expect("an update for each change");
            assert_eq!(update.component, ComponentName::from(*component));
            let state = lights::proto::State::decode(&update.state.value[..]).unwrap();
            assert_eq!(state.on, *on, "update for {} out of order", component);
            times.push(update.time);
        }
        assert!(
            times.windows(2).all(|w| w[0] <= w[1]),
            "times went backwards"
        );
    }

    #[test]
    fn checks_a_valid_config() {
        let report = check_config(CONFIG.as_bytes()).unwrap();
        assert!(report.errors.is_empty(), "{:?}", report);
        assert!(report.warnings.is_empty(), "{:?}", report);
    }

    #[test]
    fn checks_warn_about_unknown_keys_and_repeated_names() {
        let config = "
lamp:
  driver: Lights
  config:
    pin: 4
    pni: 5
lamp:
  driver: Lights
  config:
    pin: 4
    pni: 5
";
        let report = check_config(config.as_bytes()).unwrap();
        assert!(report.errors.is_empty(), "{:?}", report);
        assert_eq!(
            report.warnings,
            vec![
                "\"lamp\" is defined more than once; only the last one is used",
                "\"lamp\" (Lights): unknown key \"pni\" is ignored",
            ]
        );
    }

    #[test]
    fn every_driver_has_a_described_config_schema() {
        let schema = components_schema();
        let drivers = schema["additionalProperties"]["oneOf"].as_array().unwrap();
        assert_eq!(drivers.len(), ComponentKind::config_schemas().len());
        for entry in drivers {
            let driver = entry["title"].as_str().unwrap();
            let config = &entry["properties"]["config"];
            assert_eq!(config["type"], "object", "{}", driver);
            assert!(
                entry["description"].is_string(),
                "{} has no description",
                driver
            );
            // every field has help text, for editors and the configuration tool
            for (field, property) in config["properties"].as_object().unwrap() {
                assert!(
                    property["description"].is_string(),
                    "{}.{} has no description",
                    driver,
                    field
                );
            }
        }
    }

    #[test]
    fn schema_shows_defaults_and_required_fields() {
        let schema = components_schema();
        let tof = schema["additionalProperties"]["oneOf"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["title"] == "TofSensor")
            .unwrap();
        let config = &tof["properties"]["config"];
        assert_eq!(config["properties"]["polling"]["default"], true);
        let required = config["required"].as_array().unwrap();
        assert!(required.contains(&"budget".into()));
        assert!(!required.contains(&"polling".into()));
    }

    #[test]
    fn checks_report_each_bad_component() {
        let config = "
fine:
  driver: Lights
  config:
    pin: 4
typo:
  driver: Light
  config:
    pin: 4
missing:
  driver: Lights
  config: {}
";
        let problems = check_config(config.as_bytes()).unwrap().errors;
        assert_eq!(problems.len(), 2, "{:?}", problems);
        assert!(problems[0].starts_with("\"missing\" (Lights): could not deserialize config"));
        assert!(problems[0].contains("pin"), "{:?}", problems);
        assert!(problems[1].starts_with("\"typo\" (Light): unrecognized component driver"));
    }

    #[test]
    fn checks_reject_a_file_that_is_not_a_components_file() {
        assert!(check_config("just: a string".as_bytes()).is_err());
    }

    /// A worker that stands in for a component whose `init()` takes `delay`, then
    /// either returns or panics.
    fn fake_worker(delay: Duration, panics: bool) -> ComponentWorker {
        let (requests, _) = mpsc::channel(1);
        let (started_tx, started) = oneshot::channel();
        let task = tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            if panics {
                panic!("could not open the hardware");
            }
            let _ = started_tx.send(());
        });
        ComponentWorker {
            requests,
            task,
            started: Some(started),
        }
    }

    fn collection(workers: Vec<(&str, ComponentWorker)>) -> ComponentCollection {
        ComponentCollection {
            components: workers
                .into_iter()
                .map(|(name, worker)| (ComponentName::from(name), worker))
                .collect(),
            locked: false,
            config_id: String::new(),
            state_updates: None,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn real_components_start() {
        let mut components =
            ComponentCollection::from_reader(CONFIG.as_bytes()).expect("load test config");
        components
            .wait_until_started(Duration::from_secs(5))
            .await
            .expect("every component starts");
        components.shutdown().await.expect("clean shutdown");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn waits_for_a_slow_init() {
        let mut components = collection(vec![
            ("fast", fake_worker(Duration::ZERO, false)),
            ("slow", fake_worker(Duration::from_millis(100), false)),
        ]);
        components
            .wait_until_started(Duration::from_secs(5))
            .await
            .expect("both start");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn names_components_that_fail_to_start() {
        let mut components = collection(vec![
            ("fine", fake_worker(Duration::ZERO, false)),
            ("broken", fake_worker(Duration::ZERO, true)),
            ("stuck", fake_worker(Duration::from_millis(500), false)),
        ]);
        let error = components
            .wait_until_started(Duration::from_millis(100))
            .await
            .expect_err("startup fails")
            .to_string();
        assert!(
            error.contains("\"broken\" failed while starting"),
            "{}",
            error
        );
        assert!(error.contains("\"stuck\" did not start"), "{}", error);
        assert!(!error.contains("fine"), "{}", error);
        // with the panic, and taken out so shutdown doesn't report it again
        assert!(error.contains("could not open the hardware"), "{}", error);
        assert!(!components
            .components
            .contains_key(&ComponentName::from("broken")));
    }
}
