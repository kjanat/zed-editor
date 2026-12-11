use crate::{App, AppContext as _, Global, Task};
use anyhow::{Context as _, Result};
use async_tungstenite::tungstenite::Message;
use dioxus_devtools_types::DevserverMsg;
use futures::StreamExt;
use std::{future::Future, net::SocketAddr, time::Duration};
use subsecond::JumpTable;

const FIRST_RECONNECT_DELAY: Duration = Duration::from_millis(500);
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(30);

struct HotReload {
    _task: Task<()>,
}

impl Global for HotReload {}

pub(crate) fn init(cx: &mut App) {
    if cx.has_global::<HotReload>() {
        return;
    }
    let (Some(address), Some(endpoint)) = (
        dioxus_cli_config::devserver_raw_addr(),
        dioxus_cli_config::devserver_ws_endpoint(),
    ) else {
        log::warn!(
            "GPUI hot reload is enabled, but no dx development server was found. \
             Launch the app with `dx serve --hot-patch` to enable hot reloading."
        );
        return;
    };

    let build_id = dioxus_cli_config::build_id();
    let process_id = std::process::id();
    // Resolve the executable anchor on the foreground thread before any patch can load.
    let reference = subsecond::aslr_reference();
    let endpoint =
        format!("{endpoint}?aslr_reference={reference}&build_id={build_id}&pid={process_id}");
    let (sender, receiver) = async_channel::bounded(16);
    let executor = cx.background_executor().clone();
    let connection = cx.background_spawn(stay_connected(
        address,
        endpoint,
        build_id,
        process_id,
        sender,
        move |delay| executor.timer(delay),
    ));
    let task = cx.spawn(async move |cx| {
        let _connection = connection;
        while let Ok(table) = receiver.recv().await {
            cx.update(|cx| {
                // Patches are executable code from the developer's trusted dx server. Applying
                // them between foreground updates avoids replacing code during a render.
                match unsafe { subsecond::apply_patch(table) } {
                    Ok(()) => {
                        cx.refresh_windows();
                        log::info!("GPUI hot reload applied");
                    }
                    Err(error) => log::error!("GPUI hot reload failed: {error}"),
                }
            });
        }
    });
    cx.set_global(HotReload { _task: task });
}

enum Session {
    Closed,
    ReceiverDropped,
}

async fn stay_connected<Sleep, Delay>(
    address: SocketAddr,
    endpoint: String,
    build_id: u64,
    process_id: u32,
    sender: async_channel::Sender<JumpTable>,
    sleep: Sleep,
) where
    Sleep: Fn(Duration) -> Delay,
    Delay: Future<Output = ()>,
{
    let mut delay = FIRST_RECONNECT_DELAY;
    loop {
        match connect(address, &endpoint).await {
            Ok(websocket) => {
                log::info!("GPUI hot reload connected");
                delay = FIRST_RECONNECT_DELAY;
                match receive_patches(websocket, build_id, process_id, &sender).await {
                    Ok(Session::ReceiverDropped) => return,
                    Ok(Session::Closed) => log::info!("GPUI hot reload disconnected, reconnecting"),
                    Err(error) => {
                        log::warn!("GPUI hot reload disconnected: {error:#}. Reconnecting.")
                    }
                }
            }
            Err(error) => log::debug!("GPUI hot reload could not connect: {error:#}"),
        }
        if sender.is_closed() {
            return;
        }
        sleep(delay).await;
        delay = (delay * 2).min(MAX_RECONNECT_DELAY);
    }
}

async fn connect(
    address: SocketAddr,
    endpoint: &str,
) -> Result<async_tungstenite::WebSocketStream<smol::net::TcpStream>> {
    let stream = smol::net::TcpStream::connect(address)
        .await
        .context("connecting to the dx development server")?;
    let (websocket, _) = async_tungstenite::client_async(endpoint, stream)
        .await
        .context("opening the dx development websocket")?;
    Ok(websocket)
}

async fn receive_patches(
    mut websocket: async_tungstenite::WebSocketStream<smol::net::TcpStream>,
    build_id: u64,
    process_id: u32,
    sender: &async_channel::Sender<JumpTable>,
) -> Result<Session> {
    while let Some(message) = websocket.next().await {
        match message.context("reading the dx development websocket")? {
            Message::Text(text) => {
                let message = serde_json::from_str::<DevserverMsg>(&text)
                    .context("decoding a dx development message")?;
                if let Some(table) = patch_for_process(message, build_id, process_id) {
                    if sender.send(table).await.is_err() {
                        return Ok(Session::ReceiverDropped);
                    }
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
    Ok(Session::Closed)
}

fn patch_for_process(message: DevserverMsg, build_id: u64, process_id: u32) -> Option<JumpTable> {
    match message {
        DevserverMsg::HotReload(message)
            if message.for_build_id == Some(build_id) && message.for_pid == Some(process_id) =>
        {
            message.jump_table
        }
        DevserverMsg::HotReload(message)
            if message.for_build_id == Some(build_id)
                && message.for_pid.is_none()
                && message.jump_table.is_some() =>
        {
            log::warn!(
                "dx replayed a patch without a target process; restart the application to pick up missed changes"
            );
            None
        }
        DevserverMsg::FullReloadCommand => {
            log::warn!("GPUI hot reload requires a full application restart");
            None
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AnyView, Context, Entity, IntoElement, Render, RenderOnce, StyleRefinement, TestAppContext,
        ViewElement, Window, div, prelude::*,
    };
    use dioxus_devtools_types::HotReloadMsg;
    use std::{cell::Cell, rc::Rc};

    fn message(build_id: Option<u64>, process_id: Option<u32>) -> DevserverMsg {
        DevserverMsg::HotReload(HotReloadMsg {
            for_build_id: build_id,
            for_pid: process_id,
            jump_table: Some(JumpTable {
                lib: "unused-test-patch".into(),
                map: Default::default(),
                aslr_reference: 0,
                new_base_address: 0,
                ifunc_count: 0,
            }),
            ..Default::default()
        })
    }

    #[test]
    fn receives_only_matching_patches_over_the_websocket() -> Result<()> {
        smol::block_on(async {
            let listener = smol::net::TcpListener::bind("127.0.0.1:0").await?;
            let address = listener.local_addr()?;
            let (sender, receiver) = async_channel::bounded(16);
            let server = async {
                let (stream, _) = listener.accept().await?;
                let mut websocket = async_tungstenite::accept_async(stream).await?;
                for message in [
                    DevserverMsg::HotPatchStart,
                    DevserverMsg::HotReload(HotReloadMsg::default()),
                    message(Some(3), Some(2)),
                    message(Some(1), Some(3)),
                    message(None, Some(2)),
                    message(Some(1), None),
                    message(Some(1), Some(2)),
                ] {
                    websocket
                        .send(Message::Text(serde_json::to_string(&message)?.into()))
                        .await?;
                }
                websocket.close(None).await?;
                anyhow::Ok(())
            };
            let client = async {
                let websocket = connect(address, &format!("ws://{address}/_dioxus")).await?;
                receive_patches(websocket, 1, 2, &sender).await
            };
            let ((), session) = futures::try_join!(server, client)?;
            assert!(matches!(session, Session::Closed));
            drop(sender);
            assert_eq!(
                receiver.recv().await?.lib,
                std::path::Path::new("unused-test-patch")
            );
            assert!(receiver.recv().await.is_err());
            Ok(())
        })
    }

    #[test]
    fn reconnects_after_the_server_disconnects() -> Result<()> {
        smol::block_on(async {
            let listener = smol::net::TcpListener::bind("127.0.0.1:0").await?;
            let address = listener.local_addr()?;
            let (sender, receiver) = async_channel::bounded(16);
            let patch = Message::Text(serde_json::to_string(&message(Some(1), Some(2)))?.into());
            let server = async move {
                for last_message in [
                    Message::Text("not a dx message".into()),
                    Message::Close(None),
                ] {
                    let (stream, _) = listener.accept().await?;
                    let mut websocket = async_tungstenite::accept_async(stream).await?;
                    websocket.send(patch.clone()).await?;
                    websocket.send(last_message).await?;
                }
                anyhow::Ok(())
            };
            let client = stay_connected(
                address,
                format!("ws://{address}/_dioxus"),
                1,
                2,
                sender,
                |_| async {
                    smol::Timer::after(Duration::from_millis(1)).await;
                },
            );
            let consumer = async move {
                receiver.recv().await?;
                receiver.recv().await?;
                anyhow::Ok(())
            };
            let (server, (), consumer) = futures::join!(server, client, consumer);
            server?;
            consumer
        })
    }

    #[test]
    fn stops_reconnecting_when_the_receiver_is_dropped() -> Result<()> {
        smol::block_on(async {
            let listener = smol::net::TcpListener::bind("127.0.0.1:0").await?;
            let address = listener.local_addr()?;
            let (sender, receiver) = async_channel::bounded(16);
            drop(receiver);
            let server = async {
                let (stream, _) = listener.accept().await?;
                let mut websocket = async_tungstenite::accept_async(stream).await?;
                websocket
                    .send(Message::Text(
                        serde_json::to_string(&message(Some(1), Some(2)))?.into(),
                    ))
                    .await?;
                anyhow::Ok(websocket)
            };
            let reconnects = Cell::new(0);
            let client = stay_connected(
                address,
                format!("ws://{address}/_dioxus"),
                1,
                2,
                sender,
                |_| {
                    reconnects.set(reconnects.get() + 1);
                    async {}
                },
            );
            let (server, ()) = futures::join!(server, client);
            server?;
            assert_eq!(reconnects.get(), 0);
            Ok(())
        })
    }

    struct Child {
        count: usize,
        renders: Rc<Cell<usize>>,
    }

    impl Render for Child {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.renders.set(self.renders.get() + 1);
            div()
        }
    }

    struct Component(Rc<Cell<usize>>);

    impl RenderOnce for Component {
        fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
            self.0.set(self.0.get() + 1);
            div()
        }
    }

    impl IntoElement for Component {
        type Element = ViewElement<Self>;

        fn into_element(self) -> Self::Element {
            ViewElement::new(self)
        }
    }

    struct Root {
        child: Entity<Child>,
        erased: bool,
        component_renders: Rc<Cell<usize>>,
    }

    impl Render for Root {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let element = div().child(Component(self.component_renders.clone()));
            if self.erased {
                element.child(AnyView::from(self.child.clone()).cached(StyleRefinement::default()))
            } else {
                element.child(self.child.clone().cached(StyleRefinement::default()))
            }
        }
    }

    #[gpui::test]
    fn refresh_renders_cached_views_without_recreating_state(cx: &mut TestAppContext) {
        check_cached_views(cx).expect("render and refresh cached windows");
    }

    fn check_cached_views(cx: &mut TestAppContext) -> Result<()> {
        for erased in [false, true] {
            let renders = Rc::new(Cell::new(0));
            let component_renders = Rc::new(Cell::new(0));
            let child = cx.new(|_| Child {
                count: 7,
                renders: renders.clone(),
            });
            let window = cx.add_window(|_, _| Root {
                child: child.clone(),
                erased,
                component_renders: component_renders.clone(),
            });
            cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))?;
            let initial_renders = renders.get();
            let initial_component_renders = component_renders.get();
            assert!(initial_renders > 0);
            assert!(initial_component_renders > 0);

            cx.update(|cx| cx.refresh_windows());
            cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))?;
            assert!(renders.get() > initial_renders);
            assert!(component_renders.get() > initial_component_renders);
            assert_eq!(child.read_with(cx, |child, _| child.count), 7);
        }
        Ok(())
    }
}
