use std::{cmp, time::Duration};

use futures_util::{SinkExt, StreamExt, TryFutureExt};
use rand::seq::{IteratorRandom, SliceRandom};
use serde::Deserialize;
use tokio::{sync::{mpsc::{self, UnboundedSender}, watch}, time::timeout};
use warp::ws::{Message, WebSocket};

use crate::lib::{Player, game::SingletonConn};

use super::{
    game::{BaseMessage, PlayerMessage, RevealMessage, RoundType, StateType},
    AsyncGameList, Game,
};
use tokio_stream::wrappers::UnboundedReceiverStream;

#[derive(Deserialize)]
struct PlayerBalanceMessage {
    request: String,
    player: String,
    amount: i32,
}

#[derive(Deserialize)]
struct RandomizeActivePlayerMessage {
    request: String,
}

impl Game {
    async fn board_connected(&mut self, tx: UnboundedSender<Message>, pong_rx: watch::Receiver<Option<Message>>) -> Result<(), ()> {
        if let Some(board) = &self.board {
            println!("attempted to connect board, but there's already ony connected. Pinging existing connection...");
            if board.ws_tx.send(Message::ping(Vec::new())).is_ok() {
                let mut existing_pong_rx = board.pong_rx.clone();

                let handle = tokio::spawn(async move {
                    timeout(Duration::from_secs(3), async move {
                        existing_pong_rx.wait_for(|it| it.is_some());
                    })
                });
                if handle.await.is_ok() {
                    return Err(());
                }
            }
        }

        println!("connecting board");
        self.board = Some(SingletonConn {
            ws_tx: tx,
            pong_rx: pong_rx,
        });
        self.send_state();

        Ok(())
    }
    fn board_disconnected(&mut self) {
        println!("removing board socket");
        if let Some(board) = &self.board {
            board.ws_tx.send(Message::close());
        }
        self.board = None;
        self.send_state();
    }

    fn next_round(&mut self) {
        self.state.round_idx += 1;
        self.state.clues_shown = 0;
        let new_round = &self.rounds[self.state.round_idx];
        self.state.bare_round = new_round.clone().to_bare_round();
        if let RoundType::FinalRound { category, .. } = new_round {
            self.state.category = category.to_string();
            self.state.state_type = StateType::FinalWager;
        } else {
            self.state.state_type = StateType::Board;
        }
        let lowest_balance_player = self.state.players.iter().fold(None, |a, (_, b)| {
            if let Some(a) = a {
                Some(cmp::min_by_key(a, b, |p| p.balance))
            } else {
                Some(b)
            }
        });
 
        self.state.active_player = lowest_balance_player.map(|p| p.name.clone());

        self.send_state();
    }
    fn remove_player(&mut self, player: String) {
        if let Some(Some(tx)) = self.state.players.remove(&player).map(|p| p.tx) {
            tx.send(Message::close());
        }
        self.state.wagers.remove(&player);
        self.state.player_responses.remove(&player);
        self.send_state();
    }

    fn set_player_balance(&mut self, player: String, amount: i32) {
        self.state
            .players
            .entry(player)
            .and_modify(|p| p.balance = amount);
        self.send_state();
    }
}

pub async fn board_connected(games: AsyncGameList, lobby_id: String, ws: WebSocket) {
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

    if game_lock.write().await.board_connected(tx, pong_rx).await.is_err() {
        // There is already a board connected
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

    {
        let game = game_lock.read().await;
        game.send_categories();
        game.send_state();
    }

    while let Some(message) = ws_rx.next().await {
        let msg = match message {
            Ok(s) => s,
            Err(e) => {
                eprintln!("Websocket error: {}", e);
                break;
            }
        };

        if msg.is_pong() {
            pong_tx.send(Some(msg.clone()));
            pong_tx.send(None);
        }

        let txt = match msg.to_str() {
            Ok(s) => s,
            Err(_) => {
                if msg.is_close() {
                    println!("board client disconnected");
                    game_lock.write().await.board_disconnected();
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
            "next_round" => game.next_round(),
            "response" => game.show_response(),
            "board" => {
                game.state.state_type = StateType::Board;
                game.state.responded_players.clear();
                game.send_state();
            }
            "remove" => {
                let msg: PlayerMessage = match serde_json::from_str(txt) {
                    Ok(m) => m,
                    Err(e) => {
                        eprintln!("Deserialization Error: {}", e);
                        continue;
                    }
                };

                game.remove_player(msg.player);
            }
            "set_player_balance" => {
                let msg: PlayerBalanceMessage = match serde_json::from_str(txt) {
                    Ok(m) => m,
                    Err(e) => {
                        eprintln!("Deserialization Error: {}", e);
                        continue;
                    }
                };

                game.set_player_balance(msg.player, msg.amount);
            }
            "reveal" => {
                let msg: RevealMessage = match serde_json::from_str(txt) {
                    Ok(m) => m,
                    Err(e) => {
                        eprintln!("Deserialization Error: {}", e);
                        continue;
                    }
                };

                game.state.state_type = StateType::Clue;
                game.reveal(msg.row, msg.col, game_lock.clone());
            }
            "randomize_active_player" => {
                let active_player = game.state.players.keys().choose(&mut rand::thread_rng());
                game.state.active_player = active_player.cloned();
            }
            _ => {}
        };
        game.send_state();
    }

    game_lock.write().await.board_disconnected();
}
