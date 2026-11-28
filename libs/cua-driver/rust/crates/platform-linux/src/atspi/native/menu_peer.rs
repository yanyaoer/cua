// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A menu command's `doAction` over a one-shot peer connection to the
//! application, so a command that opens a modal dialog does not stall the
//! application's connection to the accessibility bus.
//!
//! atk-bridge replies to `DoAction` and then runs the action inside the same
//! dispatch. A GTK menu item whose `activate` calls `gtk_dialog_run` (Save As,
//! Open, Print) spins a nested main loop there, and the bridge's source for
//! that connection is not re-entered while it is dispatching: every later
//! request on the connection (reading the tree, pressing the dialog's
//! buttons) waits until the dialog closes, so the whole application looks
//! hung. atk-bridge also serves each application on a private socket
//! (`Application.GetApplicationBusAddress`) with one source per peer
//! connection. A command sent there stalls only that peer connection, which
//! is dropped as soon as the reply arrives; the bus connection keeps
//! answering, dialog included.
//!
//! The peer route is best effort and never acts twice. The address query,
//! the connect and the handshake send nothing that acts; when any of them
//! fails or does not finish within [`PEER_SETUP_BUDGET`] the command goes
//! over the bus exactly as before (LibreOffice advertises a socket its main
//! loop never services, so it ends up here). A peer reply saying the object,
//! method or interface is unknown means the command never ran, so it also
//! goes over the bus. Any other outcome of a command sent on the peer is
//! final: answered, unanswered or an error reply, it is not sent again.
//!
//! Only this one call uses the peer. Reads stay on the shared bus
//! connection, and the shared connection keeps `p2p` peer discovery off
//! (see the atspi-connection entry in this crate's Cargo.toml).

use std::time::Duration;

use anyhow::Result;
use atspi::proxy::action::ActionProxy;
use atspi::proxy::application::ApplicationProxy;

use super::{call, do_action, remaining_budget, InputMayHaveLanded};

/// Most of the operation budget the peer setup may spend before the command
/// falls back to the bus.
const PEER_SETUP_BUDGET: Duration = Duration::from_millis(750);

/// Send `doAction(index)` to `action`'s object over a one-shot peer
/// connection when the application offers one, otherwise over `action`'s own
/// connection. Same contract as [`do_action`]: `Some(accepted)` is the
/// toolkit's answer, `None` an unanswered call (dispatched, outcome unknown),
/// and an error reply is [`InputMayHaveLanded`].
pub(super) async fn do_menu_action(action: &ActionProxy<'_>, index: i32) -> Result<Option<bool>> {
    if let Some(peer) = peer_connection(action).await {
        let sent = peer_do_action(&peer, action, index).await;
        // Closing never waits on the app: a dialog may still hold the
        // dispatch of this connection, and the reply is already in.
        drop(peer);
        if let Some(outcome) = sent {
            return outcome;
        }
    }
    do_action(action, index).await
}

/// A peer connection to the application that owns `action`'s object, or
/// `None` when it offers none or the setup did not finish in time. Nothing
/// sent here acts.
async fn peer_connection(action: &ActionProxy<'_>) -> Option<zbus::Connection> {
    let budget = (remaining_budget() / 2).min(PEER_SETUP_BUDGET);
    if budget.is_zero() {
        return None;
    }
    let bus = action.inner();
    let setup = async {
        let app = ApplicationProxy::builder(bus.connection())
            .destination(bus.destination().to_owned())
            .ok()?
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
            .ok()?;
        let address = app.get_application_bus_address().await.ok()?;
        if address.is_empty() {
            return None;
        }
        zbus::connection::Builder::address(address.as_str())
            .ok()?
            .p2p()
            .build()
            .await
            .ok()
    };
    tokio::time::timeout(budget, setup).await.ok().flatten()
}

/// `doAction(index)` on the peer. `None` when it was not sent, or the peer
/// replied that it does not know the object, method or interface: nothing
/// ran, and the caller sends it over the bus.
async fn peer_do_action(
    peer: &zbus::Connection,
    action: &ActionProxy<'_>,
    index: i32,
) -> Option<Result<Option<bool>>> {
    let bus = action.inner();
    let proxy = ActionProxy::builder(peer)
        .destination(bus.destination().to_owned())
        .ok()?
        .path(bus.path().to_owned())
        .ok()?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .ok()?;
    match call(proxy.do_action(index)).await {
        Some(Ok(accepted)) => Some(Ok(Some(accepted))),
        Some(Err(zbus::Error::MethodError(name, ..))) if never_ran(name.as_str()) => None,
        Some(Err(error)) => Some(Err(
            InputMayHaveLanded(format!("doAction failed: {error}")).into()
        )),
        None => Some(Ok(None)),
    }
}

/// Error replies that mean the call was never dispatched to the object.
fn never_ran(error_name: &str) -> bool {
    matches!(
        error_name,
        "org.freedesktop.DBus.Error.UnknownObject"
            | "org.freedesktop.DBus.Error.UnknownMethod"
            | "org.freedesktop.DBus.Error.UnknownInterface"
            | "org.freedesktop.DBus.Error.ServiceUnknown"
    )
}

#[cfg(test)]
mod menu_peer_tests {
    //! A fake application that dispatches like atk-bridge: one message at a
    //! time per connection, and a command that opens a modal dialog keeps
    //! that connection's dispatch until the dialog closes. Runs over socket
    //! pairs, so it needs no dbus-daemon (the release build root has none).

    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use atspi::proxy::accessible::AccessibleProxy;
    use atspi::proxy::action::ActionProxy;
    use tokio::net::{UnixListener, UnixStream};

    use super::super::{bounded_for, run_menu_command, runtime};

    const APP: &str = "org.cua.FakeMenuApp";
    const ROOT: &str = "/org/a11y/atspi/accessible/root";
    const SAVE_AS: &str = "/org/a11y/atspi/accessible/save_as";
    /// How long the fake's dialog stays open (holds a connection).
    const DIALOG: Duration = Duration::from_secs(5);

    type Log = Arc<Mutex<Vec<String>>>;

    /// One connection's dispatch: a handler holds it while it runs.
    #[derive(Clone, Default)]
    struct Dispatch(Arc<tokio::sync::Mutex<()>>);

    struct Root(Dispatch);
    #[zbus::interface(name = "org.a11y.atspi.Accessible")]
    impl Root {
        async fn get_role_name(&self) -> String {
            let _dispatch = self.0 .0.lock().await;
            "application".into()
        }
    }

    struct Application {
        dispatch: Dispatch,
        peer_address: String,
    }
    #[zbus::interface(name = "org.a11y.atspi.Application")]
    impl Application {
        async fn get_application_bus_address(&self) -> String {
            let _dispatch = self.dispatch.0.lock().await;
            self.peer_address.clone()
        }
    }

    /// File > Save As...: replies, then opens a modal dialog inside the same
    /// dispatch, like atk-bridge's `impl_DoAction` over `gtk_dialog_run`.
    struct SaveAs {
        dispatch: Dispatch,
        route: &'static str,
        log: Log,
    }
    #[zbus::interface(name = "org.a11y.atspi.Action")]
    impl SaveAs {
        async fn do_action(&self, index: i32) -> bool {
            let dialog = self.dispatch.0.clone().lock_owned().await;
            self.log
                .lock()
                .unwrap()
                .push(format!("{}:{index}", self.route));
            tokio::spawn(async move {
                tokio::time::sleep(DIALOG).await;
                drop(dialog);
            });
            true
        }
    }

    /// What the fake offers at `GetApplicationBusAddress`.
    #[derive(Clone, Copy, Debug)]
    enum Peer {
        /// A socket serving the same objects, one dispatch per connection.
        Serves,
        /// No socket (an empty address).
        Absent,
        /// A socket that accepts and never completes the handshake.
        Silent,
        /// A socket whose connections serve other objects: the command's
        /// object is unknown there (UnknownObject), so it never ran.
        Empty,
    }

    struct Fake {
        client: zbus::Connection,
        _service: zbus::Connection,
        _dir: tempfile::TempDir,
    }

    fn fake_app(peer: Peer, log: Log) -> Fake {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("socket");
        runtime().block_on(async {
            let peer_address = match peer {
                Peer::Absent => String::new(),
                _ => format!("unix:path={}", socket.display()),
            };
            if !matches!(peer, Peer::Absent) {
                let listener = UnixListener::bind(&socket).unwrap();
                let log = log.clone();
                tokio::spawn(async move {
                    let mut held = Vec::new();
                    while let Ok((stream, _)) = listener.accept().await {
                        match peer {
                            Peer::Silent => held.push(stream),
                            Peer::Serves => {
                                let builder = serve(stream)
                                    .serve_at(
                                        SAVE_AS,
                                        SaveAs {
                                            dispatch: Dispatch::default(),
                                            route: "peer",
                                            log: log.clone(),
                                        },
                                    )
                                    .unwrap();
                                tokio::spawn(keep(builder));
                            }
                            Peer::Empty => {
                                let builder = serve(stream)
                                    .serve_at(ROOT, Root(Dispatch::default()))
                                    .unwrap();
                                tokio::spawn(keep(builder));
                            }
                            Peer::Absent => unreachable!(),
                        }
                    }
                });
            }
            let dispatch = Dispatch::default();
            let (app_end, driver_end) = UnixStream::pair().unwrap();
            let service = serve(app_end)
                .serve_at(ROOT, Root(dispatch.clone()))
                .unwrap()
                .serve_at(
                    ROOT,
                    Application {
                        dispatch: dispatch.clone(),
                        peer_address,
                    },
                )
                .unwrap()
                .serve_at(
                    SAVE_AS,
                    SaveAs {
                        dispatch,
                        route: "bus",
                        log,
                    },
                )
                .unwrap()
                .build();
            let client = zbus::connection::Builder::unix_stream(driver_end)
                .p2p()
                .build();
            let (service, client) = tokio::try_join!(service, client).unwrap();
            Fake {
                client,
                _service: service,
                _dir: dir,
            }
        })
    }

    /// The application's end of one connection.
    fn serve(stream: UnixStream) -> zbus::connection::Builder<'static> {
        zbus::connection::Builder::unix_stream(stream)
            .server(zbus::Guid::generate())
            .unwrap()
            .p2p()
    }

    /// Build the application's end and keep it open for the rest of the
    /// test process.
    async fn keep(builder: zbus::connection::Builder<'static>) {
        let _connection = builder.build().await.unwrap();
        std::future::pending::<()>().await;
    }

    fn save_as(client: &zbus::Connection) -> ActionProxy<'static> {
        runtime().block_on(async {
            ActionProxy::builder(client)
                .destination(APP)
                .unwrap()
                .path(SAVE_AS)
                .unwrap()
                .cache_properties(zbus::proxy::CacheProperties::No)
                .build()
                .await
                .unwrap()
        })
    }

    /// Read the application's root role over the driver's connection, the
    /// first call of every tree walk. `None` when it does not answer in time.
    fn read_root(client: &zbus::Connection, budget: Duration) -> Option<String> {
        bounded_for(
            budget,
            async {
                let root = AccessibleProxy::builder(client)
                    .destination(APP)?
                    .path(ROOT)?
                    .cache_properties(zbus::proxy::CacheProperties::No)
                    .build()
                    .await?;
                Ok::<_, anyhow::Error>(Some(root.get_role_name().await?))
            },
            || Ok(None),
        )
        .unwrap()
    }

    #[test]
    fn a_menu_command_that_opens_a_dialog_leaves_the_app_readable() {
        let log = Log::default();
        let fake = fake_app(Peer::Serves, log.clone());
        assert_eq!(
            read_root(&fake.client, Duration::from_secs(1)).as_deref(),
            Some("application")
        );
        let action = save_as(&fake.client);
        let sent = bounded_for(
            Duration::from_secs(3),
            run_menu_command(&action, 0, 1),
            || Err(anyhow::anyhow!("operation backstop")),
        );
        assert!(sent.unwrap(), "the command was accepted");

        // The dialog is open for DIALOG. Its app must still answer reads on
        // the driver's connection well before it closes.
        let started = Instant::now();
        let role = read_root(&fake.client, Duration::from_secs(1));
        assert_eq!(
            role.as_deref(),
            Some("application"),
            "the app stopped answering while the dialog was open ({:?})",
            started.elapsed()
        );
        assert_eq!(*log.lock().unwrap(), ["peer:0"], "sent once, on the peer");
    }

    #[test]
    fn without_a_usable_peer_the_command_goes_over_the_bus_once() {
        for peer in [Peer::Absent, Peer::Silent, Peer::Empty] {
            let log = Log::default();
            let fake = fake_app(peer, log.clone());
            let action = save_as(&fake.client);
            let started = Instant::now();
            let sent = bounded_for(
                Duration::from_secs(3),
                run_menu_command(&action, 0, 1),
                || Err(anyhow::anyhow!("operation backstop")),
            );
            assert!(sent.unwrap(), "{peer:?}: the command was accepted");
            assert!(
                started.elapsed() < Duration::from_millis(1500),
                "{peer:?}: the fallback took {:?}",
                started.elapsed()
            );
            assert_eq!(*log.lock().unwrap(), ["bus:0"], "{peer:?}");
        }
    }
}
