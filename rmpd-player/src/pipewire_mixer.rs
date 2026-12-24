// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Volume of PipeWire's default sink: the hardware mixer of `pipewire` outputs.
//!
//! A loop thread, started when the volume is first read or written, follows
//! the default sink and keeps its volume in memory. Reading the volume returns
//! that value and never waits for PipeWire. When the connection is lost the
//! thread ends, and the next use starts a new one.
//!
//! A volume is written to the active route of the sink's device, which the
//! session manager saves, or to the sink node when it has no such route.
//!
//! Volumes are cubic, as in `wpctl`: 50% is a gain of 0.125.

use crate::filter::Mixer;
use crate::mixer::MixerError;
use parking_lot::{Condvar, Mutex};
use pipewire as pw;
use pw::core::CoreRc;
use pw::device::{Device, DeviceChangeMask, DeviceListener};
use pw::metadata::{Metadata, MetadataListener};
use pw::node::{Node, NodeChangeMask, NodeListener};
use pw::permissions::PermissionFlags;
use pw::registry::{GlobalObject, RegistryRc};
use pw::spa::param::ParamType;
use pw::spa::pod::deserialize::PodDeserializer;
use pw::spa::pod::serialize::PodSerializer;
use pw::spa::pod::{Object, Pod, Property, Value, ValueArray};
use pw::spa::sys as spa_sys;
use pw::spa::utils::dict::DictRef;
use pw::spa::utils::result::AsyncSeq;
use pw::spa::utils::{Id, SpaTypes};
use pw::types::ObjectType;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::mpsc::{SyncSender, sync_channel};
use std::thread::JoinHandle;
use std::time::Duration;

/// How long setting a volume waits for the default sink and for the loop
/// thread's answer.
const SET_TIMEOUT: Duration = Duration::from_secs(1);

/// Metadata key naming the default sink.
const DEFAULT_SINK_KEY: &str = "default.audio.sink";

fn backend(msg: impl Into<String>) -> MixerError {
    MixerError::Backend(msg.into())
}

/// Channel gain of a volume in percent.
fn percent_to_gain(percent: u8) -> f32 {
    (f32::from(percent.min(100)) / 100.0).powi(3)
}

/// Volume in percent of a sink with these channel gains (their mean, clamped
/// to 100).
fn gains_to_percent(gains: &[f32]) -> u8 {
    let mean = gains.iter().sum::<f32>() / gains.len().max(1) as f32;
    (mean.max(0.0).cbrt() * 100.0).round().min(100.0) as u8
}

/// The node name in a `default.audio.sink` metadata value.
fn sink_name(value: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(value).ok()?;
    Some(value.get("name")?.as_str()?.to_owned())
}

/// `Props` object setting the channel gains.
fn props_param(gains: &[f32]) -> Object {
    Object {
        type_: SpaTypes::ObjectParamProps.as_raw(),
        id: ParamType::Props.as_raw(),
        properties: vec![Property::new(
            spa_sys::SPA_PROP_channelVolumes,
            Value::ValueArray(ValueArray::Float(gains.to_vec())),
        )],
    }
}

/// `Route` object setting and saving the channel gains of route `index` on
/// profile device `device`.
fn route_param(index: i32, device: i32, gains: &[f32]) -> Object {
    Object {
        type_: SpaTypes::ObjectParamRoute.as_raw(),
        id: ParamType::Route.as_raw(),
        properties: vec![
            Property::new(spa_sys::SPA_PARAM_ROUTE_index, Value::Int(index)),
            Property::new(spa_sys::SPA_PARAM_ROUTE_device, Value::Int(device)),
            Property::new(
                spa_sys::SPA_PARAM_ROUTE_props,
                Value::Object(props_param(gains)),
            ),
            Property::new(spa_sys::SPA_PARAM_ROUTE_save, Value::Bool(true)),
        ],
    }
}

fn property(object: &Object, key: u32) -> Option<&Value> {
    object
        .properties
        .iter()
        .find(|p| p.key == key)
        .map(|p| &p.value)
}

/// The channel gains in a `Props` object.
fn props_gains(props: &Object) -> Option<Vec<f32>> {
    match property(props, spa_sys::SPA_PROP_channelVolumes)? {
        Value::ValueArray(ValueArray::Float(gains)) if !gains.is_empty() => Some(gains.clone()),
        _ => None,
    }
}

/// An active output route of a device.
#[derive(Debug, PartialEq)]
struct Route {
    index: i32,
    gains: Vec<f32>,
}

/// The profile device and route in a `Route` object; `None` for input routes
/// and routes without a volume.
fn output_route(route: &Object) -> Option<(i32, Route)> {
    let int = |key| match property(route, key)? {
        Value::Int(i) => Some(*i),
        _ => None,
    };
    let output = Value::Id(Id(spa_sys::SPA_DIRECTION_OUTPUT));
    if *property(route, spa_sys::SPA_PARAM_ROUTE_direction)? != output {
        return None;
    }
    let Value::Object(props) = property(route, spa_sys::SPA_PARAM_ROUTE_props)? else {
        return None;
    };
    Some((
        int(spa_sys::SPA_PARAM_ROUTE_device)?,
        Route {
            index: int(spa_sys::SPA_PARAM_ROUTE_index)?,
            gains: props_gains(props)?,
        },
    ))
}

fn to_bytes(object: Object) -> Result<Vec<u8>, String> {
    let cursor = std::io::Cursor::new(Vec::new());
    PodSerializer::serialize(cursor, &Value::Object(object))
        .map(|(cursor, _)| cursor.into_inner())
        .map_err(|e| format!("cannot serialize a PipeWire parameter: {e:?}"))
}

fn to_object(pod: Option<&Pod>) -> Option<Object> {
    match PodDeserializer::deserialize_any_from(pod?.as_bytes()) {
        Ok((_, Value::Object(object))) => Some(object),
        _ => None,
    }
}

// ── Loop thread ──────────────────────────────────────────────────────────────

/// An `Audio/Sink` node.
struct Sink {
    name: String,
    /// Global id of its device, and its profile device there.
    device: Option<(u32, i32)>,
    gains: Option<Vec<f32>>,
    writable: bool,
    _listener: NodeListener,
    node: Node,
}

/// An `Audio/Device`, with its active output routes by profile device.
struct Card {
    routes: HashMap<i32, Route>,
    writable: bool,
    _listener: DeviceListener,
    device: Device,
}

/// The objects that decide the default sink's volume.
struct Graph {
    shared: Arc<Shared>,
    core: CoreRc,
    /// Set until the parameters of every bound object have arrived.
    pending: Option<AsyncSeq>,
    metadata: Option<(u32, MetadataListener, Metadata)>,
    default_sink: Option<String>,
    sinks: HashMap<u32, Sink>,
    cards: HashMap<u32, Card>,
}

impl Graph {
    fn new(shared: Arc<Shared>, core: CoreRc) -> Self {
        Self {
            shared,
            core,
            pending: None,
            metadata: None,
            default_sink: None,
            sinks: HashMap::new(),
            cards: HashMap::new(),
        }
    }

    /// Bind `global` when it is part of the graph.
    fn add(
        graph: &Rc<RefCell<Self>>,
        registry: &RegistryRc,
        global: &GlobalObject<&DictRef>,
    ) -> Result<(), pw::Error> {
        let prop = |key| global.props.and_then(|p| p.get(key));
        let id = global.id;
        let writable = global
            .permissions
            .contains(PermissionFlags::W | PermissionFlags::X);
        match global.type_ {
            ObjectType::Metadata if prop("metadata.name") == Some("default") => {
                let metadata: Metadata = registry.bind(global)?;
                let weak = Rc::downgrade(graph);
                let listener = metadata
                    .add_listener_local()
                    .property(move |subject, key, _, value| {
                        if let Some(graph) = weak.upgrade()
                            && subject == pw::core::PW_ID_CORE
                            && key.is_none_or(|k| k == DEFAULT_SINK_KEY)
                        {
                            let mut graph = graph.borrow_mut();
                            graph.default_sink = key.and(value).and_then(sink_name);
                            graph.publish();
                        }
                        0
                    })
                    .register();
                graph.borrow_mut().metadata = Some((id, listener, metadata));
            }
            ObjectType::Node if prop("media.class") == Some("Audio/Sink") => {
                let node: Node = registry.bind(global)?;
                let (info, param) = (Rc::downgrade(graph), Rc::downgrade(graph));
                let listener = node
                    .add_listener_local()
                    .info(move |node_info| {
                        // The properties are empty unless they changed.
                        if !node_info.change_mask().contains(NodeChangeMask::PROPS) {
                            return;
                        }
                        let Some((graph, props)) = info.upgrade().zip(node_info.props()) else {
                            return;
                        };
                        let mut graph = graph.borrow_mut();
                        if let Some(sink) = graph.sinks.get_mut(&id) {
                            let device = props.get("device.id").and_then(|v| v.parse().ok());
                            let profile = props
                                .get("card.profile.device")
                                .and_then(|v| v.parse().ok());
                            sink.device = device.zip(profile);
                            graph.publish();
                        }
                    })
                    .param(move |_, _, _, _, pod| {
                        let gains = to_object(pod).as_ref().and_then(props_gains);
                        if let Some((graph, gains)) = param.upgrade().zip(gains) {
                            let mut graph = graph.borrow_mut();
                            if let Some(sink) = graph.sinks.get_mut(&id) {
                                sink.gains = Some(gains);
                                graph.publish();
                            }
                        }
                    })
                    .register();
                node.subscribe_params(&[ParamType::Props]);
                let sink = Sink {
                    name: prop("node.name").unwrap_or_default().to_owned(),
                    device: None,
                    gains: None,
                    writable,
                    _listener: listener,
                    node,
                };
                graph.borrow_mut().sinks.insert(id, sink);
            }
            ObjectType::Device if prop("media.class") == Some("Audio/Device") => {
                let device: Device = registry.bind(global)?;
                let (info, param) = (Rc::downgrade(graph), Rc::downgrade(graph));
                let listener = device
                    .add_listener_local()
                    .info(move |device_info| {
                        // Changed routes are announced here, without their contents.
                        if device_info.change_mask().contains(DeviceChangeMask::PARAMS)
                            && let Some(graph) = info.upgrade()
                            && let Some(card) = graph.borrow().cards.get(&id)
                        {
                            card.device
                                .enum_params(0, Some(ParamType::Route), 0, u32::MAX);
                        }
                    })
                    .param(move |_, _, _, _, pod| {
                        let route = to_object(pod).as_ref().and_then(output_route);
                        if let Some((graph, (profile, route))) = param.upgrade().zip(route) {
                            let mut graph = graph.borrow_mut();
                            if let Some(card) = graph.cards.get_mut(&id) {
                                card.routes.insert(profile, route);
                                graph.publish();
                            }
                        }
                    })
                    .register();
                device.subscribe_params(&[ParamType::Route]);
                let card = Card {
                    routes: HashMap::new(),
                    writable,
                    _listener: listener,
                    device,
                };
                graph.borrow_mut().cards.insert(id, card);
            }
            _ => return Ok(()),
        }
        let mut graph = graph.borrow_mut();
        graph.pending = Some(graph.core.sync(0)?);
        graph.publish();
        Ok(())
    }

    /// Handle the server's answer to a sync.
    fn synced(&mut self, seq: AsyncSeq) {
        if self.pending == Some(seq) {
            self.pending = None;
            self.publish();
        }
    }

    fn remove(&mut self, id: u32) {
        if self.metadata.as_ref().is_some_and(|m| m.0 == id) {
            self.metadata = None;
            self.default_sink = None;
        }
        self.sinks.remove(&id);
        self.cards.remove(&id);
        self.publish();
    }

    /// Publish the volume of the default sink.
    fn publish(&self) {
        let sink = self
            .sinks
            .values()
            .find(|s| Some(&s.name) == self.default_sink.as_ref());
        let route = sink
            .and_then(|s| s.device)
            .and_then(|(card, profile)| self.cards.get(&card)?.routes.get(&profile));
        let gains = route
            .map(|r| &r.gains)
            .or_else(|| sink.and_then(|s| s.gains.as_ref()));
        self.shared.publish(match gains {
            Some(gains) if self.pending.is_none() => Status::Volume(gains_to_percent(gains)),
            _ => Status::Waiting,
        });
    }

    /// Set every channel of the default sink to `percent`.
    fn set_volume(&mut self, percent: u8) -> Result<(), String> {
        let gain = percent_to_gain(percent);
        let denied = || "PipeWire does not allow changing the default sink".to_owned();
        let sink = self
            .sinks
            .values_mut()
            .find(|s| Some(&s.name) == self.default_sink.as_ref())
            .ok_or(NO_SINK)?;
        let route = sink.device.and_then(|(card, profile)| {
            let card = self.cards.get_mut(&card)?;
            let route = card.routes.get_mut(&profile)?;
            Some((&card.device, card.writable, profile, route))
        });
        if let Some((device, writable, profile, route)) = route {
            if !writable {
                return Err(denied());
            }
            let gains = vec![gain; route.gains.len()];
            let bytes = to_bytes(route_param(route.index, profile, &gains))?;
            let pod = Pod::from_bytes(&bytes).ok_or("invalid Route parameter")?;
            device.set_param(ParamType::Route, 0, pod);
            route.gains = gains;
        } else {
            if !sink.writable {
                return Err(denied());
            }
            let channels = sink.gains.as_ref().ok_or(NO_SINK)?.len();
            let gains = vec![gain; channels];
            let bytes = to_bytes(props_param(&gains))?;
            let pod = Pod::from_bytes(&bytes).ok_or("invalid Props parameter")?;
            sink.node.set_param(ParamType::Props, 0, pod);
            sink.gains = Some(gains);
        }
        self.publish();
        Ok(())
    }
}

/// Follow the default sink until told to quit or the connection is lost.
/// Returns why it ended.
fn run(shared: &Arc<Shared>, commands: pw::channel::Receiver<Command>) -> Result<String, String> {
    let context_of = |what: &'static str| move |e: pw::Error| format!("{what}: {e}");
    pw::init();
    let mainloop =
        pw::main_loop::MainLoopRc::new(None).map_err(context_of("cannot create main loop"))?;
    let context = pw::context::ContextRc::new(&mainloop, None)
        .map_err(context_of("cannot create context"))?;
    let core = context
        .connect_rc(None)
        .map_err(context_of("cannot connect to the daemon"))?;
    let registry = core
        .get_registry_rc()
        .map_err(context_of("cannot get the registry"))?;
    let graph = Rc::new(RefCell::new(Graph::new(shared.clone(), core.clone())));
    let reason = Rc::new(RefCell::new("connection closed".to_owned()));

    let _core_events = core
        .add_listener_local()
        .done({
            let graph = graph.clone();
            move |id, seq| {
                if id == pw::core::PW_ID_CORE {
                    graph.borrow_mut().synced(seq);
                }
            }
        })
        .error({
            let (mainloop, reason) = (mainloop.clone(), reason.clone());
            move |id, _, res, message| {
                if id == pw::core::PW_ID_CORE && res != -(nix::errno::Errno::ENOENT as i32) {
                    *reason.borrow_mut() = message.to_owned();
                    mainloop.quit();
                }
            }
        })
        .register();
    let _globals = registry
        .add_listener_local()
        .global({
            let (graph, registry) = (graph.clone(), registry.clone());
            move |global| {
                if let Err(e) = Graph::add(&graph, &registry, global) {
                    tracing::warn!("pipewire mixer: cannot bind object {}: {e}", global.id);
                }
            }
        })
        .global_remove({
            let graph = graph.clone();
            move |id| graph.borrow_mut().remove(id)
        })
        .register();
    let _commands = commands.attach(mainloop.loop_(), {
        let mainloop = mainloop.clone();
        move |command| match command {
            Command::SetVolume(percent, reply) => {
                let _ = reply.send(graph.borrow_mut().set_volume(percent));
            }
            Command::Quit => mainloop.quit(),
        }
    });

    mainloop.run();
    let reason = reason.borrow().clone();
    Ok(reason)
}

// ── Mixer ────────────────────────────────────────────────────────────────────

const NO_SINK: &str = "PipeWire reports no default sink";

/// What the loop thread knows about the default sink.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Status {
    /// No default sink, or its volume is not known yet.
    Waiting,
    Volume(u8),
    /// The thread ended, for this reason.
    Closed(String),
}

impl Status {
    fn volume(&self) -> Result<u8, MixerError> {
        match self {
            Self::Waiting => Err(backend(NO_SINK)),
            Self::Volume(v) => Ok(*v),
            Self::Closed(reason) => Err(backend(format!("PipeWire: {reason}"))),
        }
    }
}

struct Shared {
    status: Mutex<Status>,
    changed: Condvar,
}

impl Shared {
    fn publish(&self, status: Status) {
        *self.status.lock() = status;
        self.changed.notify_all();
    }
}

enum Command {
    SetVolume(u8, SyncSender<Result<(), String>>),
    Quit,
}

/// A loop thread and the handles to it.
struct Connection {
    shared: Arc<Shared>,
    commands: pw::channel::Sender<Command>,
    thread: Option<JoinHandle<()>>,
}

impl Connection {
    fn open() -> Result<Self, MixerError> {
        let shared = Arc::new(Shared {
            status: Mutex::new(Status::Waiting),
            changed: Condvar::new(),
        });
        let (commands, receiver) = pw::channel::channel();
        let thread = std::thread::Builder::new()
            .name("rmpd-pw-mixer".to_owned())
            .spawn({
                let shared = shared.clone();
                move || {
                    let reason = run(&shared, receiver).unwrap_or_else(|e| e);
                    shared.publish(Status::Closed(reason));
                }
            })
            .map_err(|e| backend(format!("cannot start the PipeWire thread: {e}")))?;
        Ok(Self {
            shared,
            commands,
            thread: Some(thread),
        })
    }

    fn is_closed(&self) -> bool {
        matches!(*self.shared.status.lock(), Status::Closed(_))
            || self.thread.as_ref().is_none_or(JoinHandle::is_finished)
    }

    fn set_volume(&self, percent: u8) -> Result<(), MixerError> {
        let mut status = self.shared.status.lock();
        self.shared
            .changed
            .wait_while_for(&mut status, |s| *s == Status::Waiting, SET_TIMEOUT);
        status.volume()?;
        drop(status);
        let (reply, answer) = sync_channel(1);
        self.commands
            .send(Command::SetVolume(percent, reply))
            .map_err(|_| backend("the PipeWire thread is gone"))?;
        answer
            .recv_timeout(SET_TIMEOUT)
            .map_err(|_| backend("the PipeWire thread does not answer"))?
            .map_err(backend)
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Quit);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Volume of PipeWire's default sink.
#[derive(Default)]
pub struct PipeWireMixer {
    connection: Mutex<Option<Arc<Connection>>>,
}

impl PipeWireMixer {
    /// The current connection, or a new one when there is none or it closed.
    fn connection(&self) -> Result<Arc<Connection>, MixerError> {
        let mut slot = self.connection.lock();
        if let Some(connection) = slot.as_ref().filter(|c| !c.is_closed()) {
            return Ok(connection.clone());
        }
        let connection = Arc::new(Connection::open()?);
        *slot = Some(connection.clone());
        Ok(connection)
    }
}

impl Mixer for PipeWireMixer {
    fn name(&self) -> &str {
        "pipewire"
    }

    fn set_volume(&self, v: u8) -> Result<(), MixerError> {
        self.connection()?.set_volume(v.min(100))
    }

    fn volume(&self) -> Result<u8, MixerError> {
        self.connection()?.shared.status.lock().volume()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(object: Object) -> Object {
        let bytes = to_bytes(object).unwrap();
        to_object(Pod::from_bytes(&bytes)).unwrap()
    }

    fn route(direction: u32, gains: &[f32]) -> Object {
        let mut route = route_param(3, 7, gains);
        route.properties.push(Property::new(
            spa_sys::SPA_PARAM_ROUTE_direction,
            Value::Id(Id(direction)),
        ));
        route
    }

    #[test]
    fn volume_follows_the_cubic_scale() {
        assert_eq!(percent_to_gain(0), 0.0);
        assert_eq!(percent_to_gain(50), 0.125);
        assert_eq!(percent_to_gain(100), 1.0);
        assert_eq!(percent_to_gain(200), 1.0);
    }

    #[test]
    fn volume_round_trip_is_exact() {
        for p in 0..=100 {
            assert_eq!(gains_to_percent(&[percent_to_gain(p); 2]), p);
        }
    }

    #[test]
    fn unequal_and_amplified_channels_read_as_one_volume() {
        assert_eq!(gains_to_percent(&[0.25, 0.0]), 50);
        assert_eq!(gains_to_percent(&[3.0, 3.0]), 100);
    }

    #[test]
    fn sink_name_reads_the_metadata_value() {
        assert_eq!(
            sink_name(r#"{ "name": "alsa_output.usb \"A\"" }"#).as_deref(),
            Some("alsa_output.usb \"A\"")
        );
        for bad in ["", "{}", r#"{"name":3}"#, "alsa_output"] {
            assert_eq!(sink_name(bad), None, "{bad}");
        }
    }

    #[test]
    fn props_param_sets_the_channel_gains() {
        let props = round_trip(props_param(&[0.5, 0.25]));
        assert_eq!(props.type_, spa_sys::SPA_TYPE_OBJECT_Props);
        assert_eq!(props.id, spa_sys::SPA_PARAM_Props);
        assert_eq!(props_gains(&props), Some(vec![0.5, 0.25]));
    }

    #[test]
    fn route_param_sets_and_saves_the_channel_gains() {
        let route = round_trip(route_param(3, 7, &[0.5, 0.25]));
        assert_eq!(route.type_, spa_sys::SPA_TYPE_OBJECT_ParamRoute);
        assert_eq!(route.id, spa_sys::SPA_PARAM_Route);
        let value = |key| property(&route, key).unwrap();
        assert_eq!(value(spa_sys::SPA_PARAM_ROUTE_index), &Value::Int(3));
        assert_eq!(value(spa_sys::SPA_PARAM_ROUTE_device), &Value::Int(7));
        assert_eq!(value(spa_sys::SPA_PARAM_ROUTE_save), &Value::Bool(true));
        assert_eq!(
            value(spa_sys::SPA_PARAM_ROUTE_props),
            &Value::Object(props_param(&[0.5, 0.25]))
        );
    }

    #[test]
    fn output_route_reads_output_routes_with_a_volume() {
        let output = round_trip(route(spa_sys::SPA_DIRECTION_OUTPUT, &[0.5, 0.25]));
        let expected = Route {
            index: 3,
            gains: vec![0.5, 0.25],
        };
        assert_eq!(output_route(&output), Some((7, expected)));
        assert_eq!(
            output_route(&route(spa_sys::SPA_DIRECTION_INPUT, &[0.5])),
            None
        );
        assert_eq!(
            output_route(&route(spa_sys::SPA_DIRECTION_OUTPUT, &[])),
            None
        );
    }

    /// The volume once it is `expected`, or the last one read within 2 s.
    fn settled(mixer: &PipeWireMixer, expected: u8) -> Result<u8, MixerError> {
        for _ in 0..200 {
            if mixer.volume() == Ok(expected) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        mixer.volume()
    }

    #[test]
    #[ignore = "requires a running PipeWire server; changes its volume"]
    fn volume_is_set_read_and_followed() {
        let (mixer, other) = (PipeWireMixer::default(), PipeWireMixer::default());
        mixer.set_volume(37).expect("set the default sink's volume");
        assert_eq!(mixer.volume(), Ok(37));
        assert_eq!(settled(&other, 37), Ok(37));
        other.set_volume(52).expect("set it from another client");
        assert_eq!(settled(&mixer, 52), Ok(52));
    }
}
