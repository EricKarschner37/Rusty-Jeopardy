use std::{fs::DirEntry, path::Path};
use crate::{Error, GameDefinition, lib::RoundType};

use serde::Serialize;

#[derive(Serialize, Clone, Debug)]
struct RandomResponseClue {
    clue: String,
    response: String,
    category: String,
}

#[derive(Serialize, Debug)]
pub struct RandomResponse {
    easy_clues: [RandomResponseClue; 3],
    medium_clues: [RandomResponseClue; 3],
    hard_clues: [RandomResponseClue; 3],
}

pub async fn random(games_dir: &Path) ->  Result<RandomResponse, Box<dyn Error + Send>> {
    println!("{:?}", games_dir);
    let mut entries: Vec<DirEntry> = match games_dir.read_dir() {
        Ok(dir) => dir.filter_map(|it| it.ok()).collect(),
        Err(e) => return Err(Box::new(e)),
    };

    let mut easy = Vec::<RandomResponseClue>::new();
    let mut med = Vec::<RandomResponseClue>::new();
    let mut hard = Vec::<RandomResponseClue>::new();

    while easy.len() < 3 && entries.len() > 0 {
        let random_index = rand::random_range(0..entries.len());
        let dir = entries.swap_remove(random_index);
        let game = match super::start_game::read_game(&dir.path()) {
            Ok(game) => game,
            Err(_) => continue,
        };

        let e = match get_clue(&game, Difficulty::Easy) {
            Some(c) => c,
            None => continue,
        };

        let m = match get_clue(&game, Difficulty::Medium) {
            Some(c) => c,
            None => continue,
        };

        let h = match get_clue(&game, Difficulty::Hard) {
            Some(c) => c,
            None => continue,
        };

        easy.push(e);
        med.push(m);
        hard.push(h);
    }

    Ok(RandomResponse {
        easy_clues: [easy[0].clone(), easy[1].clone(), easy[2].clone()],
        medium_clues: [med[0].clone(), med[1].clone(), med[2].clone()],
        hard_clues: [hard[0].clone(), hard[1].clone(), hard[2].clone()],
    })
}

enum Difficulty {
    Easy,
    Medium,
    Hard,
}

fn get_clue(game: &GameDefinition, diff: Difficulty) -> Option<RandomResponseClue> {
    let (clue_i_range, round_i_range) = match diff {
        Difficulty::Easy => (0..3, 0..2),
        Difficulty::Medium => (3..5, 0..2),
        Difficulty::Hard => (4..5, 1..3),
    };

    let round_i = rand::random_range(round_i_range);
    let clue_i = rand::random_range(clue_i_range);

    match &game.rounds.get(round_i) {
        Some(RoundType::DefaultRound{categories, ..}) => {
            let i = rand::random_range(0..categories.len());
            let category = &categories[i];
            let clue = &category.clues[clue_i];
            Some(RandomResponseClue {
                clue: clue.clue.clone(),
                response: clue.response.clone(),
                category: category.category.clone(),
            })
        },
        Some(RoundType::FinalRound { clue, response, category, .. }) => {
            Some(RandomResponseClue {
                clue: clue.clone(),
                response: response.clone(),
                category: category.clone(),
            })
        },
        None => return None,
    }
}
