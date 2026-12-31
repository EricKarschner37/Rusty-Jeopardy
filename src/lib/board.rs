use std::{cmp, time::Duration};

use futures_util::{SinkExt, StreamExt, TryFutureExt};
use rand::seq::{IteratorRandom, SliceRandom};
use serde::Deserialize;
use tokio::{sync::{mpsc::{self, UnboundedSender}, watch}, time::timeout};
use warp::ws::{Message, WebSocket};

use crate::lib::{Player, game::{Connection, SingletonConn}};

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
    fn board_disconnected(&mut self) {
        self.board.close()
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

    let res = game_lock.write().await.board.initiate(ws, async |msg: Message| {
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
                        return;
                    }
                };

                game.remove_player(msg.player);
            }
            "set_player_balance" => {
                let msg: PlayerBalanceMessage = match serde_json::from_str(txt) {
                    Ok(m) => m,
                    Err(e) => {
                        eprintln!("Deserialization Error: {}", e);
                        return;
                    }
                };

                game.set_player_balance(msg.player, msg.amount);
            }
            "reveal" => {
                let msg: RevealMessage = match serde_json::from_str(txt) {
                    Ok(m) => m,
                    Err(e) => {
                        eprintln!("Deserialization Error: {}", e);
                        return;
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
    });

    game_lock.write().await.board_disconnected();
}
