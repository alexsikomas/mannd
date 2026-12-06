//! # Socket
//!
//! Facilitates communication between the backend and the frontend.
//!
//! A UNIX socket architecture was chosen for this binary as it allows for
//! more decoupling between the frontend and the backend. It also allows the
//! user, if they desire, to run the socket on startup. As long as the frontend
//! handles this appropriately they aren't hassled with entering their sudo
//! password each time.
//!
//! One [`NetworkActor`] lives for as long as the daemon does and serves a
//! single client at a time, any other client is told the daemon is busy.

use clap::Parser;
use futures::{SinkExt, StreamExt};
use mannd::{
    RuntimeContext, UNIX_SOCK_PATH,
    error::ManndError,
    state::{
        actor::NetworkActor,
        messages::{NetworkAction, NetworkState},
    },
    store::ManndStore,
    utils::setup_logging,
    wireless::wifi_config::WifiConfig,
};
use std::{
    error::Error,
    fs::{self, Permissions},
    future::pending,
    io::{self, Write},
    os::unix::fs::{PermissionsExt, chown},
    path::{Path, PathBuf},
    process::ExitCode,
    str::FromStr,
    time::Duration,
};
use tokio::{
    net::{UnixListener, UnixStream},
    signal::unix::{SignalKind, signal},
    sync::{mpsc, oneshot},
};
use tokio_util::{
    bytes::{Bytes, BytesMut},
    codec::{Framed, LengthDelimitedCodec},
};
use tracing::{Level, info};

const SPAWN_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
type Client = Framed<UnixStream, LengthDelimitedCodec>;

#[derive(Parser, Debug)]
#[command(version, about = "mannd socket")]
struct Args {
    #[arg(long)]
    target_uid: u32,
    #[arg(long)]
    spawned: bool,
}

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!("{e}");
            // stderr may be gone if frontend died
            let _ = writeln!(io::stderr(), "mannd-socket: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), Box<dyn Error>> {
    if unsafe { libc::geteuid() } != 0 {
        Err(ManndError::NotRoot)?;
    }

    let args = Args::parse();
    let (ctx, config) = RuntimeContext::load(args.target_uid)?;
    let max_log_level = Level::from_str(&config.debug.max_log_level)?;
    setup_logging(&ctx, Path::new("logs/socket.log"), max_log_level)?;

    let socket = UnixSocketGuard::new(UNIX_SOCK_PATH, ctx.uid).await?;
    let loaded = ManndStore::open(&ctx)?;
    let wifi_config = WifiConfig::load_or_default(&ctx)?;
    let actor = NetworkActor::new(loaded, wifi_config).await?;

    let (action_tx, action_rx) = mpsc::channel(32);
    let (state_tx, mut state_rx) = mpsc::channel(32);
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let actor_task = tokio::spawn(actor.run(action_rx, state_tx, shutdown_rx));

    let mut sigint = signal(SignalKind::interrupt())?;
    let mut sigterm = signal(SignalKind::terminate())?;

    let connect_deadline = tokio::time::sleep(SPAWN_CONNECT_TIMEOUT);
    tokio::pin!(connect_deadline);

    let mut client: Option<Client> = None;
    let mut served = false;

    let res = loop {
        if args.spawned && served && client.is_none() {
            info!("Spawned backend exiting after client disconnect");
            break Ok(());
        }

        tokio::select! {
            accepted = socket.listener.accept() => {
                let stream = match accepted {
                    Ok((stream, _)) => stream,
                    Err(e) => break Err(e),
                };
                let mut new_client = Framed::new(stream, LengthDelimitedCodec::new());

                if client.is_some() {
                    info!("Turning a second client away");
                    let _ = send_state(&mut new_client, &NetworkState::Busy).await;
                    continue;
                }
                client = Some(new_client);
            }
            frame = next_frame(&mut client) => {
                match decode_action(frame) {
                    Some(action) => {
                        served = true;
                        if action_tx.send(action).await.is_err() {
                            break Ok(());
                        }
                    }
                    None => client = None,
                }
            }
            // Always drain actor output even when detached so the actor task never blocks.
            state = state_rx.recv() => {
                let Some(state) = state else { break Ok(()); };
                if let Some(current) = client.as_mut()
                    && let Err(e) = send_state(current, &state).await
                {
                    info!("Could not write to the client, dropping it: {e}");
                    client = None;
                }
            }
            _ = sigint.recv() => break Ok(()),
            _ = sigterm.recv() => break Ok(()),
            () = &mut connect_deadline, if args.spawned && !served && client.is_none() => {
                info!("Timed out waiting for the frontend to connect, exiting.");
                break Ok(());
            }
        }
    };

    info!("Shutting down...");
    drop(client);
    drop(shutdown_tx);
    drop(action_tx);
    let _ = actor_task.await;

    Ok(res?)
}

async fn next_frame(client: &mut Option<Client>) -> Option<io::Result<BytesMut>> {
    match client {
        Some(client) => client.next().await,
        None => pending().await,
    }
}

fn decode_action(frame: Option<io::Result<BytesMut>>) -> Option<NetworkAction> {
    let frame = match frame {
        Some(Ok(frame)) => frame,
        Some(Err(e)) => {
            tracing::warn!("Could not read from the client, dropping it: {e}");
            return None;
        }
        None => {
            info!("Frontend has disconnected.");
            return None;
        }
    };

    postcard::from_bytes(&frame)
        .inspect_err(|e| tracing::warn!("Could not decode a client frame, dropping it: {e}"))
        .ok()
}

async fn send_state(client: &mut Client, state: &NetworkState) -> io::Result<()> {
    match postcard::to_allocvec(state) {
        Ok(bytes) => client.send(Bytes::from(bytes)).await,
        Err(e) => {
            tracing::error!("Could not serialise NetworkState: {e}");
            Ok(())
        }
    }
}

struct UnixSocketGuard {
    path: PathBuf,
    listener: UnixListener,
}

impl UnixSocketGuard {
    async fn new(path: &str, uid: u32) -> Result<Self, ManndError> {
        if UnixStream::connect(path).await.is_ok() {
            return Err(ManndError::AlreadyRunning);
        }

        // Nobody is listening, so anything left at this path is stale.
        let _ = fs::remove_file(path);
        let listener = UnixListener::bind(path)?;
        chown(path, Some(uid), None)?;
        fs::set_permissions(path, Permissions::from_mode(0o600))?;

        Ok(Self {
            path: PathBuf::from(path),
            listener,
        })
    }
}

impl Drop for UnixSocketGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}
