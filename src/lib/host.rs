use std::time::Duration;

use futures_util::{SinkExt, StreamExt, TryFutureExt};
use serde::Deserialize;
use tokio::{sync::{mpsc::{self, UnboundedSender}, watch}, time::timeout};
use tokio_stream::wrappers::UnboundedReceiverStream;
use warp::ws::{Message, WebSocket};

use crate::lib::game::{Connection, SingletonConn};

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

    let res = game_lock.write().await.host.initiate(ws, async |msg: Message| {
        let txt = match msg.to_str() {
            Ok(s) => s,
            Err(_) => {
                eprintln!("Received non-text Websocket message");
                return;
            }
        };

        let msg: BaseMessage = match serde_json::from_str(txt) {
            Ok(m) => m,
            Err(e) => {
                eprintln!("Deserialization Error: {}", e);
                return;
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
                        return;
                    }
                };

                game.correct(msg.correct, game_lock.clone());
            }
            "player" => {
                let msg: PlayerMessage = match serde_json::from_str(txt) {
                    Ok(m) => m,
                    Err(e) => {
                        eprintln!("Deserialization Error: {}", e);
                        return;
                    }
                };

                game.player(msg.player);
            }
            "reveal" => {
                let msg: RevealMessage = match serde_json::from_str(txt) {
                    Ok(m) => m,
                    Err(e) => {
                        eprintln!("Deserialization Error: {}", e);
                        return;
                    }
                };

                game.reveal(msg.row, msg.col, game_lock.clone());
            }
            "continue" => game.force_continue(),
            _ => {}
        };
        game.send_state();
    });

    game_lock.write().await.host_disconnected();
}

enum ConnectError {
    Conflict,
}

impl Game {
    fn host_disconnected(&mut self) {
        self.host.close()
    }

    fn player(&mut self, player: String) {
        self.state.active_player = Some(player);
        self.send_state();
    }
}
