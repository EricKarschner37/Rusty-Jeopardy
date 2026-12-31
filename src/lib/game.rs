use std::{
    cmp, collections::{HashMap, HashSet}, sync::Arc, thread::{self}, time::{Duration, SystemTime}
};


use futures::{StreamExt, TryFutureExt, executor::block_on};
use futures_util::{future::BoxFuture, FutureExt, SinkExt};
use rand::Rng;
use serde::{Deserialize, Serialize, ser::SerializeStruct};
use tokio::{sync::{RwLock, mpsc, watch}, task::JoinHandle, time::timeout};
use tokio_stream::wrappers::UnboundedReceiverStream;
use warp::{filters::ws::WebSocket, ws::Message};

use super::player::Player;


pub trait Round {
    fn get_categories(&self) -> Vec<String>;
    fn get_name(&self) -> String;
}

#[derive(Deserialize, Clone, Debug)]
pub struct Clue {
    pub cost: i32,
    pub clue: String,
    pub response: String,
    pub is_daily_double: bool,
    pub media_url: Option<String>,
}

#[derive(Deserialize, Clone, Debug)]
pub struct Category {
    pub category: String,
    pub clues: Vec<Clue>,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(tag = "round_type")]
pub enum RoundType {
    DefaultRound {
        categories: Vec<Category>,
        name: String,
        default_max_wager: i32,
    },
    FinalRound {
        category: String,
        name: String,
        clue: String,
        response: String,
        default_max_wager: i32,
    },
}

#[derive(Serialize, Debug, Clone)]
pub struct BareCategory {
    pub category: String,
    pub clue_costs: Vec<i32>,
}

#[derive(Serialize, Debug, Clone)]
#[serde(tag = "round_type")]
pub enum BareRoundType {
    DefaultRound {
        categories: Vec<BareCategory>,
        name: String,
        default_max_wager: i32,
    },
    FinalRound {
        category: String,
        name: String,
        default_max_wager: i32,
    },
}

impl RoundType {
    pub fn to_bare_round(self) -> BareRoundType {
        match self {
            RoundType::DefaultRound {
                categories,
                name,
                default_max_wager,
            } => {
                let categories = categories
                    .into_iter()
                    .map(|category| {
                        let clue_costs = category.clues.into_iter().map(|clue| clue.cost).collect();
                        BareCategory {
                            clue_costs,
                            category: category.category,
                        }
                    })
                    .collect();
                BareRoundType::DefaultRound {
                    name,
                    categories,
                    default_max_wager,
                }
            }
            RoundType::FinalRound {
                category,
                name,
                default_max_wager,
                ..
            } => BareRoundType::FinalRound {
                category,
                name,
                default_max_wager,
            },
        }
    }
}

impl Round for RoundType {
    fn get_categories(&self) -> Vec<String> {
        match self {
            RoundType::DefaultRound { categories, .. } => {
                categories.iter().map(|c| c.category.clone()).collect()
            }
            RoundType::FinalRound { category, .. } => vec![category.clone()],
        }
    }

    fn get_name(&self) -> String {
        match self {
            RoundType::DefaultRound { name, .. } => name.clone(),
            RoundType::FinalRound { name, .. } => name.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SingletonConn {
    pub ws_tx: mpsc::UnboundedSender<Message>,
    pub pong_tx: watch::Sender<Option<Message>>,
    pub pong_rx: watch::Receiver<Option<Message>>,
    pub into_ws_thread_handle: JoinHandle<()>,
    pub from_ws_thread_handle: JoinHandle<()>,
}

#[derive(Debug, Clone)]
pub struct Connection {
    conn: Option<SingletonConn>,
}

impl Connection {
    pub fn new() -> Self {
        Self {
            conn: None,
        }
    }

    pub async fn is_active(&self) -> bool {
        if let Some(mut conn) = &mut self.conn {
            conn.ws_tx.send(Message::ping(Vec::new()));
            let handle = tokio::spawn(async move {
                timeout(Duration::from_secs(2), async move {
                    conn.pong_rx.wait_for(|it| it.is_some());
                })
            });
            if handle.await.is_ok() {
                // timeout returns an Ok if the callback halts before the time elapses,
                // and Err otherwise. So if the result is Ok, then the client returned a
                // pong to our message and is still active.
                return true;
            }
        }

        // Either conn is None (we _know_ there's no connection), or we didn't get a Pong
        // back. Either way, we'll consider the connection inactive
        return false;
    }


    pub async fn initiate<F: AsyncFn(Message)>(&mut self, ws: WebSocket, handle_message: F) -> Result<(), ()> {
        if self.is_active().await {
            return Err(());
        }
        
        let (pong_tx, pong_rx) = watch::channel(None);
        let (mut ws_tx, mut ws_rx) = ws.split();

        let (tx, rx) = mpsc::unbounded_channel();
        let mut rx = UnboundedReceiverStream::new(rx);

        let into_ws_thread_handle = tokio::spawn(async move {
            while let Some(message) = rx.next().await { 
                ws_tx
                    .send(message)
                    .unwrap_or_else(|e| {
                        eprintln!("websocket send error: {}", e);
                    })
                    .await;
                }
        });

        let from_ws_thread_handle = tokio::spawn(async move {
            while let Some(msg) = ws_rx.next().await {
                let msg = match msg {
                    Ok(m) => m,
                    Err(_) => continue,
                };

                if msg.is_close() {
                    break;
                }

                if msg.is_pong() {
                    pong_tx.send(Some(msg));
                    pong_tx.send(None);
                }

                handle_message(msg);
            }
        });

        self.conn = Some(SingletonConn {
            ws_tx: tx,
            pong_tx,
            pong_rx,
            into_ws_thread_handle,
            from_ws_thread_handle,
        });
        Ok(())
    }

    pub fn close(&mut self) {
        if let Some(conn) = &self.conn {
            conn.ws_tx.send(Message::close());
        }
        self.conn = None;
    }
}

#[derive(Debug)]
pub struct Game {
    pub rounds: Vec<RoundType>,
    pub state: State,
    pub host: Connection,
    pub board: Connection,
    pub created: u128,
    pub mode: GameMode,
    pub j_archive_id: usize,
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum GameMode {
    Host,
    Hostless,
}

#[derive(Deserialize)]
pub struct BaseMessage {
    pub request: String,
}

#[derive(Deserialize)]
pub struct PlayerMessage {
    pub request: String,
    pub player: String,
}

#[derive(Serialize)]
struct StateMessage<'a> {
    message: &'a str,
    #[serde(flatten)]
    state: &'a State,
}

#[derive(Serialize)]
struct CategoriesMessage<'a> {
    message: &'a str,
    categories: &'a Vec<String>,
}

#[derive(Deserialize)]
pub struct RevealMessage {
    pub request: String,
    pub row: usize,
    pub col: usize,
}

fn to_state_message(state: &State) -> Result<Message, serde_json::Error> {
    let state = StateMessage {
        message: "state",
        state,
    };

    let state_str = serde_json::to_string(&state)?;

    return Result::Ok(Message::text(state_str));
}

impl Game {
    pub fn send_categories(&self) {
        let categories = self.rounds[self.state.round_idx].get_categories();

        let msg = CategoriesMessage {
            message: "categories",
            categories: &categories,
        };

        let cat_str = match serde_json::to_string(&msg) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("Error serializing categories: {}", e);
                return;
            }
        };

        let msg = Message::text(cat_str);
        self.send_to_all(msg);
    }

    fn get_filtered_state_for_player(&self, player_name: &str) -> State {
        let mut state_cpy = self.state.clone();
        if self.state.state_type != StateType::Response && self.state.state_type != StateType::Board && !(self.state.buzzed_player == Some(player_name.to_string()) && self.state.responded_players.contains(player_name) && self.mode == GameMode::Hostless) {
            state_cpy.response = "".to_string();
        }

        return state_cpy;
    }

    fn send_to_all(&self, msg: Message) {
        self.send_to_host(msg.clone());
        self.send_to_board(msg.clone());
        for player in self.state.players.values() {
            if let Some(tx) = player.tx.as_ref() {
                let _ = tx.send(msg.clone());
            }
        }
    }

    fn send_to_host(&self, msg: Message) {
        if let Some(conn) = &self.host.conn {
            let _ = conn.ws_tx.send(msg);
        }
    }

    fn send_to_board(&self, msg: Message) {
        if let Some(conn) = &self.board.conn {
            let _ = conn.ws_tx.send(msg.clone());
        }
    }

    pub fn send_state(&self) -> Result<(), serde_json::Error> {
        let state_msg = to_state_message(&self.state)?;
        self.send_to_host(state_msg.clone());
        self.send_to_board(state_msg.clone());
        for player in self.state.players.values() {
            if let Some(tx) = player.tx.as_ref() {
                let state_msg = to_state_message(&self.get_filtered_state_for_player(&player.name));
                if let Ok(state_msg) = state_msg {
                    let _ = tx.send(state_msg.clone());
                }
            }
        }

        Ok(())
    }

    pub fn evaluate_final_responses(&mut self) {
        let mut player = None;
        let mut response = "";

        let correct_response = match &self.rounds[self.state.round_idx] {
            RoundType::FinalRound { response, .. } => response,
            _ => return,
        };

        for p in self.state.players.keys() {
            if let Some(Some(r)) = self.state.player_responses.get(p) {
                player = Some(p.clone());
                response = r;
                break;
            }
        }
        let player = match player {
            Some(p) => p,
            None => {
                self.state.state_type = StateType::Complete;
                self.state.buzzed_player = None;
                self.send_state();
                return;
            }
        };

        self.state.state_type = StateType::Clue;
        self.state.response = format!(
            "{}'s response: {}\nCorrect response: {}",
            player, response, correct_response
        );

        self.state.cost = match self.state.wagers.get(&player) {
            Some(Some(a)) => *a,
            _ => 3000,
        };
        self.state.buzzers_open = true;
        self.buzz(&player);

        self.state.player_responses.remove(&player);
        self.state.wagers.remove(&player);

        self.send_state();
    }

    pub fn show_response(&mut self) {
        if self.state.buzzers_open || self.state.buzzed_player.is_some() {
            return;
        }
        self.state.state_type = StateType::Response;
        self.state.responded_players.clear();
        self.send_state();
    }

    pub fn end(&mut self) {
        self.send_to_all(Message::close());
    }

    pub fn cancel_timeout(&mut self) {
        if let Some(result) = self.state.timeout_result.take() {
            println!("cancelling timeout for id {}", result.id);
        }
        self.state.timeout_result = None;
    }

    pub fn set_buzzers_open(&mut self, open: bool, game_lock: Arc<RwLock<Game>>) {
        self.state.buzzers_open = open;
        if self.mode == GameMode::Hostless && open {
            let timer = Duration::from_secs(10);
            let timer_end_seconds = get_utc_now(Some(timer));
            let id = set_timeout(timer, move |id| {
                {
                    println!("closing buzzers for id {}...", id);
                    let game_lock = game_lock.clone();
                    async move {
                        let mut game = game_lock.write().await;
                        if let Some(result) = &game.state.timeout_result {
                            if result.id == id {
                                game.set_buzzers_open(false, game_lock.clone());
                                game.cancel_timeout();
                                println!("and it was successful");
                            } else {
                                println!("but the active timeout has id {}", result.id);
                            }
                        } else {
                            println!("but no timeouts are active!");
                        }
                    }
                }
                .boxed()
            });
            self.state.timeout_result = Some(TimeoutResult {
                timer_end_seconds,
                id,
            });
            println!("set timeout with id {}", id);
        }
        self.send_state();
    }

    pub fn force_continue(&mut self) {
        if self.state.state_type == StateType::FinalWager {
            let default_max_wager = match self.rounds[self.state.round_idx] {
                RoundType::DefaultRound {
                    default_max_wager, ..
                } => default_max_wager,
                RoundType::FinalRound {
                    default_max_wager, ..
                } => default_max_wager,
            };
            for (_, wager) in self.state.wagers.iter_mut() {
                if *wager == None {
                    *wager = Some(default_max_wager);
                }
            }
            self.show_final_clue()
        } else if self.state.state_type == StateType::FinalClue {
            for (_, wager) in self.state.player_responses.iter_mut() {
                if *wager == None {
                    *wager = Some("didn't respond :(".to_string());
                }
            }
            self.evaluate_final_responses();
        }
    }

    pub fn reveal(&mut self, row: usize, col: usize, game_lock: Arc<RwLock<Game>>) {
        if row > 5 || col > 6 {
            return;
        }

        let board = &self.rounds[self.state.round_idx];
        let categories = match board {
            RoundType::FinalRound { .. } => return,
            RoundType::DefaultRound { categories, .. } => categories,
        };

        let bitset_key = 1 << (row * 6 + col);

        let clue_obj = &categories[col].clues[row];
        self.state.clue = clue_obj.clue.clone();
        self.state.response = clue_obj.response.clone();
        self.state.category = categories[col].category.clone();
        self.state.cost = clue_obj.cost;
        self.state.state_type = if clue_obj.is_daily_double {
            StateType::DailyDouble
        } else {
            StateType::Clue
        };
        self.state.media_url = clue_obj.media_url.clone();

        self.state.clues_shown |= bitset_key;

        if self.mode == GameMode::Hostless {
            let timer = Duration::from_secs(10);
            let cb = move |id: usize| {
                let game_lock = game_lock.clone();
                async move {
                    let mut game = game_lock.write().await;
                    if let Some(result) = &game.state.timeout_result {
                        if result.id == id {
                            game.set_buzzers_open(true, game_lock.clone());
                            game.cancel_timeout();
                            game.send_state();
                        }
                    }
                }
                .boxed()
            };
            let timer_end_seconds = get_utc_now(Some(timer));
            let id = set_timeout(timer, cb);
            self.state.timeout_result = Some(TimeoutResult {
                timer_end_seconds,
                id,
            })
        }
    }

    pub fn correct(&mut self, correct: bool, game_lock: Arc<RwLock<Game>>) {
        if let Some(player) = &self.state.buzzed_player {
            self.state.responded_players.insert(player.clone());
            self.state.players.entry(player.clone()).and_modify(|p| {
                p.balance += if correct {
                    self.state.cost
                } else {
                    -self.state.cost
                };
            });

            if let RoundType::FinalRound { .. } = self.rounds[self.state.round_idx] {
                self.evaluate_final_responses();
                self.send_state();
                return;
            }

            if correct {
                self.state.active_player = Some(player.clone());
            }

            if correct || self.state.responded_players.len() == self.state.players.keys().len() {
                self.state.buzzed_player = None;
                self.state.buzzers_open = false;
                self.show_response();
            } else {
                self.state.buzzed_player = None;
                self.set_buzzers_open(true, game_lock.clone());
            }
        } else {
            self.set_buzzers_open(true, game_lock.clone());
        }
        self.send_state();
    }

    pub fn get_max_wager(&self, player: &str) -> i32 {
        let buzzed_player_balance = self.state.players[player].balance;
        let default_max_wager = match self.rounds[self.state.round_idx] {
            RoundType::DefaultRound {
                default_max_wager, ..
            } => default_max_wager,
            RoundType::FinalRound {
                default_max_wager, ..
            } => default_max_wager,
        };
        cmp::max(buzzed_player_balance, default_max_wager)
    }

    pub fn show_final_clue(&mut self) {
        let (clue, response) = match &self.rounds[self.state.round_idx] {
            RoundType::DefaultRound { .. } => return,
            RoundType::FinalRound { clue, response, .. } => (clue, response),
        };
        self.state.state_type = StateType::FinalClue;
        self.state.clue = clue.clone();
        self.state.response = response.clone();
        self.send_state();
    }
}

fn get_utc_now(offset: Option<Duration>) -> u64 {
    let offset = match offset {
        Some(offset) => offset,
        None => Duration::new(0, 0),
    };
    (SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        + offset)
        .as_secs()
}

fn set_timeout<F>(timeout: Duration, mut callback: F) -> usize
where
    F: (FnMut(usize) -> BoxFuture<'static, ()>) + std::marker::Send + 'static,
{
    let mut rng = rand::rng();
    let id: usize = rng.random::<u64>() as usize;
    thread::spawn({
        move || {
            thread::sleep(timeout);
            println!("timeout up for id {}", id);
            block_on(callback(id))
        }
    });

    return id;
}

#[derive(Serialize, Debug, Clone)]
pub struct State {
    pub state_type: StateType,
    pub buzzers_open: bool,
    pub buzzed_player: Option<String>,
    pub active_player: Option<String>,
    pub responded_players: HashSet<String>,
    pub cost: i32,
    pub category: String,
    pub clue: String,
    pub media_url: Option<String>,
    pub response: String,
    pub players: HashMap<String, Player>,
    pub clues_shown: u32,
    pub wagers: HashMap<String, Option<i32>>,
    pub player_responses: HashMap<String, Option<String>>,
    pub bare_round: BareRoundType,
    pub round_idx: usize,
    pub timeout_result: Option<TimeoutResult>,
}

#[derive(Debug, Clone)]
pub struct TimeoutResult {
    pub timer_end_seconds: u64,
    pub id: usize,
}

impl Serialize for TimeoutResult {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer {
            let mut state = serializer.serialize_struct("TimeoutResult", 1)?;
            state.serialize_field("timer_end_seconds", &self.timer_end_seconds)?;
            state.end()
    }
}

#[derive(Serialize, PartialEq, Debug, Clone)]
pub enum StateType {
    Response,
    Clue,
    Board,
    DailyDouble,
    FinalWager,
    FinalClue,
    Complete,
}

impl State {
    pub fn new(first_round: &RoundType) -> Self {
        Self {
            state_type: StateType::Board,
            buzzers_open: false,
            buzzed_player: None,
            active_player: None,
            cost: 0,
            category: "Welcome to Jeopardy!".to_string(),
            clue: "Please wait for the game to start.".to_string(),
            media_url: None,
            response: "I'm sure that'll be soon".to_string(),
            players: HashMap::new(),
            responded_players: HashSet::new(),
            clues_shown: 0,
            wagers: HashMap::new(),
            player_responses: HashMap::new(),
            bare_round: first_round.clone().to_bare_round(),
            round_idx: 0,
            timeout_result: None,
        }
    }
}
