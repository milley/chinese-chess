//! Server-side AI opponent orchestration.
//!
//! For games with `game_mode = 'ai'`, the bot account occupies one player slot.
//! Whenever it becomes the bot's turn, `schedule_bot_move_if_needed` spawns a
//! task that asks the engine (Pikafish if configured, built-in Rust engine as a
//! fallback) for a move and commits it through the same `GameRoom::make_move`
//! path used by human moves.

use std::sync::Arc;

use dashmap::DashMap;
use uuid::Uuid;

use crate::services::game_service::DEFAULT_AI_LEVEL;
use crate::services::pikafish::{build_position_command, engine_move_to_project, EnginePool, GoLimit};
use crate::AppState;

/// Map an AI difficulty to a Pikafish search limit.
pub fn level_go_limit(level: &str) -> GoLimit {
    match level {
        "easy" => GoLimit::Depth(2),
        "hard" => GoLimit::MoveTimeMs(500),
        _ => GoLimit::Nodes(20_000),
    }
}

/// Map an AI difficulty to a search depth for the built-in Rust engine fallback.
pub fn level_fallback_depth(level: &str) -> u8 {
    match level {
        "easy" => 2,
        "hard" => 6,
        _ => 4,
    }
}

/// Validate a 4-character ICCS move (e.g. "h2e2") and split it into (from, to).
/// Returns None if the string is malformed or the move is not legal in `fen`.
pub fn legal_move_from_uci(fen: &str, mv: &str) -> Option<(String, String)> {
    if mv.len() != 4 || !mv.is_ascii() {
        return None;
    }
    let from = chess_engine::Position::from_uci(&mv[0..2])?;
    let to = chess_engine::Position::from_uci(&mv[2..4])?;
    let candidate = chess_engine::Move::new(from, to);
    let state = chess_engine::GameState::from_fen(fen).ok()?;
    let side = state.side_to_move();
    let legal = state.board().generate_legal_moves(side).contains(&candidate);
    if legal {
        Some((mv[0..2].to_string(), mv[2..4].to_string()))
    } else {
        None
    }
}

/// AI opponent service: external engine pool + fallback + re-entrancy guard.
pub struct BotService {
    bot_user_id: Option<Uuid>,
    pool: Option<Arc<EnginePool>>,
    /// Games that currently have a bot move in progress (re-entrancy guard).
    in_flight: DashMap<Uuid, ()>,
}

impl BotService {
    pub fn new(bot_user_id: Option<Uuid>, pool: Option<Arc<EnginePool>>) -> Self {
        Self {
            bot_user_id,
            pool,
            in_flight: DashMap::new(),
        }
    }

    /// The user ID of the built-in bot account (None when the bot user is missing).
    pub fn bot_user_id(&self) -> Option<Uuid> {
        self.bot_user_id
    }

    /// Whether an external Pikafish engine pool is configured.
    pub fn has_engine(&self) -> bool {
        self.pool.is_some()
    }

    /// Pick a move for the bot. Tries the external Pikafish engine first and
    /// falls back to the built-in Rust engine on any failure.
    ///
    /// Returns `(from, to)` as 2-character UCI positions (e.g. `("h2", "e2")`).
    pub async fn pick_move(
        &self,
        fen: &str,
        initial_fen: Option<&str>,
        history: &[String],
        level: &str,
    ) -> Result<(String, String), String> {
        if let Some(pool) = &self.pool {
            let position = build_position_command(initial_fen, fen, history);
            match pool.best_move(&position, level_go_limit(level)).await {
                Ok(engine_mv) => {
                    // Engine moves are UCCI coordinates (rank 0 = red back rank);
                    // convert to project coordinates before validating/playing.
                    let project_mv = engine_move_to_project(&engine_mv);
                    match project_mv.as_deref().and_then(|mv| legal_move_from_uci(fen, mv)) {
                        Some(pair) => return Ok(pair),
                        None => tracing::warn!(
                            "Pikafish returned illegal move '{}' for fen {}, using built-in engine",
                            engine_mv,
                            fen
                        ),
                    }
                }
                Err(e) => tracing::warn!(
                    "Pikafish failed ({}), using built-in engine",
                    e
                ),
            }
        }

        let depth = level_fallback_depth(level);
        let fen_owned = fen.to_string();
        let builtin = tokio::task::spawn_blocking(move || {
            let state = chess_engine::GameState::from_fen(&fen_owned).ok()?;
            chess_engine::find_best_move(&state, depth)
                .map(|(m, _)| (m.from.to_uci(), m.to.to_uci()))
        })
        .await
        .map_err(|e| format!("built-in AI task failed: {}", e))?;

        builtin.ok_or_else(|| "No legal move available".to_string())
    }
}

/// If `game_id` is an AI game and it is the bot's turn, spawn a task to make
/// the bot's move. Safe to call repeatedly: concurrent triggers for the same
/// game are coalesced via the in-flight guard.
pub async fn schedule_bot_move_if_needed(state: AppState, game_id: Uuid) {
    let Some(bot_id) = state.bot.bot_user_id() else {
        return;
    };

    // Coalesce concurrent triggers for the same game (atomic insert).
    if state.bot.in_flight.insert(game_id, ()).is_some() {
        return;
    }

    let pending = match state.game_repo.find_by_id(game_id).await {
        Ok(Some(game)) if game.game_mode == "ai" && game.status == "playing" => {
            let is_bot_player =
                game.red_player_id == Some(bot_id) || game.black_player_id == Some(bot_id);
            if is_bot_player {
                let level = game
                    .ai_level
                    .clone()
                    .unwrap_or_else(|| DEFAULT_AI_LEVEL.to_string());
                Some((game.initial_fen, level))
            } else {
                None
            }
        }
        _ => None,
    };

    let Some((initial_fen, level)) = pending else {
        state.bot.in_flight.remove(&game_id);
        return;
    };

    tokio::spawn(async move {
        if let Err(e) =
            run_bot_turn(&state, game_id, bot_id, initial_fen.as_deref(), &level).await
        {
            tracing::warn!("Bot move failed for game {}: {}", game_id, e);
        }
        state.bot.in_flight.remove(&game_id);
    });
}

async fn run_bot_turn(
    state: &AppState,
    game_id: Uuid,
    bot_id: Uuid,
    initial_fen: Option<&str>,
    level: &str,
) -> Result<(), String> {
    let room = state.room_manager.get_or_create_room(game_id).await?;
    if room.is_game_over().await {
        return Ok(());
    }

    let bot_color = room.player_color_from_db(bot_id).await?;
    if room.current_side().await != bot_color {
        return Ok(()); // Not the bot's turn — nothing to do.
    }

    let fen = room.fen().await;
    let mut history = room.move_history_uci().await;
    if history.is_empty() {
        // Room may have been recreated after a restart — rebuild history from
        // persisted events so the engine can detect repetitions.
        if let Ok(events) = state.game_repo.get_move_history_from_events(game_id).await {
            history = events.iter().map(|m| m.mv.replace('-', "")).collect();
        }
    }

    let (from, to) = state.bot.pick_move(&fen, initial_fen, &history, level).await?;

    // Same path as human moves: validates turn/legality and broadcasts MoveMade.
    let move_result = room.make_move(bot_id, bot_color, &from, &to).await?;

    if move_result.is_game_over {
        let result_str = move_result.result.as_deref().unwrap_or("draw");
        let reason_str = move_result.end_reason.as_deref().unwrap_or("unknown");
        state
            .persist_game_end(game_id, result_str, reason_str, &move_result.fen)
            .await;
    } else if let Err(e) = state.game_repo.update_fen(game_id, &move_result.fen).await {
        tracing::warn!("Failed to update FEN for game {}: {}", game_id, e);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::pikafish::{GoLimit, DEFAULT_INITIAL_FEN};

    fn builtin_only_bot() -> BotService {
        BotService::new(None, None)
    }

    #[test]
    fn test_level_go_limit_mapping() {
        assert_eq!(level_go_limit("easy"), GoLimit::Depth(2));
        assert_eq!(level_go_limit("medium"), GoLimit::Nodes(20_000));
        assert_eq!(level_go_limit("hard"), GoLimit::MoveTimeMs(500));
        // Unknown levels fall back to medium
        assert_eq!(level_go_limit("unknown"), GoLimit::Nodes(20_000));
    }

    #[test]
    fn test_level_fallback_depth_mapping() {
        assert_eq!(level_fallback_depth("easy"), 2);
        assert_eq!(level_fallback_depth("medium"), 4);
        assert_eq!(level_fallback_depth("hard"), 6);
        assert_eq!(level_fallback_depth("unknown"), 4);
    }

    #[test]
    fn test_legal_move_from_uci_accepts_initial_position_move() {
        // Red cannon b7 -> e7 is legal in the initial position (project coords)
        let result = legal_move_from_uci(DEFAULT_INITIAL_FEN, "b7e7");
        assert_eq!(result, Some(("b7".to_string(), "e7".to_string())));
    }

    #[test]
    fn test_legal_move_from_uci_rejects_illegal_move() {
        // Moving a red advisor out of the palace is illegal
        assert_eq!(legal_move_from_uci(DEFAULT_INITIAL_FEN, "d0e0"), None);
    }

    #[test]
    fn test_legal_move_from_uci_rejects_malformed() {
        assert_eq!(legal_move_from_uci(DEFAULT_INITIAL_FEN, "b7"), None);
        assert_eq!(legal_move_from_uci(DEFAULT_INITIAL_FEN, "zzzz"), None);
        assert_eq!(legal_move_from_uci("not a fen", "b7e7"), None);
        // Engine-style coordinates ("b2e2") point at empty squares in this project
        assert_eq!(legal_move_from_uci(DEFAULT_INITIAL_FEN, "b2e2"), None);
    }

    /// Integration test against a real Pikafish binary. Skipped unless
    /// PIKAFISH_PATH points to an executable engine.
    #[tokio::test]
    async fn test_pick_move_with_real_engine_returns_legal_move() {
        let Ok(path) = std::env::var("PIKAFISH_PATH") else {
            return;
        };
        let config = crate::services::pikafish::EngineConfig {
            path,
            eval_file: std::env::var("PIKAFISH_EVALFILE").ok(),
            threads: 1,
            hash_mb: 16,
        };
        let pool = Arc::new(EnginePool::new(config, 1));
        let bot = BotService::new(None, Some(pool));
        let (from, to) = bot
            .pick_move(DEFAULT_INITIAL_FEN, Some(DEFAULT_INITIAL_FEN), &[], "easy")
            .await
            .expect("Pikafish should return a move");
        let mv = format!("{}{}", from, to);
        assert!(
            legal_move_from_uci(DEFAULT_INITIAL_FEN, &mv).is_some(),
            "Pikafish move {} (project coords) should be legal",
            mv
        );
    }

    #[tokio::test]
    async fn test_pick_move_builtin_fallback_returns_legal_move() {
        let bot = builtin_only_bot();
        let (from, to) = bot
            .pick_move(DEFAULT_INITIAL_FEN, None, &[], "easy")
            .await
            .expect("built-in engine should return a move");
        let mv = format!("{}{}", from, to);
        assert!(
            legal_move_from_uci(DEFAULT_INITIAL_FEN, &mv).is_some(),
            "built-in move {} should be legal",
            mv
        );
    }
}
