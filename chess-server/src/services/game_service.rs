use uuid::Uuid;

use crate::db::models::*;
use crate::db::repositories::game_repo::GameRepository;
use crate::error::AppError;

/// Supported AI difficulty levels.
pub const AI_LEVELS: &[&str] = &["easy", "medium", "hard"];
/// Default AI difficulty when none is specified.
pub const DEFAULT_AI_LEVEL: &str = "medium";

/// Validate ai_level from a CreateGameRequest. Defaults to "medium".
pub fn validate_ai_level(level: Option<&str>) -> Result<&str, AppError> {
    let level = level.unwrap_or(DEFAULT_AI_LEVEL);
    if !AI_LEVELS.contains(&level) {
        return Err(AppError::BadRequest(
            "ai_level must be 'easy', 'medium', or 'hard'".into(),
        ));
    }
    Ok(level)
}

/// Validate player_color from a CreateGameRequest.
/// Returns the validated color string.
pub fn validate_player_color(color: Option<&str>) -> Result<&str, AppError> {
    let color = color.unwrap_or("red");
    if color != "red" && color != "black" {
        return Err(AppError::BadRequest("player_color must be 'red' or 'black'".into()));
    }
    Ok(color)
}

/// 创建对局
pub async fn create_game(
    game_repo: &GameRepository,
    creator_id: Uuid,
    bot_user_id: Option<Uuid>,
    data: &CreateGameRequest,
) -> Result<(Game, String), AppError> {
    let color = validate_player_color(data.player_color.as_deref())?;
    if data.vs_ai.unwrap_or(false) {
        let bot_id = bot_user_id.ok_or_else(|| {
            AppError::Internal(anyhow::anyhow!("AI opponent is not configured"))
        })?;
        let level = validate_ai_level(data.ai_level.as_deref())?;
        let game = game_repo.create_ai_game(
            creator_id,
            color,
            bot_id,
            data.time_control,
            data.move_time_limit,
            data.byoyomi,
            level,
        ).await?;
        return Ok((game, color.to_string()));
    }
    let game = game_repo.create(
        creator_id,
        color,
        data.time_control,
        data.move_time_limit,
        data.byoyomi,
    ).await?;
    Ok((game, color.to_string()))
}

/// 加入对局
pub async fn join_game(
    game_repo: &GameRepository,
    game_id: Uuid,
    joining_user_id: Uuid,
) -> Result<GameInfo, AppError> {
    let (game, red_player, black_player) = game_repo.find_with_players(game_id).await?
        .ok_or(AppError::NotFound("Game not found".into()))?;

    // If user is already in this game, return current state (idempotent).
    // This handles double-clicks, page refresh, and reconnect scenarios.
    if game.red_player_id == Some(joining_user_id) || game.black_player_id == Some(joining_user_id) {
        return Ok(GameInfo {
            id: game.id,
            red_player,
            black_player,
            status: game.status,
            result: game.result,
            end_reason: game.end_reason,
            fen: game.fen,
            initial_fen: game.initial_fen,
            time_control: game.time_control,
            move_time_limit: game.move_time_limit,
            byoyomi: game.byoyomi,
            red_time: game.red_time,
            black_time: game.black_time,
            created_at: game.created_at,
            game_mode: game.game_mode,
            ai_level: game.ai_level,
        });
    }

    if game.status != "waiting" {
        return Err(AppError::BadRequest("Game is not waiting for players".into()));
    }

    // Check if both slots are filled
    if game.red_player_id.is_some() && game.black_player_id.is_some() {
        return Err(AppError::BadRequest("Game is already full".into()));
    }

    // Join the game (updates the DB row)
    game_repo.join_game(game_id, joining_user_id).await?;

    // Re-fetch with player info in a single query to build the response
    let (game, red_player, black_player) = game_repo.find_with_players(game_id).await?
        .ok_or(AppError::NotFound("Game not found".into()))?;

    Ok(GameInfo {
        id: game.id,
        red_player,
        black_player,
        status: game.status,
        result: game.result,
        end_reason: game.end_reason,
        fen: game.fen,
        initial_fen: game.initial_fen,
        time_control: game.time_control,
        move_time_limit: game.move_time_limit,
        byoyomi: game.byoyomi,
        red_time: game.red_time,
        black_time: game.black_time,
        created_at: game.created_at,
        game_mode: game.game_mode,
        ai_level: game.ai_level,
    })
}

/// 删除对局 (仅玩家可删除，且仅限等待中或已结束的对局)
pub async fn delete_game(
    game_repo: &GameRepository,
    game_id: Uuid,
    user_id: Uuid,
) -> Result<(), AppError> {
    let game = game_repo.find_by_id(game_id).await?
        .ok_or(AppError::NotFound("Game not found".into()))?;

    let is_player = game.red_player_id == Some(user_id) || game.black_player_id == Some(user_id);
    if !is_player {
        return Err(AppError::Forbidden("Only players in this game can delete it".into()));
    }

    // Prevent deletion of games that are currently in progress
    if game.status == "playing" {
        return Err(AppError::BadRequest("Cannot delete a game that is in progress. Resign or wait for it to finish.".into()));
    }

    game_repo.delete(game_id).await?;
    Ok(())
}

/// 再来一局 (创建新对局，交换颜色，相同时间设置)
pub async fn create_rematch(
    game_repo: &GameRepository,
    original_game_id: Uuid,
    requester_id: Uuid,
    bot_user_id: Option<Uuid>,
) -> Result<(Uuid, String), AppError> {
    // Load the original game
    let (game, _red_player, _black_player) = game_repo.find_with_players(original_game_id).await?
        .ok_or(AppError::NotFound("Game not found".into()))?;

    // Game must be finished
    if game.status != "finished" {
        return Err(AppError::BadRequest("Can only rematch finished games".into()));
    }

    // Requester must be a player
    let was_red = game.red_player_id == Some(requester_id);
    let was_black = game.black_player_id == Some(requester_id);
    if !was_red && !was_black {
        return Err(AppError::Forbidden("Only players can request rematch".into()));
    }

    // Swap colors: if requester was red, they are now black (and vice versa)
    let requester_color = if was_red { "black" } else { "red" };

    // AI games: keep the same mode and level, re-seat the bot on the opposite side
    if game.game_mode == "ai" {
        let bot_id = bot_user_id.ok_or_else(|| {
            AppError::Internal(anyhow::anyhow!("AI opponent is not configured"))
        })?;
        let level = game.ai_level.as_deref().unwrap_or(DEFAULT_AI_LEVEL);
        let new_game = game_repo.create_ai_game(
            requester_id,
            requester_color,
            bot_id,
            game.time_control,
            game.move_time_limit,
            game.byoyomi,
            level,
        ).await?;
        return Ok((new_game.id, requester_color.to_string()));
    }

    // Create new game with same time control, requester in swapped color
    let new_game = game_repo.create(
        requester_id,
        requester_color,
        game.time_control,
        game.move_time_limit,
        game.byoyomi,
    ).await?;

    Ok((new_game.id, requester_color.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_player_color_red() {
        assert_eq!(validate_player_color(Some("red")).unwrap(), "red");
    }

    #[test]
    fn test_validate_player_color_black() {
        assert_eq!(validate_player_color(Some("black")).unwrap(), "black");
    }

    #[test]
    fn test_validate_player_color_invalid() {
        let result = validate_player_color(Some("green"));
        assert!(result.is_err());
        match result.unwrap_err() {
            AppError::BadRequest(msg) => assert!(msg.contains("player_color")),
            _ => panic!("Expected BadRequest error"),
        }
    }

    #[test]
    fn test_validate_player_color_none_default() {
        assert_eq!(validate_player_color(None).unwrap(), "red");
    }

    #[test]
    fn test_validate_ai_level_valid() {
        assert_eq!(validate_ai_level(Some("easy")).unwrap(), "easy");
        assert_eq!(validate_ai_level(Some("medium")).unwrap(), "medium");
        assert_eq!(validate_ai_level(Some("hard")).unwrap(), "hard");
    }

    #[test]
    fn test_validate_ai_level_none_defaults_to_medium() {
        assert_eq!(validate_ai_level(None).unwrap(), "medium");
    }

    #[test]
    fn test_validate_ai_level_invalid() {
        let result = validate_ai_level(Some("impossible"));
        assert!(result.is_err());
        match result.unwrap_err() {
            AppError::BadRequest(msg) => assert!(msg.contains("ai_level")),
            _ => panic!("Expected BadRequest error"),
        }
    }
}
