//! The bridge has no desktop state, credentials or retry loop. Never transfer a
//! running client's authority to a replacement service after a restart.
use super::bus::*;
use anyhow::{Context, Result, anyhow, ensure};
use relm4::gtk::{gio, glib, prelude::*};
use std::{
    io::{self, BufRead, Read, Write},
    sync::mpsc,
    thread,
};
use tokio::sync::mpsc as channel;

pub fn bridge() -> Result<()> {
    let conn = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE)?;
    let owner = conn
        .call_sync(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "GetNameOwner",
            Some(&(crate::APP_ID,).to_variant()),
            None,
            gio::DBusCallFlags::NO_AUTO_START,
            3000,
            gio::Cancellable::NONE,
        )
        .context("Open Waterfall before starting RPC")?
        .child_get::<String>(0);
    let (out, lines) = mpsc::sync_channel::<Option<String>>(32);
    let (stop, mut stopped) = channel::channel::<anyhow::Error>(1);
    let failed = stop.clone();
    let writer = thread::Builder::new()
        .name("rpc-output".into())
        .spawn(move || {
            let mut stdout = io::stdout().lock();
            while let Ok(Some(line)) = lines.recv() {
                if let Err(error) = writeln!(stdout, "{line}").and_then(|_| stdout.flush()) {
                    let _ =
                        failed.try_send(anyhow::Error::from(error).context("Writing RPC output"));
                    break;
                }
            }
        })
        .context("Starting RPC output thread")?;
    let (input, mut calls) = channel::channel::<String>(8);
    let (end, eof) = tokio::sync::oneshot::channel();
    let failed = stop.clone();
    thread::Builder::new()
        .name("rpc-input".into())
        .spawn(move || {
            let mut stdin = io::stdin().lock();
            loop {
                let mut line = String::new();
                let size = match stdin.by_ref().take((LIMIT + 2) as u64).read_line(&mut line) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(error) => {
                        let _ = failed
                            .try_send(anyhow::Error::from(error).context("Reading RPC input"));
                        return;
                    }
                };
                let trimmed = line.trim_end_matches(['\r', '\n']).len();
                if trimmed > LIMIT || size - trimmed > 2 || line.contains('\0') {
                    let _ = failed.try_send(anyhow!("Invalid or oversized RPC line"));
                    return;
                }
                line.truncate(trimmed);
                if input.try_send(line).is_err() {
                    let _ = failed.try_send(anyhow!("Too many outstanding RPC calls"));
                    return;
                }
            }
            let _ = end.send(());
        })
        .context("Starting RPC input thread")?;
    let output = out.clone();
    let slow = stop.clone();
    let events = conn.subscribe_to_signal(
        Some(&owner),
        Some(IFACE),
        Some("Event"),
        Some(PATH),
        None,
        gio::DBusSignalFlags::NONE,
        move |signal| {
            if output
                .try_send(Some(signal.parameters.child_get(0)))
                .is_err()
            {
                let _ = slow.try_send(anyhow!("RPC output stalled"));
            }
        },
    );
    let service = owner.clone();
    let _loss = watch_names(&conn, move |name| {
        if name == service {
            let _ = stop.try_send(anyhow!("Waterfall disconnected"));
        }
    });
    let forward = async {
        while let Some(line) = calls.recv().await {
            let params = (line,).to_variant();
            let reply = conn
                .call_future(
                    Some(&owner),
                    PATH,
                    IFACE,
                    "Call",
                    Some(&params),
                    None,
                    gio::DBusCallFlags::NO_AUTO_START,
                    15000,
                )
                .await
                .context("Calling Waterfall")?;
            let line = reply.child_get::<String>(0);
            ensure!(
                line.is_empty() || out.try_send(Some(line)).is_ok(),
                "RPC output stalled"
            );
            if calls.is_closed() {
                break;
            }
        }
        Ok::<_, anyhow::Error>(())
    };
    let result = glib::MainContext::default().block_on(async {
        // A one-shot pipe can still read its reply. Never drain queued requests
        // or wait for a blocked screenshot after the client has gone away.
        let disconnect = async {
            let _ = eof.await;
            glib::timeout_future(std::time::Duration::from_millis(250)).await;
        };
        tokio::select! {
            biased;
            why=stopped.recv()=>Err(why.unwrap_or_else(||anyhow!("RPC closed"))),
            _=disconnect=>Ok(()),
            result=forward=>result,
        }
    });
    drop(events);
    // GIO can retain the signal closure until a later main-context iteration.
    // Release authority before waiting for stdout, even if its reader stalls.
    crate::failure::with_cleanup(
        result,
        conn.close_sync(gio::Cancellable::NONE).map_err(Into::into),
        "Closing RPC connection",
    )?;
    if let Err(mpsc::TrySendError::Full(_)) = out.try_send(None) {
        anyhow::bail!("RPC output stalled");
    }
    writer
        .join()
        .map_err(|_| anyhow!("RPC output thread failed"))?;
    // EOF can win the select just before the final stdout flush fails.
    match stopped.try_recv() {
        Ok(error) => Err(error),
        Err(_) => Ok(()),
    }
}
