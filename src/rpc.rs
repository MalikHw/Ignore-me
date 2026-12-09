//! Discord RPC "Test RPC" feature, run on its own thread with a tokio runtime
//! so the egui thread never blocks.

use discord_sdk as ds;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::Duration;

pub enum RpcCommand {
    Connect { app_id: String },
    Disconnect,
}

pub enum RpcEvent {
    Connecting { app_id: String },
    Connected { app_id: String },
    Disconnected,
    Failed(String),
}

struct Client {
    discord: ds::Discord,
    // Keep the wheel alive so the handler keeps receiving events.
    _wheel: ds::wheel::Wheel,
}

async fn connect(app_id: i64) -> Result<Client, String> {
    let (wheel, handler) = ds::wheel::Wheel::new(Box::new(|err| eprintln!("Discord RPC error: {err:?}")));
    let mut user = wheel.user();

    let discord = ds::Discord::new(ds::DiscordApp::PlainId(app_id), ds::Subscriptions::ACTIVITY, Box::new(handler))
        .map_err(|e| format!("unable to create Discord client: {e}"))?;

    // Wait for the handshake, but don't hang forever if Discord isn't running.
    tokio::time::timeout(Duration::from_secs(15), user.0.changed())
        .await
        .map_err(|_| "Timed out waiting for Discord (is it running?)".to_string())?
        .map_err(|e| e.to_string())?;

    match &*user.0.borrow() {
        ds::wheel::UserState::Connected(_) => {}
        ds::wheel::UserState::Disconnected(err) => return Err(format!("failed to connect to Discord: {err}")),
    }

    discord
        .update_activity(ds::activity::ActivityBuilder::default())
        .await
        .map_err(|e| format!("Failed to update activity: {e}"))?;

    Ok(Client { discord, _wheel: wheel })
}

/// Spawns the worker. `notify` is called after every event so the UI can repaint.
pub fn spawn(notify: impl Fn() + Send + 'static) -> (Sender<RpcCommand>, Receiver<RpcEvent>) {
    let (cmd_tx, cmd_rx) = channel::<RpcCommand>();
    let (evt_tx, evt_rx) = channel::<RpcEvent>();

    std::thread::spawn(move || {
        let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().worker_threads(2).build() {
            Ok(rt) => rt,
            Err(e) => {
                let _ = evt_tx.send(RpcEvent::Failed(format!("Failed to start runtime: {e}")));
                notify();
                return;
            }
        };

        let mut client: Option<Client> = None;
        while let Ok(cmd) = cmd_rx.recv() {
            if let Some(old) = client.take() {
                rt.block_on(old.discord.disconnect());
            }
            match cmd {
                RpcCommand::Connect { app_id } => {
                    let Ok(id) = app_id.parse::<i64>() else {
                        let _ = evt_tx.send(RpcEvent::Failed(format!("Invalid app id: {app_id}")));
                        notify();
                        continue;
                    };
                    let _ = evt_tx.send(RpcEvent::Connecting { app_id: app_id.clone() });
                    notify();
                    match rt.block_on(connect(id)) {
                        Ok(c) => {
                            client = Some(c);
                            let _ = evt_tx.send(RpcEvent::Connected { app_id });
                        }
                        Err(e) => {
                            let _ = evt_tx.send(RpcEvent::Failed(e));
                        }
                    }
                }
                RpcCommand::Disconnect => {
                    let _ = evt_tx.send(RpcEvent::Disconnected);
                }
            }
            notify();
        }
    });

    (cmd_tx, evt_rx)
}
