//! TFT.log のフェーズ終了の行から、ラウンドの番号と区切りを復元する。
//! 行の中身は読み取りの判定にだけ使い、出力も保存もしない（認証情報を含む行があるため）。

use crate::clock::parse_log_time;
use std::borrow::Cow;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhaseKind {
    Planning,
    Combat,
    Draft,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PhaseEnd {
    pub kind: PhaseKind,
    /// UTC の UNIX 秒
    pub unix: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoundKind {
    /// ドラフトラウンド（1-1 と各ステージの 4 番目）。戦闘が無い
    Draft,
    Normal,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RoundSpan {
    pub stage: u32,
    pub index: u32,
    pub kind: RoundKind,
    pub start: f64,
    /// 準備フェーズの終わり＝戦闘の始まり。Draft には無い
    pub planning_end: Option<f64>,
    pub end: f64,
}

impl RoundSpan {
    pub fn label(&self) -> String {
        format!("{}-{}", self.stage, self.index)
    }
}

const NEEDLE: &[u8] = b"Scheduled phase garbage collection";
const VICTORY_NEEDLE: &[u8] = b"Trigger[Audio.Event.VO.Army.Round.UnitCombatVictory]";
/// 後ろにセットの番号が付く（セット 19 では `Mode_Tockers19`）
const TOCKERS_NEEDLE: &[u8] = b"Game: /Mode_Tockers";
/// 試合サーバーへの接続と、ロビーへの復帰の行
const BROWSE_NEEDLE: &[u8] = b"LogNet: Browse: ";
const PHASE_TAG: &str = "Phase[ETFTPhaseType::";

/// フェーズ終了の行。`CombatDeparture` などに完全一致しないものは対象外。
pub fn parse_phase_line(line: &str) -> Option<PhaseEnd> {
    let unix = parse_log_time(line)?;
    let tag = &line[line.find(PHASE_TAG)? + PHASE_TAG.len()..];
    let name = &tag[..tag.find(']')?];
    let kind = match name {
        "PlanningDeparture" => PhaseKind::Planning,
        "CombatDeparture" => PhaseKind::Combat,
        "DraftDeparture" => PhaseKind::Draft,
        _ => return None,
    };
    Some(PhaseEnd { kind, unix })
}

/// `needle` を含む行を、先頭から順に返す。
fn lines_with<'a>(log: &'a [u8], needle: &'a [u8]) -> impl Iterator<Item = Cow<'a, str>> {
    let mut rest = log;
    std::iter::from_fn(move || {
        let at = rest.windows(needle.len()).position(|w| w == needle)?;
        let line_start = rest[..at]
            .iter()
            .rposition(|b| *b == b'\n')
            .map_or(0, |i| i + 1);
        let line_end = rest[at..]
            .iter()
            .position(|b| *b == b'\n')
            .map_or(rest.len(), |i| at + i);
        let line = String::from_utf8_lossy(&rest[line_start..line_end]);
        rest = &rest[line_end..];
        Some(line)
    })
}

/// ログの本文から、`from`〜`to`（UNIX 秒）のフェーズ終了を時刻順に取り出す。
pub fn scan_phases(log: &[u8], from: f64, to: f64) -> Vec<PhaseEnd> {
    let mut found: Vec<PhaseEnd> = lines_with(log, NEEDLE)
        .filter_map(|line| parse_phase_line(&line))
        .filter(|phase| phase.unix >= from && phase.unix <= to)
        .collect();
    found.sort_by(|a, b| a.unix.total_cmp(&b.unix));
    found
}

/// `from`〜`to`（UNIX 秒）に、自分の部隊が戦闘に勝ったときの合図（勝利のボイス）が出た時刻。
pub fn scan_victories(log: &[u8], from: f64, to: f64) -> Vec<f64> {
    lines_with(log, VICTORY_NEEDLE)
        .filter_map(|line| parse_log_time(&line))
        .filter(|unix| *unix >= from && *unix <= to)
        .collect()
}

/// `from`〜`to`（UNIX 秒）で最後に、試合への接続かロビーへの復帰があった時刻。
pub fn last_browse(log: &[u8], from: f64, to: f64) -> Option<f64> {
    lines_with(log, BROWSE_NEEDLE)
        .filter_map(|line| parse_log_time(&line))
        .filter(|unix| *unix >= from && *unix <= to)
        .last()
}

/// `from`〜`to`（UNIX 秒）に始まった試合が「トッカーの試練」（1 人用モード）か。
/// 接続の直後にサーバーが返すモードの名前で決める。
pub fn is_tockers_trials(log: &[u8], from: f64, to: f64) -> bool {
    lines_with(log, TOCKERS_NEEDLE)
        .filter_map(|line| parse_log_time(&line))
        .any(|unix| unix >= from && unix <= to)
}

fn rounds_in_stage(stage: u32) -> u32 {
    if stage == 1 { 4 } else { 7 }
}

/// ドラフトラウンドが入るラウンドか（1-1 と、ステージ 2 以降の 4 番目）。
fn is_draft_round(stage: u32, index: u32) -> bool {
    (stage == 1 && index == 1) || (stage >= 2 && index == 4)
}

/// フェーズ終了の列からラウンドを復元する。`origin` は試合の始まり（最初のラウンドの開始）。
/// 想定と違う並びは推測せず、エラーにする。
pub fn reconstruct(events: &[PhaseEnd], origin: f64) -> Result<Vec<RoundSpan>, String> {
    let (mut stage, mut index) = (1, 0);
    let mut previous_end = origin;
    let mut planning: Option<f64> = None;
    let mut rounds = Vec::new();
    for event in events {
        if event.kind == PhaseKind::Planning {
            if planning.is_some() {
                return Err("準備フェーズが続けて終わっています".into());
            }
            planning = Some(event.unix);
            continue;
        }
        index += 1;
        if index > rounds_in_stage(stage) {
            stage += 1;
            index = 1;
        }
        let planning_end = planning.take();
        let kind = match (event.kind, planning_end) {
            (PhaseKind::Draft, None) => RoundKind::Draft,
            (PhaseKind::Combat, Some(_)) => RoundKind::Normal,
            _ => {
                return Err(format!(
                    "{stage}-{index} のフェーズの並びが想定と異なります"
                ));
            }
        };
        if (kind == RoundKind::Draft) != is_draft_round(stage, index) {
            return Err(format!(
                "{stage}-{index} のフェーズの種類が想定と異なります（別のモードの可能性があります）"
            ));
        }
        rounds.push(RoundSpan {
            stage,
            index,
            kind,
            start: previous_end,
            planning_end,
            end: event.unix,
        });
        previous_end = event.unix;
    }
    if rounds.is_empty() {
        return Err("ラウンドを1つも復元できません".into());
    }
    Ok(rounds)
}

/// 試合の時刻を含むログのファイル。退避されたログは名前（UTC）が退避した時刻なので、
/// 試合の開始より後で最も早い退避ログか、無ければ現在のログを使う。
pub fn find_log(log_dir: &Path, start: f64) -> Result<PathBuf, String> {
    let mut backups: Vec<(f64, PathBuf)> = std::fs::read_dir(log_dir)
        .map_err(|e| format!("TFT のログのフォルダーを読めません: {e}"))?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let stamp = name.strip_prefix("TFT-backup-")?.strip_suffix(".log")?;
            let unix = parse_log_time(&format!("[{stamp}:000]"))?;
            Some((unix, entry.path()))
        })
        .filter(|(unix, _)| *unix >= start)
        .collect();
    backups.sort_by(|a, b| a.0.total_cmp(&b.0));
    if let Some((_, path)) = backups.into_iter().next() {
        return Ok(path);
    }
    let current = log_dir.join("TFT.log");
    if current.exists() {
        Ok(current)
    } else {
        Err("TFT.log がありません".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(kind: PhaseKind, unix: f64) -> PhaseEnd {
        PhaseEnd { kind, unix }
    }

    /// 1-1 から `rounds` ラウンド分の合成ログを作る。各準備 20 秒・戦闘 20 秒
    fn synthetic(rounds: u32) -> Vec<PhaseEnd> {
        let (mut stage, mut index, mut t) = (1, 0, 100.0);
        let mut events = Vec::new();
        for _ in 0..rounds {
            index += 1;
            if index > rounds_in_stage(stage) {
                stage += 1;
                index = 1;
            }
            if is_draft_round(stage, index) {
                t += 30.0;
                events.push(ev(PhaseKind::Draft, t));
            } else {
                t += 20.0;
                events.push(ev(PhaseKind::Planning, t));
                t += 20.0;
                events.push(ev(PhaseKind::Combat, t));
            }
        }
        events
    }

    #[test]
    fn rounds_are_numbered_by_stage() {
        // 1-1..1-4 の 4 つ + 2-1..2-7 の 7 つ + 3-1
        let rounds = reconstruct(&synthetic(12), 90.0).unwrap();
        let labels: Vec<String> = rounds.iter().map(RoundSpan::label).collect();
        assert_eq!(
            labels,
            [
                "1-1", "1-2", "1-3", "1-4", "2-1", "2-2", "2-3", "2-4", "2-5", "2-6", "2-7", "3-1"
            ]
        );
        assert_eq!(rounds[0].kind, RoundKind::Draft);
        assert_eq!(rounds[0].start, 90.0);
        assert_eq!(rounds[7].kind, RoundKind::Draft);
        let first = &rounds[1];
        assert_eq!(
            (first.start, first.planning_end, first.end),
            (130.0, Some(150.0), 170.0)
        );
        assert_eq!(rounds[2].start, first.end);
    }

    #[test]
    fn unexpected_order_is_rejected_not_guessed() {
        // 最初が準備→戦闘（1-1 は Draft のはず）
        let events = [ev(PhaseKind::Planning, 10.0), ev(PhaseKind::Combat, 20.0)];
        assert!(reconstruct(&events, 0.0).unwrap_err().contains("1-1"));
        // 準備が続く
        let events = [
            ev(PhaseKind::Draft, 10.0),
            ev(PhaseKind::Planning, 20.0),
            ev(PhaseKind::Planning, 30.0),
        ];
        assert!(reconstruct(&events, 0.0).is_err());
        // 準備の途中で録画が終わった分は捨てる
        let mut events = synthetic(3);
        events.push(ev(PhaseKind::Planning, 999.0));
        assert_eq!(reconstruct(&events, 90.0).unwrap().len(), 3);
        assert!(reconstruct(&[], 0.0).is_err());
    }

    #[test]
    fn phase_lines_must_match_exactly() {
        let line = |name: &str| {
            format!(
                "[2026.12.28-22.12.00:937][601]TFT: [Client] X: Scheduled phase garbage collection - time since last GC start: [6.6] / Phase[ETFTPhaseType::{name}]"
            )
        };
        let end = parse_phase_line(&line("PlanningDeparture")).unwrap();
        assert_eq!(end.kind, PhaseKind::Planning);
        assert_eq!(end.unix, 1_798_495_920.937);
        assert!(parse_phase_line(&line("Planning")).is_none());
        assert!(parse_phase_line(&line("CarouselDeparture")).is_none());
    }

    #[test]
    fn scan_picks_only_phase_lines_in_the_window() {
        let log = "\
[2026.12.28-22.11.18:707][329]LogNet: Browse: x\n\
[2026.12.28-22.11.54:306][204]TFT: Scheduled phase garbage collection - time since last GC start: [31.9] / Phase[ETFTPhaseType::DraftDeparture]\n\
[2026.12.28-22.12.00:937][601]TFT: Scheduled phase garbage collection - time since last GC start: [6.6] / Phase[ETFTPhaseType::Planning]\n\
[2026.12.28-22.12.01:000][601]TFT: Scheduled phase garbage collection - time since last GC start: [6.6] / Phase[ETFTPhaseType::PlanningDeparture]\n\
[2026.12.28-23.50.00:000][601]TFT: Scheduled phase garbage collection - time since last GC start: [6.6] / Phase[ETFTPhaseType::PlanningDeparture]\n";
        let from = 1_798_495_878.0;
        let found = scan_phases(log.as_bytes(), from, from + 3600.0);
        let kinds: Vec<PhaseKind> = found.iter().map(|p| p.kind).collect();
        assert_eq!(kinds, [PhaseKind::Draft, PhaseKind::Planning]);
    }

    #[test]
    fn victories_are_read_only_from_the_exact_trigger_in_the_window() {
        let log = "\
[2026.12.28-22.11.18:000][1]TFT: [Client] X: Trigger[Audio.Event.VO.Army.Round.UnitCombatVictory] Actor[A]\n\
[2026.12.28-22.11.19:000][1]TFT: [Client] X: Trigger[Audio.Event.VO.Unit.Spell] Actor[A]\n\
[2026.12.28-22.30.00:000][1]TFT: [Client] X: Trigger[Audio.Event.VO.Army.Round.UnitCombatVictory] Actor[A]\n";
        let at = 1_798_495_878.0;
        assert_eq!(scan_victories(log.as_bytes(), at - 5.0, at + 60.0), [at]);
    }

    #[test]
    fn phases_after_the_last_browse_leave_out_the_previous_match() {
        let phase = "TFTPerformanceSubsystem_1: Scheduled phase garbage collection - time since last GC start: [30.0] / Phase[ETFTPhaseType::";
        let log = format!(
            "[2026.12.31-15.38.12:341][607]TFT: [Client] {phase}CombatDeparture]\n\
             [2026.12.31-15.38.14:000][100]LogNet: Browse: /Mode_Bootstrap/Bootstrap?closed\n\
             [2026.12.31-15.38.42:100][200]LogNet: Browse: 192.0.2.1:7128/Mode_Bootstrap/Bootstrap\n\
             [2026.12.31-15.39.13:585][720]TFT: [Client] {phase}DraftDeparture]\n"
        );
        let log = log.as_bytes();
        let connected = parse_log_time("[2026.12.31-15.38.42:100][2]x").unwrap();
        // 接続の直後に始まった録画と、ドラフトラウンドの終わりより後に始まった録画
        for start in [connected.floor(), connected + 45.0] {
            let from = last_browse(log, start - 50.0, start + 1.0).unwrap();
            assert_eq!(from, connected);
            let kinds: Vec<_> = scan_phases(log, from, start + 100.0)
                .iter()
                .map(|p| p.kind)
                .collect();
            assert_eq!(kinds, [PhaseKind::Draft]);
        }
        assert_eq!(last_browse(log, connected + 1.0, connected + 90.0), None);
    }

    #[test]
    fn tockers_trials_is_told_by_the_mode_of_that_match_only() {
        // 起動時のプラグインの読み込みとロビーの行は、どのモードでも出るので数えない
        let log = "\
[2026.12.28-22.11.10:000][1]LogGameFeatures: Display: Game feature 'Mode_Tockers19' transitioned successfully\n\
[2026.12.28-22.11.12:000][1]X: Loading 3d level[Lobby_Tockers] for lobby\n\
[2026.12.28-23.00.00:000][1]LogNet: Welcomed by server (Level: /Game/Maps/Empty, Game: /Mode_Tockers19/Modes/A.A_C)\n";
        let normal = 1_798_495_878.0; // 22:11:18
        assert!(!is_tockers_trials(
            log.as_bytes(),
            normal - 30.0,
            normal + 1800.0
        ));
        let trials = normal + 2918.0; // 22:59:56
        assert!(is_tockers_trials(
            log.as_bytes(),
            trials - 30.0,
            trials + 400.0
        ));
    }
}
