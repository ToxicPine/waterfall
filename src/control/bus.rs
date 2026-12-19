//! One unicast endpoint on the primary application's session bus connection.
use super::*;
use anyhow::{Context, Result};
use relm4::gtk::{gio, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

pub(super) const PATH: &str = "/io/github/ToxicPine/Waterfall/Control";
pub(super) const IFACE: &str = "io.github.ToxicPine.Waterfall.Control1";
pub(super) const LIMIT: usize = 65536;

const XML: &str = r#"<node><interface name="io.github.ToxicPine.Waterfall.Control1">
<method name="Call"><arg type="s" direction="in"/><arg type="s" direction="out"/></method>
<signal name="Event"><arg type="s"/></signal></interface></node>"#;

pub(crate) type Answer = oneshot::Sender<Result<Reply, Failure>>;
pub(crate) enum Input {
    Call {
        peer: String,
        connected: CancellationToken,
        call: Call,
        answer: Answer,
    },
    Lost(String),
}
#[derive(Default, Clone)]
struct Peer {
    connected: CancellationToken,
    inflight: Rc<Cell<usize>>,
}
pub(crate) struct Server {
    conn: gio::DBusConnection,
    registration: Option<gio::RegistrationId>,
    _loss: gio::SignalSubscription,
}
impl Drop for Server {
    fn drop(&mut self) {
        if let Some(id) = self.registration.take()
            && let Err(e) = self.conn.unregister_object(id)
        {
            tracing::warn!(error=%e,"unregistering control interface");
        }
    }
}
impl Server {
    pub fn register(conn: gio::DBusConnection, send: impl Fn(Input) + 'static) -> Result<Self> {
        let iface = gio::DBusNodeInfo::for_xml(XML)?
            .lookup_interface(IFACE)
            .context("Missing control interface")?;
        let peers = Rc::new(RefCell::new(HashMap::<String, Peer>::new()));
        let send = Rc::new(send);
        let lost = send.clone();
        let tracked = peers.clone();
        let loss = watch_names(&conn, move |name| {
            if let Some(peer) = tracked.borrow_mut().remove(&name) {
                peer.connected.cancel();
                lost(Input::Lost(name));
            }
        });

        let registration = conn
            .register_object(PATH, &iface)
            .method_call(move |_, sender, _, _, _, params, inv| {
                let Some(peer) = sender.filter(|p| p.starts_with(':')) else {
                    return inv.return_dbus_error(
                        "org.freedesktop.DBus.Error.AccessDenied",
                        "No unique name",
                    );
                };
                let line = params.child_value(0);
                let (id, call) = decode(line.str().unwrap_or_default());
                let call = match call {
                    Ok(call) => call,
                    Err(e) => return respond(inv, id, Err(e)),
                };
                let Peer {
                    connected,
                    inflight,
                } = peers.borrow_mut().entry(peer.into()).or_default().clone();
                if inflight.get() >= 8 {
                    return respond(inv, id, Err(Failure::Busy));
                }
                inflight.set(inflight.get() + 1);

                let (answer, rx) = oneshot::channel();
                let request = Input::Call {
                    peer: peer.into(),
                    connected,
                    call,
                    answer,
                };
                let send = send.clone();
                // Let key events and controller loss preempt queued bus work.
                glib::idle_add_local_once(move || send(request));
                glib::spawn_future_local(async move {
                    let reply = rx.await.unwrap_or(Err(Failure::Unavailable));
                    inflight.set(inflight.get() - 1);
                    respond(inv, id, reply);
                });
            })
            .build()?;
        Ok(Self {
            conn,
            registration: Some(registration),
            _loss: loss,
        })
    }
    pub fn emit(&self, peer: &str, event: &Event) {
        let line = serde_json::to_string(&Notification {
            jsonrpc: Version::V2,
            event: event.clone(),
        })
        .expect("serializable control event");
        if let Err(e) = self.conn.emit_signal(
            Some(peer),
            PATH,
            IFACE,
            "Event",
            Some(&(line,).to_variant()),
        ) {
            tracing::warn!(error=%e,"sending control event");
        }
    }
}

pub(super) fn watch_names(
    conn: &gio::DBusConnection,
    lost: impl Fn(String) + 'static,
) -> gio::SignalSubscription {
    conn.subscribe_to_signal(
        Some("org.freedesktop.DBus"),
        Some("org.freedesktop.DBus"),
        Some("NameOwnerChanged"),
        Some("/org/freedesktop/DBus"),
        None,
        gio::DBusSignalFlags::NONE,
        move |s| {
            if let Some((name, _, new)) = s.parameters.get::<(String, String, String)>()
                && new.is_empty()
            {
                lost(name);
            }
        },
    )
}

fn respond(inv: gio::DBusMethodInvocation, id: Option<RequestId>, reply: Result<Reply, Failure>) {
    let line = id
        .map(|id| {
            let jsonrpc = Version::V2;
            let response = match reply {
                Ok(result) => Response::Success {
                    jsonrpc,
                    id,
                    result,
                },
                Err(e) => Response::Error {
                    jsonrpc,
                    id,
                    error: e.into(),
                },
            };
            serde_json::to_string(&response).expect("serializable control response")
        })
        .unwrap_or_default();
    inv.return_value(Some(&(line,).to_variant()));
}

fn decode(line: &str) -> (Option<RequestId>, Result<Call, Failure>) {
    use Failure::*;
    let invalid = |e| (Some(RequestId::Null), Err(e));
    if line.len() > LIMIT {
        return invalid(InvalidRequest);
    }
    let mut value = match serde_json::from_str::<serde_json::Value>(line) {
        Ok(v) => v,
        Err(_) => return invalid(ParseError),
    };
    let Some(obj) = value.as_object_mut() else {
        return invalid(InvalidRequest);
    };
    if obj.get("jsonrpc").and_then(|v| v.as_str()) != Some("2.0")
        || !obj.get("method").is_some_and(|v| v.is_string())
    {
        return invalid(InvalidRequest);
    }
    let id = match obj
        .get("id")
        .map(|v| serde_json::from_value(v.clone()))
        .transpose()
    {
        Ok(id) => id,
        Err(_) => return invalid(InvalidRequest),
    };
    // Leave notifications unanswered and never grant anonymous control.
    if id.is_none() {
        return (None, Err(InvalidRequest));
    }
    if obj
        .keys()
        .any(|k| !matches!(k.as_str(), "jsonrpc" | "id" | "method" | "params"))
    {
        return (id, Err(InvalidRequest));
    }
    let call = match serde_json::from_str::<Request>(line) {
        Ok(Request {
            call: Call::Unknown,
            ..
        }) => Err(MethodNotFound),
        Ok(request) => Ok(request.call),
        Err(_) => {
            // The adjacent tag decoder expects no content for the catch-all.
            // Retry just its tag to distinguish unknown methods from bad arguments.
            obj.remove("params");
            if matches!(
                serde_json::from_value::<Request>(value),
                Ok(Request {
                    call: Call::Unknown,
                    ..
                })
            ) {
                Err(MethodNotFound)
            } else {
                Err(InvalidParams)
            }
        }
    };
    (id, call)
}

#[test]
fn wire_envelope_and_typed_contract_agree() {
    let good = r#"{"jsonrpc":"2.0","id":null,"method":"session.mute","params":{"muted":true,"lease_id":"30529721-d781-47b6-b195-676d83752666"}}"#;
    assert!(matches!(
        decode(good),
        (Some(RequestId::Null), Ok(Call::Mute(_)))
    ));
    assert!(matches!(
        decode(&good.replace("session.mute", "human.approve")).1,
        Err(Failure::MethodNotFound)
    ));
    assert!(matches!(
        decode(&good.replace("muted", "approved")).1,
        Err(Failure::InvalidParams)
    ));
    assert!(matches!(
        decode(&good.replace("true", "true,\"extra\":null")).1,
        Err(Failure::InvalidParams)
    ));
    assert!(matches!(
        decode(&good.replace("2.0", "1.0")).1,
        Err(Failure::InvalidRequest)
    ));
    assert!(matches!(
        decode(&good.replace("\"id\":null,", "")),
        (None, Err(_))
    ));
    assert!(matches!(decode("{").1, Err(Failure::ParseError)));
}
