use std::{cmp, default, sync::Arc, time::Duration};

use futures_util::{SinkExt, StreamExt, TryFutureExt};
use serde::{Deserialize, Serialize};
use tokio::{sync::{RwLock, mpsc, watch}, time::timeout};
use warp::ws::{Message, WebSocket};

use super::{
    game::{BaseMessage, Game, GameMode, RevealMessage, Round, RoundType, StateType},
    host::CorrectMessage,
    AsyncGameList,
};
use tokio_stream::wrappers::UnboundedReceiverStream;

#[derive(Serialize, Debug, Clone)]
pub struct Player {
    pub name: String,
    #[serde(skip_serializing)]
    pub tx: Option<mpsc::UnboundedSender<Message>>,
    #[serde(skip_serializing)]
    pub pong_rx: watch::Receiver<Option<Message>>,
    pub balance: i32,
    #[serde(skip_serializing)]
    pub did_auth: bool,
}

#[derive(Deserialize)]
struct ConnectMessage {
    request: String,
    name: String,
    password: Option<String>,
}

#[derive(Deserialize)]
struct WagerMessage {
    request: String,
    amount: i32,
}

#[derive(Deserialize)]
struct ResponseMessage {
    request: String,
    response: String,
}

#[derive(Serialize)]
struct PlayerInputResponseMessage {
    message: String,
    valid: bool,
    reason: String,
}

#[derive(Serialize)]
struct PlayerConflictMessage {
    message: String,
}

impl Game {
    async fn register_player(
        &mut self,
        name: &str,
        tx: mpsc::UnboundedSender<Message>,
        pong_rx: watch::Receiver<Option<Message>>
    ) -> Result<(), ()> {
        let name = name.to_owned();
        if let Some(player) = self.state.players.get(&name) {
            if let Some(existing_tx) = &player.tx {
                let conflict_message = PlayerConflictMessage {
                    message: "conflict".to_string(),
                };
                tx.send(Message::text(serde_json::to_string(&conflict_message).unwrap()));
                existing_tx.send(Message::ping(Vec::new())).unwrap();

                let mut existing_pong_rx = player.pong_rx.clone();

                let handle = tokio::spawn(async move {
                    timeout(Duration::from_secs(3), async move {
                    
                        existing_pong_rx.wait_for(|it| it.is_some());
                    })
                });

                if handle.await.is_ok() {
                    return Err(());
                }
            }

            self.state
                .players
                .entry(name)
                .and_modify(move |p| p.tx = Some(tx));
        } else {
            self.state.player_responses.insert(name.clone(), None);
            self.state.wagers.insert(name.clone(), None);
            self.state.players.insert(
                name.clone(),
                Player {
                    name,
                    tx: Some(tx),
                    pong_rx,
                    balance: 0,
                    did_auth: false,
                },
            );
        }

        Ok(())
    }

    fn player_disconnected(&mut self, name: String) {
        self.state.players.entry(name).and_modify(move |p| {
            if let Some(tx) = &p.tx {
                tx.send(Message::close());
            }
            p.tx = None;
        });
    }

    pub fn buzz(&mut self, name: &str) {
        if !self.state.buzzers_open || self.state.responded_players.contains(name) {
            return;
        }

        self.cancel_timeout();
        self.state.buzzers_open = false;
        self.state.buzzed_player = Some(name.to_string());
        self.send_state();
    }

    fn response(&mut self, name: String, response: String) {
        let msg = if response.is_empty() {
            PlayerInputResponseMessage {
                message: "input-response".to_string(),
                valid: false,
                reason: "Input cannot be empty".to_string(),
            }
        } else {
            PlayerInputResponseMessage {
                message: "input-response".to_string(),
                valid: true,
                reason: "Input received".to_string(),
            }
        };

        if let Some(Some(tx)) = self.state.players.get(&name).map(|p| &p.tx) {
            if let Ok(txt) = serde_json::to_string(&msg) {
                tx.send(Message::text(txt));
            }
        }

        if !msg.valid {
            return;
        }

        self.state.player_responses.insert(name, Some(response));

        if self.state.player_responses.values().all(Option::is_some) {
            self.evaluate_final_responses();
        }
    }

    fn wager(&mut self, player: String, wager: i32) {
        let max = self.get_max_wager(&player);
        let msg: PlayerInputResponseMessage = if wager > max {
            PlayerInputResponseMessage {
                message: "input-response".to_string(),
                valid: false,
                reason: format!("Wager too high (max wager: {})", max),
            }
        } else if wager < 5 {
            PlayerInputResponseMessage {
                message: "input-response".to_string(),
                valid: false,
                reason: "Wager too low (min wager: 5)".to_string(),
            }
        } else {
            PlayerInputResponseMessage {
                message: "input-response".to_string(),
                valid: true,
                reason: "Wager accepted".to_string(),
            }
        };

        if let Some(Some(tx)) = self.state.players.get(&player).map(|p| &p.tx) {
            if let Ok(txt) = serde_json::to_string(&msg) {
                tx.send(Message::text(txt));
            }
        }

        if !msg.valid {
            return;
        }

        if self.state.state_type == StateType::DailyDouble {
            self.state.cost = wager;
            self.state.state_type = StateType::Clue;
            self.state.buzzers_open = true;
            self.buzz(&player);

            for p in self.state.players.keys() {
                if Some(p) != self.state.active_player.as_ref() {
                    self.state.responded_players.insert(p.to_string());
                }
            }

            self.send_state();
            return;
        }
        self.state.wagers.insert(player, Some(wager));
        if self.state.state_type == StateType::FinalWager && self.state.wagers.values().all(|w| w.is_some()) {
            self.show_final_clue();
        }
    }

    fn declare_has_responded(&mut self, player: &str) {
        println!("player responded, so...");
        self.cancel_timeout();
        if self.mode != GameMode::Hostless {
            return;
        }
        self.state.responded_players.insert(player.to_string());
    }

    fn player_report_correct(&mut self, player: &str, correct: bool, game_lock: Arc<RwLock<Game>>) {
        println!(
            "{}, {}\n",
            !self.state.responded_players.contains(player),
            !self
                .state
                .buzzed_player
                .as_ref()
                .is_some_and(|p| p == player),
        );
        if self.mode != GameMode::Hostless
            || !self.state.responded_players.contains(player)
            || !self
                .state
                .buzzed_player
                .as_ref()
                .is_some_and(|p| p == player)
        {
            return;
        }

        self.correct(correct, game_lock)
    }
}

pub async fn player_connected(games: AsyncGameList, lobby_id: String, ws: WebSocket) {
    let game_lock = match games.read().await.get(&lobby_id) {
        Some(Some(game)) => game.clone(),
        _ => {
            ws.close().await;
            return;
        }
    };
    let (mut ws_tx, mut ws_rx) = ws.split();
    // the Game _sends_ messages over tx that this loop _receives_ over tx
    // and then sends over the websocket (ws_tx)
    let (tx, rx) = mpsc::unbounded_channel();
    let mut rx = UnboundedReceiverStream::new(rx);
    // this loop _receives_ pongs from the websocket (ws_rx), then _sends_
    // them over pong_tx, and the Game _receives_ them over pong_rx
    // (used for aliveness checks)
    let (pong_tx, pong_rx) = watch::channel(None);

    if let Some(result) = ws_rx.next().await {
        let msg = match result {
            Ok(msg) => msg,
            Err(e) => {
                eprintln!("websocket error: {}", e);
                return;
            }
        };

        let msg = match msg.to_str() {
            Ok(s) => s,
            Err(_) => {
                eprintln!("websocket error: non-string message received");
                return;
            }
        };

        let m: ConnectMessage = match serde_json::from_str(msg) {
            Ok(m) => m,
            Err(e) => {
                eprintln!("serde error: {}", e);
                return;
            }
        };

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

        let player_name = m.name;
        {
            let mut game = game_lock.write().await;
            if let Err(_) = game.register_player(&player_name, tx, pong_rx).await {
                return;
            }
            game.send_state();
        }

        while let Some(result) = ws_rx.next().await {
            let msg = match result {
                Ok(msg) => msg,
                Err(e) => {
                    eprintln!("websocket error: {}", e);
                    break;
                }
            };

            if msg.is_close() {
                game_lock
                    .write()
                    .await
                    .player_disconnected(player_name.clone());
                break;
            }

            if msg.is_pong() {
                pong_tx.send(Some(msg));
                pong_tx.send(None);
                continue;
            }

            let txt = match msg.to_str() {
                Ok(s) => s,
                Err(_) => {
                    if msg.is_close() {
                        game_lock
                            .write()
                            .await
                            .player_disconnected(player_name.clone());
                    }
                    eprintln!("websocket error: non-string message received");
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
                "buzz" => game.buzz(&player_name),
                "response" => {
                    let msg: ResponseMessage = match serde_json::from_str(txt) {
                        Ok(m) => m,
                        Err(e) => {
                            eprintln!("Deserialization Error: {}", e);
                            break;
                        }
                    };
                    game.response(player_name.clone(), msg.response);
                }
                "wager" => {
                    let msg: WagerMessage = match serde_json::from_str(txt) {
                        Ok(m) => m,
                        Err(e) => {
                            eprintln!("Deserialization Error: {}", e);
                            break;
                        }
                    };
                    game.wager(player_name.clone(), msg.amount);
                }
                "reveal" => {
                    let msg: RevealMessage = match serde_json::from_str(txt) {
                        Ok(m) => m,
                        Err(e) => {
                            eprintln!("Deserialization Error: {}", e);
                            continue;
                        }
                    };
                    if game.state.active_player.as_deref() != Some(&player_name) {
                        continue;
                    };

                    game.reveal(msg.row, msg.col, game_lock.clone());
                }
                "correct" => {
                    let msg: CorrectMessage = match serde_json::from_str(txt) {
                        Ok(m) => m,
                        Err(e) => {
                            eprintln!("Deserialization Error: {}", e);
                            break;
                        }
                    };

                    game.player_report_correct(&player_name, msg.correct, game_lock.clone());
                }
                "responded" => {
                    if game.mode != GameMode::Hostless {
                        continue;
                    }
                    game.declare_has_responded(&player_name);
                }
                _ => {}
            }
            game.send_state();
        }

        game_lock.write().await.player_disconnected(player_name);
    }
}
