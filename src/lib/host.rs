use std::time::Duration;

use futures_util::{SinkExt, StreamExt, TryFutureExt};
use serde::Deserialize;
use tokio::{sync::{mpsc::{self, UnboundedSender}, watch}, time::timeout};
use tokio_stream::wrappers::UnboundedReceiverStream;
use warp::ws::{Message, WebSocket};

use crate::lib::game::SingletonConn;

use super::{
    game::{BaseMessage, PlayerMessage, RevealMessage, RoundType, StateType},
    AsyncGameList, Game,
};

#[derive(Deserialize)]
pub struct CorrectMessage {
    request: String,
    pub correct: bool,
}

pub async fn host_connected(games: AsyncGameList, lobby_id: String, ws: WebSocket) {
    let game_lock = match games.read().await.get(&lobby_id) {
        Some(Some(g)) => g.clone(),
        _ => {
            ws.close().await;
            return;
        }
    };
    let (mut ws_tx, mut ws_rx) = ws.split();
    let (tx, rx) = mpsc::unbounded_channel();
    let mut rx = UnboundedReceiverStream::new(rx);

    let (pong_tx, pong_rx) = watch::channel(None);

    if game_lock.write().await.host_connected(tx, pong_rx).await.is_err() {
        // There is already a host connected
        ws_tx.send(Message::close()).await;
        return;
    }

    tokio::task::spawn(async move {
        while let Some(message) = rx.next().await {
            ws_tx
                .send(message)
                .unwrap_or_else(|e| {
                    eprintln!("websocket send error: {}", e);
                })
                .await;
        }
    });

    game_lock.write().await.send_state();

    while let Some(msg) = ws_rx.next().await {
        let msg = match msg {
            Ok(s) => s,
            Err(e) => {
                eprintln!("Websocket error: {}", e);
                break;
            }
        };

        let txt = match msg.to_str() {
            Ok(s) => s,
            Err(_) => {
                if msg.is_close() {
                    break;
                }
                eprintln!("Received non-text Websocket message");
                continue;
            }
        };

        let msg: BaseMessage = match serde_json::from_str(txt) {
            Ok(m) => m,
            Err(e) => {
                eprintln!("Deserialization Error: {}", e);
                break;
            }
        };

        let mut game = game_lock.write().await;
        match msg.request.as_str() {
            "open" => game.set_buzzers_open(true, game_lock.clone()),
            "close" => game.set_buzzers_open(false, game_lock.clone()),
            "correct" => {
                let msg: CorrectMessage = match serde_json::from_str(txt) {
                    Ok(m) => m,
                    Err(e) => {
                        eprintln!("Deserialization Error: {}", e);
                        break;
                    }
                };

                game.correct(msg.correct, game_lock.clone());
            }
            "player" => {
                let msg: PlayerMessage = match serde_json::from_str(txt) {
                    Ok(m) => m,
                    Err(e) => {
                        eprintln!("Deserialization Error: {}", e);
                        break;
                    }
                };

                game.player(msg.player);
            }
            "reveal" => {
                let msg: RevealMessage = match serde_json::from_str(txt) {
                    Ok(m) => m,
                    Err(e) => {
                        eprintln!("Deserialization Error: {}", e);
                        continue;
                    }
                };

                game.reveal(msg.row, msg.col, game_lock.clone());
            }
            "continue" => game.force_continue(),
            _ => {}
        };
        game.send_state();
    }

    game_lock.write().await.host_disconnected();
}

enum ConnectError {
    Conflict,
}

impl Game {
    async fn host_connected(&mut self, tx: UnboundedSender<Message>, pong_rx: watch::Receiver<Option<Message>>) -> Result<(), ConnectError> {
        if let Some(host) = &self.host {
            let existing_tx = &host.ws_tx;
            // If pinging the existing ws fails, we'll consider it dead
            if existing_tx.send(Message::ping(Vec::new())).is_ok() {
                let mut existing_pong_rx = host.pong_rx.clone();
                let handle = tokio::spawn(async move {
                    timeout(Duration::from_secs(3), async move {
                        existing_pong_rx.wait_for(|it| it.is_some());
                    })
                });
                if handle.await.is_ok() {
                    return Err(ConnectError::Conflict);
                }
            }
        }
        self.host = Some(SingletonConn {
            ws_tx: tx,
            pong_rx: pong_rx,
        });

        self.send_state();
        Ok(())
        
    }
    fn host_disconnected(&mut self) {
        if let Some(host) = &self.host {
            host.ws_tx.send(Message::close());
        }
        self.host = None;
    }

    fn player(&mut self, player: String) {
        self.state.active_player = Some(player);
        self.send_state();
    }
}
