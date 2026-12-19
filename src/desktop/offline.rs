//! Driven by scripts/test-orchestration.py in a disposable X server and bus.
//! The application binary contains neither the peer nor the switch driver.
use super::*;
use crate::{
    backend::Backend,
    protocol::{
        ClientEvent, Trace,
        rtc::{Control, WorkerEvent},
    },
    session::{Packet, pair},
};
use serde_json::json;
use tokio::sync::mpsc;

use std::sync::atomic::{AtomicBool, Ordering};
static DENY_NEXT: AtomicBool = AtomicBool::new(false);

pub(super) static MOCK: std::sync::OnceLock<()> = std::sync::OnceLock::new();
#[test]
#[ignore = "run scripts/test-orchestration.py under isolated D-Bus and Xvfb"]
fn desktop() -> Result<()> {
    MOCK.set(()).unwrap();
    run(Options::default(), crate::environment::initialize())
}

pub(super) fn switches(app: &gtk::Application, settings: &AsyncController<Preferences>) {
    let deny = gio::SimpleAction::new("test-deny-control", None);
    deny.connect_activate(|_, _| DENY_NEXT.store(true, Ordering::Relaxed));
    app.add_action(&deny);
    for (index, name) in ["observation", "screenshots", "control"]
        .into_iter()
        .enumerate()
    {
        let action = gio::SimpleAction::new(&format!("test-{name}"), None);
        let settings = settings.sender().clone();
        action.connect_activate(move |_, _| {
            let _ = settings.send(Settings::Toggle(index));
        });
        app.add_action(&action);
    }
}

pub(super) async fn drive(
    opts: Options,
    commands: mpsc::Receiver<ControlCommand>,
    events: mpsc::UnboundedSender<SessionEvent>,
    cancel: CancellationToken,
) -> Result<()> {
    if DENY_NEXT.swap(false, Ordering::Relaxed) {
        return Err(crate::backend::ControlUnavailable::Permission.into());
    }
    let trace = Trace::default();
    let mut backend = Backend::fixture();
    let (session, input, mut peer) = pair(&opts, &trace, &backend.capture);
    let session = session.with_observer(events);
    let server = async {
        let send = |message: serde_json::Value| {
            peer.incoming.send(WorkerEvent::DcRecv {
                raw: message.to_string(),
            })
        };
        send(json!({"type":"session.created","session":{"id":"fixture","state_revision":0}}))
            .await?;
        let mut revision = 0;
        while let Some(packet) = peer.outgoing.recv().await {
            match packet {
                Packet::Frame(_, sent) => {
                    sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?
                }
                Packet::Control(Control::DcSend {
                    event:
                        ClientEvent::Text {
                            event_id,
                            submission_id,
                            text,
                            ..
                        },
                }) => {
                    if text == "stall" {
                        eprintln!("peer paused");
                        std::future::pending::<()>().await;
                    }
                    eprintln!("input received");
                    send(json!({"type":"input.accepted","client_event_id":event_id,
                        "submission_id":submission_id,"delivery":"inference_transport"}))
                    .await?;
                    let task = revision + 1;
                    send(json!({"type":"memory.update","update":{
                        "update_id":format!("u{task}"),"base_revision":revision,"next_task_id":task+1,
                        "upsert_tasks":[{"id":task,"state":"active","hidden":false,"title":"fixture",
                            "request":text,"source":"typed","created":0,"submission_id":submission_id}],
                        "delete_task_ids":if revision>0{vec![revision]}else{vec![]},
                        "upsert_files":[],"delete_file_ids":[]
                    }})).await?;
                    revision += 1;
                }
                _ => {}
            }
        }
        Ok::<_, anyhow::Error>(())
    };
    let mut journal = crate::tasks::Journal::default();
    journal.expect("fixture".into())?;
    tokio::select! {
        biased;
        _ = cancel.cancelled()=>Ok(()),
        result = session.with_journal(journal).run(&mut backend,input,commands)=>result,
        result = server=>result,
    }
}
