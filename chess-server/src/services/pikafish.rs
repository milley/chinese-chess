//! Pikafish UCI engine wrapper.
//!
//! Pikafish is an external Chinese-chess engine speaking the UCI protocol over
//! stdin/stdout. This module spawns it as a child process, performs the UCI
//! handshake, runs searches and keeps a small pool of reusable processes.

use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{Mutex, Semaphore};
use tokio::time::timeout;

/// Initial position in the standard xiangqi FEN format used by both this
/// project and Pikafish.
pub const DEFAULT_INITIAL_FEN: &str =
    "rnbakabnr/9/1c5c1/p1p1p1p1p/9/9/P1P1P1P1P/1C5C1/9/RNBAKABNR w - - 0 1";

/// Maximum time to wait for the engine to start and load its NNUE network.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
/// Extra time on top of a requested search limit before killing the engine.
const SEARCH_GRACE: Duration = Duration::from_secs(5);

/// Search limit passed to the UCI `go` command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoLimit {
    Depth(u8),
    Nodes(u64),
    MoveTimeMs(u64),
}

impl GoLimit {
    pub fn to_uci(self) -> String {
        match self {
            GoLimit::Depth(d) => format!("go depth {}", d),
            GoLimit::Nodes(n) => format!("go nodes {}", n),
            GoLimit::MoveTimeMs(ms) => format!("go movetime {}", ms),
        }
    }

    /// How long to wait for `bestmove` before treating the search as hung.
    pub fn timeout(self) -> Duration {
        match self {
            GoLimit::Depth(_) | GoLimit::Nodes(_) => SEARCH_GRACE,
            GoLimit::MoveTimeMs(ms) => Duration::from_millis(ms) + SEARCH_GRACE,
        }
    }
}

/// Configuration for Pikafish engine processes.
#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub path: String,
    /// Optional NNUE file path. When None the engine looks next to its binary.
    pub eval_file: Option<String>,
    pub threads: usize,
    pub hash_mb: u32,
}

/// Parse the move out of a UCI `bestmove` line, e.g. `bestmove h2e2 ponder h9g7`.
/// Returns None for `bestmove (none)` or malformed lines.
pub fn parse_bestmove(line: &str) -> Option<String> {
    let mut parts = line.split_whitespace();
    if parts.next()? != "bestmove" {
        return None;
    }
    let mv = parts.next()?;
    if mv == "(none)" || mv.len() != 4 || !mv.is_ascii() {
        return None;
    }
    Some(mv.to_ascii_lowercase())
}

/// Convert a project square (e.g. "h7") to engine coordinates (e.g. "h2").
///
/// Project rows count from the black back rank (row 0 = top): row 9 is the red
/// back rank. Pikafish/UCCI ranks count from the red back rank (rank 0 =
/// bottom). Files (a-i, left to right) are identical in both systems.
pub fn project_square_to_engine(sq: &str) -> Option<String> {
    let pos = chess_engine::Position::from_uci(sq)?;
    Some(format!("{}{}", (b'a' + pos.col) as char, 9 - pos.row))
}

/// Convert an engine square (e.g. "h2") to project coordinates (e.g. "h7").
pub fn engine_square_to_project(sq: &str) -> Option<String> {
    let bytes = sq.as_bytes();
    if bytes.len() != 2 {
        return None;
    }
    let file = bytes[0].checked_sub(b'a')?;
    let rank = bytes[1].checked_sub(b'0')?;
    if file > 8 || rank > 9 {
        return None;
    }
    Some(format!("{}{}", bytes[0] as char, 9 - rank))
}

/// Convert a 4-character project move (e.g. "h7e7") to engine format ("h2e2").
pub fn project_move_to_engine(mv: &str) -> Option<String> {
    if mv.len() != 4 || !mv.is_ascii() {
        return None;
    }
    Some(format!(
        "{}{}",
        project_square_to_engine(&mv[0..2])?,
        project_square_to_engine(&mv[2..4])?
    ))
}

/// Convert a 4-character engine move (e.g. "h2e2") to project format ("h7e7").
pub fn engine_move_to_project(mv: &str) -> Option<String> {
    if mv.len() != 4 || !mv.is_ascii() {
        return None;
    }
    Some(format!(
        "{}{}",
        engine_square_to_project(&mv[0..2])?,
        engine_square_to_project(&mv[2..4])?
    ))
}

/// Build the UCI `position` command.
///
/// `history` is a list of 4-character moves in *project* coordinates (e.g.
/// "h7e7"); they are converted to engine coordinates here. When the full move
/// history is available we pass the initial position plus every move so the
/// engine can detect repetitions correctly. Without history we fall back to
/// the current FEN.
pub fn build_position_command(
    initial_fen: Option<&str>,
    current_fen: &str,
    history: &[String],
) -> String {
    let moves: Vec<String> = history
        .iter()
        .filter_map(|m| project_move_to_engine(m))
        .collect();
    if moves.is_empty() {
        return format!("position fen {}", current_fen);
    }
    let start = initial_fen.unwrap_or(DEFAULT_INITIAL_FEN);
    format!("position fen {} moves {}", start, moves.join(" "))
}

/// A single Pikafish child process spoken to over UCI.
pub struct UciEngine {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl UciEngine {
    /// Spawn the engine and perform the `uci` / `setoption` / `isready` handshake.
    pub async fn spawn(config: &EngineConfig) -> Result<Self, String> {
        let mut child = Command::new(&config.path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("failed to spawn Pikafish at {}: {}", config.path, e))?;

        let stdin = child.stdin.take().ok_or("failed to take engine stdin")?;
        let stdout = BufReader::new(child.stdout.take().ok_or("failed to take engine stdout")?);
        let mut engine = Self { child, stdin, stdout };

        let init = async {
            engine.send_line("uci").await?;
            engine.wait_for_line(|l| l == "uciok").await?;
            engine
                .send_line(&format!("setoption name Threads value {}", config.threads.clamp(1, 64)))
                .await?;
            engine
                .send_line(&format!("setoption name Hash value {}", config.hash_mb.max(1)))
                .await?;
            if let Some(ref eval_file) = config.eval_file {
                engine
                    .send_line(&format!("setoption name EvalFile value {}", eval_file))
                    .await?;
            }
            engine.send_line("isready").await?;
            engine.wait_for_line(|l| l == "readyok").await?;
            Ok::<(), String>(())
        };

        match timeout(HANDSHAKE_TIMEOUT, init).await {
            Ok(Ok(())) => Ok(engine),
            Ok(Err(e)) => Err(e),
            Err(_) => Err("Pikafish handshake timed out".into()),
        }
    }

    async fn send_line(&mut self, line: &str) -> Result<(), String> {
        self.stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| format!("engine write failed: {}", e))?;
        self.stdin
            .write_all(b"\n")
            .await
            .map_err(|e| format!("engine write failed: {}", e))?;
        self.stdin
            .flush()
            .await
            .map_err(|e| format!("engine flush failed: {}", e))
    }

    /// Read lines until one matches `predicate`.
    async fn wait_for_line(&mut self, predicate: impl Fn(&str) -> bool) -> Result<String, String> {
        let mut line = String::new();
        loop {
            line.clear();
            let n = self
                .stdout
                .read_line(&mut line)
                .await
                .map_err(|e| format!("engine read failed: {}", e))?;
            if n == 0 {
                return Err("engine closed stdout".into());
            }
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if predicate(trimmed) {
                return Ok(trimmed.to_string());
            }
        }
    }

    /// Ask the engine for a move in the given position.
    /// Returns a 4-character ICCS move such as "h2e2".
    pub async fn best_move(&mut self, position_cmd: &str, limit: GoLimit) -> Result<String, String> {
        self.send_line(position_cmd).await?;
        self.send_line(&limit.to_uci()).await?;

        let line = match timeout(limit.timeout(), self.wait_for_line(|l| l.starts_with("bestmove")))
            .await
        {
            Ok(Ok(line)) => line,
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err("Pikafish search timed out".into()),
        };
        parse_bestmove(&line).ok_or_else(|| format!("Pikafish returned no move: {}", line))
    }

    /// Terminate the engine process.
    pub async fn kill(&mut self) {
        let _ = self.child.kill().await;
    }
}

/// A small pool of reusable Pikafish processes shared by all AI games.
/// Concurrency is bounded by the pool size.
pub struct EnginePool {
    config: EngineConfig,
    engines: Mutex<Vec<UciEngine>>,
    permits: Semaphore,
}

impl EnginePool {
    pub fn new(config: EngineConfig, pool_size: usize) -> Self {
        Self {
            config,
            engines: Mutex::new(Vec::new()),
            permits: Semaphore::new(pool_size.max(1)),
        }
    }

    /// Run a search on a pooled engine, spawning a new process when none is idle.
    pub async fn best_move(&self, position_cmd: &str, limit: GoLimit) -> Result<String, String> {
        let _permit = self
            .permits
            .acquire()
            .await
            .map_err(|e| format!("engine pool closed: {}", e))?;

        let mut engine = match self.engines.lock().await.pop() {
            Some(engine) => engine,
            None => UciEngine::spawn(&self.config).await?,
        };

        match engine.best_move(position_cmd, limit).await {
            Ok(mv) => {
                self.engines.lock().await.push(engine);
                Ok(mv)
            }
            Err(e) => {
                // Discard the broken engine; its process is killed on drop.
                engine.kill().await;
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_bestmove_with_ponder() {
        assert_eq!(parse_bestmove("bestmove h2e2 ponder h9g7"), Some("h2e2".to_string()));
    }

    #[test]
    fn test_parse_bestmove_without_ponder() {
        assert_eq!(parse_bestmove("bestmove b0c2"), Some("b0c2".to_string()));
    }

    #[test]
    fn test_parse_bestmove_none() {
        assert_eq!(parse_bestmove("bestmove (none)"), None);
    }

    #[test]
    fn test_parse_bestmove_malformed() {
        assert_eq!(parse_bestmove("info depth 1 score cp 0"), None);
        assert_eq!(parse_bestmove("bestmove"), None);
        assert_eq!(parse_bestmove("bestmove abc"), None);
        assert_eq!(parse_bestmove("bestmove abcdef"), None);
    }

    #[test]
    fn test_parse_bestmove_uppercase_normalized() {
        assert_eq!(parse_bestmove("bestmove H2E2"), Some("h2e2".to_string()));
    }

    #[test]
    fn test_go_limit_to_uci() {
        assert_eq!(GoLimit::Depth(4).to_uci(), "go depth 4");
        assert_eq!(GoLimit::Nodes(20_000).to_uci(), "go nodes 20000");
        assert_eq!(GoLimit::MoveTimeMs(500).to_uci(), "go movetime 500");
    }

    #[test]
    fn test_go_limit_timeout_adds_grace() {
        assert_eq!(GoLimit::Depth(2).timeout(), SEARCH_GRACE);
        assert_eq!(
            GoLimit::MoveTimeMs(500).timeout(),
            Duration::from_millis(500) + SEARCH_GRACE
        );
    }

    #[test]
    fn test_build_position_command_without_history() {
        let cmd = build_position_command(None, "some_fen w - - 0 1", &[]);
        assert_eq!(cmd, "position fen some_fen w - - 0 1");
    }

    #[test]
    fn test_build_position_command_with_history_uses_initial_fen() {
        // Project coordinates: red cannon h7->e7, black knight h0->g2
        let history = vec!["h7e7".to_string(), "h0g2".to_string()];
        let cmd = build_position_command(Some("init_fen w - - 0 1"), "current_fen", &history);
        assert_eq!(cmd, "position fen init_fen w - - 0 1 moves h2e2 h9g7");
    }

    #[test]
    fn test_build_position_command_history_without_initial_fen() {
        let history = vec!["h7e7".to_string()];
        let cmd = build_position_command(None, "current_fen", &history);
        assert_eq!(cmd, format!("position fen {} moves h2e2", DEFAULT_INITIAL_FEN));
    }

    #[test]
    fn test_build_position_command_ignores_invalid_history() {
        let history = vec!["bad".to_string()];
        let cmd = build_position_command(None, "current_fen", &history);
        assert_eq!(cmd, "position fen current_fen");
    }

    #[test]
    fn test_square_conversion_project_to_engine() {
        // Red cannon at project h7 is engine h2; black knight at h0 is h9
        assert_eq!(project_square_to_engine("h7"), Some("h2".to_string()));
        assert_eq!(project_square_to_engine("h0"), Some("h9".to_string()));
        assert_eq!(project_square_to_engine("e9"), Some("e0".to_string()));
        assert_eq!(project_square_to_engine("a0"), Some("a9".to_string()));
        assert_eq!(project_square_to_engine("bad"), None);
    }

    #[test]
    fn test_move_conversion_round_trip() {
        assert_eq!(engine_move_to_project("h2e2"), Some("h7e7".to_string()));
        assert_eq!(project_move_to_engine("h7e7"), Some("h2e2".to_string()));
        assert_eq!(engine_move_to_project("h9g7"), Some("h0g2".to_string()));
        // Round trip
        let engine_mv = "b2b9";
        let project_mv = engine_move_to_project(engine_mv).unwrap();
        assert_eq!(project_move_to_engine(&project_mv).as_deref(), Some(engine_mv));
    }

    /// Integration test against a real Pikafish binary. Skipped unless
    /// PIKAFISH_PATH points to an executable engine.
    #[tokio::test]
    async fn test_real_engine_finds_legal_move() {
        let Ok(path) = std::env::var("PIKAFISH_PATH") else {
            return;
        };
        let config = EngineConfig {
            path,
            eval_file: std::env::var("PIKAFISH_EVALFILE").ok(),
            threads: 1,
            hash_mb: 16,
        };
        let pool = EnginePool::new(config, 1);
        let position = format!("position fen {}", DEFAULT_INITIAL_FEN);
        let mv = pool.best_move(&position, GoLimit::Depth(4)).await.expect("engine should return a move");
        assert_eq!(mv.len(), 4);
    }
}
